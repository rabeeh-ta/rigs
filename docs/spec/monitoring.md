# Rigs spec: server monitoring features

Source: static analysis of CtrlOps' frontend bundles (`index-D5lRfoIn.js`, `index-CdPzdaog.js`, `InstanceDetailsPage-BYSULllB.js`, `useBackupTracking-Cid1uwNq.js`, `index-BJqsKLYo.js`, `TabInfoButton-D6Y5hU_V.js`, `cronErrors-*.js`, `useServerAlertJobs-*.js`, `useSudoPassword-*.js`). No server was contacted. AI features (Ask AI, "explain this line", AI suggestions) are left out on purpose. Plan/upsell gating (locked rows, "Upgrade" links) is mentioned only where it changes behavior, because Rigs has no plans.

Remote commands below are copied verbatim. Where CtrlOps builds a command from a template, the template was run through Node with sample arguments, so quoting and escaping are exactly what goes over the wire. Placeholders look like `<pm2Path>`.

## 0. Execution model (shared by every section)

### 0.1 Backend commands (Tauri `invoke`)

The Rust side is a generic SSH executor. The monitoring features use these commands:

| invoke | args | notes |
|---|---|---|
| `ssh_execute_command` | `{ sessionId, command, timeoutMs?, idleGraceMs? }` | Runs one non-interactive exec channel and returns `{ success, output, stderr, exitCode, error?, data? }`. The frontend reads `output \|\| data` for stdout. `idleGraceMs` (750 for PM2 calls) appears to tell the backend to return once output has gone quiet for that long after the command exits, which helps with daemons that keep fds open. `timeoutMs` is 600000 for installs. |
| `ssh_execute_command_with_stdin` | `{ sessionId, command, stdin, timeoutMs? }` | Same, with `stdin` written to the channel. Used to pipe a sudo password (`"<pw>\n"`) into `sudo -S -p ''`. The password never appears in the command text. |
| `get_session_sudo_password` | `{ sessionId }` | Returns the sudo password cached for this session (or null). |
| `ssh_session_health` | `{ sessionId }` | Keepalive probe, see section 6. Returns `{ state, errorKind, message, ms }`. |
| `ssh_connect` | `{ sessionId, config: { host, username, privateKey, keyPassword, password, port, proxyCommand } }` | Used by auto-reconnect. |
| `ssh_disconnect` | `{ sessionId }` | |
| `ssh_open_shell` | `{ sessionId: <shellKey>, cols, rows, onData: Channel }` | PTY shell, used for live log streaming ("follow"). `onData` gets raw chunks. |
| `ssh_write` | `{ sessionId: <shellKey>, data }` | Writes to the PTY. Writes are chained per shellKey so they stay in order. |
| `ssh_close_shell` | `{ sessionId: <shellKey> }` | |

### 0.2 Session ids per server tab

Each open server tab `tabId` gets several SSH sessions, so slow work does not block the interactive one:

```
sessionId        = "instance-<tabId>"
auxSessionId     = "instance-<tabId>_aux"      // metrics polling, PM2 probe/list
sftpSessionId    = "instance-<tabId>_sftp"
dockerSessionId  = "instance-<tabId>_docker"
backupSessionId  = "instance-<tabId>_backup"
updatesSessionId = "instance-<tabId>_updates"
shellKey(slot)   = "instance-<tabId>::<slot>"  // PTY shells; slots include "logs", "pm2", "terminal", ...
```

Live-stream (PTY) budget: CtrlOps caps live log connections at 6 per tab and warns at 4 ("6 live connections are open. Close one to open another.").

### 0.3 PTY streaming protocol (used by PM2 logs and the Logs viewer)

1. `ssh_open_shell` with the shellKey. Once connected, write `PS1=''; unset PROMPT_COMMAND; stty -echo 2>/dev/null\n`.
2. Each stream starts by writing `echo '__LOGS_''BEGIN__'; <command>\n`. The marker is split in two so the echoed command line can't match it. Drop all output until the line after `__LOGS_BEGIN__`.
3. Strip ANSI and terminal control codes from every chunk with these regexes, in order: `/\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)?/g`, `/\x1b\[[0-9;?]*[ -/]*[@-~]/g`, `/\x1b[()][0-9A-Z]/g`, `/\x1b[()]/g`, `/\x1b[=>]/g`, `/\x1b[A-Z\\]/g`.
4. To stop or restart a stream, write `"\x03\n"` (Ctrl-C then newline). To restart, wait 250 ms after Ctrl-C, then write the new command.
5. "first read" state: a spinner shows until the first output arrives. It goes away 400 ms after the first chunk, or after 2000 ms if nothing arrives.
6. If the first output matches this failure regex, the stream fails and an error panel shows instead:
   `/^(?:tail: cannot open .*(?:permission denied|no such file)|tail: .*: is a directory|sudo: .*(?:password is required|a terminal is required|no tty)|journalctl: .*permission|error response from daemon|error: no such container)/im`

### 0.4 Sudo patterns used throughout

* Prefixes: `""` (plain), `"sudo -n "` (non-interactive, fails fast when a password is needed), and `"sudo -S -p '' "` (password piped on stdin through `ssh_execute_command_with_stdin` with `stdin = password + "\n"`).
* Sudo password sources, in order: a password the user typed earlier in this tab (memory only, cleared when the tab closes) → the connection's saved `sudoPassword` → the connection's login `password` → `get_session_sudo_password`.
* Classifier regexes, shared across features:
  * needs password: `/a password is required|interactive authentication is required|authentication is required|no tty present and no askpass|a terminal is required/i`
  * wrong password: `/incorrect password attempt|incorrect authentication attempt|Sorry, try again|Authentication failed/i`
  * not a sudoer: `/is not in the sudoers file|not allowed to execute|may not run sudo|afraid I can'?t do that|is not allowed to run sudo/i`
  * command missing: `/command-not-found|Command .* not found|command not found/i`
  * network: `/could not resolve host|Could not resolve|Connection timed out|Network is unreachable|Failed to connect to|curl: \(\d+\)|wget: unable to resolve/i`
  * disk full: `/No space left on device|Disk quota exceeded/i`
  * package conflict: `/Unable to satisfy dependencies|unmet dependencies|Conflicts:|held broken packages|conflicting requests|Depends:.*but it is not going to be installed/i`
  * "hopeless", meaning prompting for a password won't help: not-a-sudoer → true. Otherwise needs-password or wrong-password → false. Otherwise any of command-missing, network, disk, or package-conflict → true.
* Generic error kind from output and exit code: `permission` if `/permission denied/i`, `/sudo:\s.*(password is required|no tty|not allowed|a terminal is required)/i` or `/operation not permitted/i`; `notfound` if `/no such file or directory|cannot open|does not exist/i`; `error` if exit≠0 and the output is not empty; otherwise `ok`.
* Output noise filter for showing raw output: drop lines matching `^-?\w*(?:ba|z)?sh: cannot set terminal process group \(-?\d+\): .*$`, `^-?\w*(?:ba|z)?sh: no job control in this shell$`, `^-?\w*(?:ba|z)?sh: line \d+: \/dev\/null: restricted: cannot redirect output$`, the sudo lecture lines (`^We trust you have received the usual lecture`, `^Administrator\. It usually boils down to`, `^#\d\) (Respect the privacy|Think before you type|With great power)`, `^For security reasons, the password you type will not be visible`), and `^sudo:\s*(?:maximum\s+)?\d+\s+incorrect (?:password|authentication) attempts?$`, `^sudo:\s*no password was provided$` (all case-insensitive).
* Shell quoting helper, used everywhere: `q(s) = "'" + s.replaceAll("'", "'\\''") + "'"`.


## 1. Infra Details

Sidebar tab key `"6"`, label "Infra Details", icon CPU. The panel mounts when the tab is first opened and stays mounted. Polling runs only while the tab is visible (`isActive`) and the connection status is `connected`.

What's on the page, top to bottom (nothing else is there: no disks list, network, or services section):

1. A header row: title "System Resources" with an info popover, and a **Refresh Metrics** button.
2. Three cards in an auto-fit grid (min 280 px): **CPU Usage**, **RAM Status**, **Root Disk**.
3. **Top Processes**: a table of the top 10 by CPU, each row with a Quit button.
4. Modals: Quit-process dialog, Set-alert setup modal.

Info popover text: "Real-time performance metrics for your server. Monitor CPU usage, memory consumption, disk space, and top processes. Use these metrics to identify bottlenecks or high-resource applications, and quit a runaway process straight from the table."

### 1.1 Metrics command

One call collects everything: `invoke("ssh_execute_command", { sessionId: auxSessionId, command })`. The command writes a script to `/tmp/.dof_m.sh` and runs it. Verbatim:

```bash
cat > /tmp/.dof_m.sh << 'EOFSCRIPT'
#!/bin/bash
S1=$(head -1 /proc/stat)
sleep 0.3
S2=$(head -1 /proc/stat)
CPU=$(printf '%s\n%s' "$S1" "$S2" | awk 'NR==1{t=0;for(i=2;i<=NF;i++)t+=$i;id=$5+$6;T1=t;I1=id}NR==2{t=0;for(i=2;i<=NF;i++)t+=$i;id=$5+$6;d=t-T1;di=id-I1;if(d>0)printf "%.1f",100*(d-di)/d;else print "0.0"}')
MEM=$(awk 'BEGIN{OFS="||"}/MemTotal/{mt=$2}/MemFree/{mf=$2}/MemAvailable/{ma=$2}/^Buffers/{mb=$2}/^Cached/{mc=$2}/SwapTotal/{st=$2}/SwapFree/{sf=$2}END{print mt,mf,ma,mb,mc,st,sf}' /proc/meminfo)
DSK=$(df -h / | awk 'NR==2{gsub(/%/,"",$5);printf "%s||%s||%s||%s",$5,$2,$3,$4}')
COR=$(grep -c ^processor /proc/cpuinfo 2>/dev/null || nproc 2>/dev/null || echo 1)
LA=$(awk 'BEGIN{OFS="|"}{print $1,$2,$3}' /proc/loadavg)
UP=$(uptime -p 2>/dev/null || uptime | sed 's/.*up /up /' | sed 's/,.*//')
PR=$(ps -eo pid,ppid,user:32,pcpu,pmem,comm 2>/dev/null | sort -rnk4 | head -10 | awk '{printf "%s,%s,%s,%s,%s,%s\n",$1,$2,$3,$4,$5,$6}')
echo "!!M!!${CPU}||${COR}||${LA}||${MEM}||${DSK}||${UP}||${PR}!!E!!"
EOFSCRIPT
bash /tmp/.dof_m.sh
```

CPU% comes from two `/proc/stat` samples taken 300 ms apart. Idle is iowait plus idle, i.e. fields 5 and 6 of the `cpu` line.

### 1.2 Parsing

1. Match `/!!M!!(.*?)!!E!!/s` on trimmed stdout. If there's no match, the payload is unusable: return false and keep the old values.
2. Split the capture on `"||"`. If there are fewer than 16 parts, it's unusable. The parts are:

| idx | field | source |
|---|---|---|
| 0 | cpuPercent | CPU |
| 1 | cpuCores | COR |
| 2 | loadAvg `"1m\|5m\|15m"` (single pipes) | LA |
| 3 | memTotal kB | MemTotal |
| 4 | memFree kB | MemFree |
| 5 | memAvailable kB | MemAvailable |
| 6 | buffers kB | Buffers |
| 7 | cached kB | Cached |
| 8 | swapTotal kB | SwapTotal |
| 9 | swapFree kB | SwapFree |
| 10 | disk used % (no `%`) | df col 5 |
| 11 | disk size (human, e.g. `"49G"`) | df col 2 |
| 12 | disk used (human) | df col 3 |
| 13 | disk avail (human) | df col 4 |
| 14 | uptime string (`"up 3 days, 2 hours"`) | UP |
| 15 | process rows (newline separated) | PR |

3. Derived values. `GB(kB) = (int(kB)/1024/1024).toFixed(2)`.
   * `memTotalGB = GB(memTotal)`. `memUsedGB = GB(memTotal - memAvailable)`.
   * `ram% = memTotalGB > 0 ? memUsedGB / memTotalGB * 100 : 0`.
   * `details.memTotal = GB(memTotal)+" GB"`, `memUsed = memUsedGB.toFixed(2)+" GB"`, `memFree = GB(memFree)+" GB"`, `memAvail = GB(memAvailable)+" GB"`, `memBuffers`, `memCached` (same), `swapTotal = GB(swapTotal)+" GB"`, `swapUsed = GB(swapTotal - swapFree)+" GB"`.
   * `disk% = parseFloat(part10)`. `diskTotal / diskUsed / diskAvail` are the trimmed human strings.
   * `uptime = part14.replace("up ","").trim()`. `cpuCores = parseInt(part1)`. `loadAvg = {load1m, load5m, load15m}` are parsed but **not displayed anywhere**.
4. CPU smoothing (an exponential moving average): `cpu = prev == null ? raw : raw*0.85 + prev*0.15`, and `prev = cpu`.
5. Process rows: split on `\n`, drop empty lines, then split each row on `,` into `[pid, ppid, user, pcpu, pmem, comm]`. That gives `{ key: pid, pid:int, ppid:int, user:trim, cpu:float, memory:float, name:trim(comm) }`. Keep a row only if `pid && name && name !== "Unknown"`, which also drops the `ps` header row since its PID parses to NaN.

### 1.3 Polling and refresh

* When the tab is active and connected: fetch immediately, then every **2000 ms** (`setInterval`). The interval stops when the tab is hidden or the connection drops, and restarts on return.
* A failed call (`success:false`, a throw, or an unusable payload) only logs and keeps the previous values. Errors containing `-7` or `channel-open` mean the channel is busy or the session is still being set up; those are logged as warnings.
* **Refresh Metrics** runs one extra fetch and shows a spinner on the button while it runs.
* Initial state is `{cpu:0, ram:0, disk:0, uptime:""}` with no processes. CtrlOps has no separate loading or error state for the cards; they show 0% and the fallback strings below.

### 1.4 Cards

All three cards share one layout: icon + kicker (small uppercase) + title, an optional action icon button at top-right, a "dashboard" (270° arc) progress gauge (size 160, stroke 10) showing `value.toFixed(1)` + "%" and a caption, and a footer box.

Gauge color by percent: ≥90 is red `#ef4444→#dc2626`, ≥80 orange `#f97316→#ea580c`, ≥60 yellow `#eab308→#ca8a04`, otherwise green `#10b981→#059669`. CPU and Disk switch to the "exception" style above 90; RAM has no exception threshold.

**CPU Usage** card: kicker "Processor", title "CPU Usage", gauge caption "Load". The footer shows "System Uptime" with the uptime string, or "Calculating..." while it's empty, plus the CPU `Set alert` button on the same line. Under that: "CPU Cores: N", or "-" when 0.

**RAM Status** card: kicker "Memory", title "RAM Status", gauge caption "Used".
* Action icon: tooltip "Clear Buffer/Cache". It runs right away with **no confirmation**:
  `sync; echo 3 | sudo tee /proc/sys/vm/drop_caches`
  via `ssh_execute_command` on the main `sessionId`. Toasts: loading "Clearing buffer/cache memory...", success "Buffer/cache memory cleared successfully", error "Failed to clear buffer/cache memory." A result counts as an error only when `success === false` **and** `error` is set. On success, metrics are re-fetched.
* Footer: "Used Memory" `<memUsed> / <memTotal>` (fallback "0 GB"), memory `Set alert` button, "Available: <memAvail>" (fallback "-"), "Swap: <swapUsed> / <swapTotal>" (fallback "0 GB").

**Root Disk** card: kicker "Storage", title "Root Disk", gauge caption "Used".
* Action icon: tooltip "Clean Disk Space (Remove old logs & temp files)". Also **no confirmation** (Rigs should add one, because it deletes `/tmp/*`). It runs:

```bash

      sudo find /var/log -type f -name "*.log*" -mtime +2 -delete 2>/dev/null || true;
      sudo find /var/log -type f -name "*.gz" -mtime +2 -delete 2>/dev/null || true;
      sudo journalctl --vacuum-time=3d 2>/dev/null || true;
      sudo rm -rf /tmp/* 2>/dev/null || true;
      sudo rm -rf /var/tmp/* 2>/dev/null || true;
      sudo apt-get clean 2>/dev/null || true;
      sudo yum clean all 2>/dev/null || true;
      echo "Disk cleanup completed"
    
```

  Toasts: "Cleaning disk space...", then "Disk space cleaned successfully" or "Failed to clean disk space." The command uses plain `sudo` with no `-n`/`-S`. Without a TTY, a server that needs a sudo password makes every step fail silently (`|| true`), so the user still sees "success". Rigs should run this through the sudo ladder in 0.4.
* Footer: "Used Space" `<diskUsed> / <diskTotal>` (fallback "0G"), disk `Set alert` button, "Available: <diskAvail>" (fallback "0G").

### 1.5 "Set alert" buttons (CPU, RAM, Disk)

These are entry points to the Alerts feature, which is cron-based and not part of this spec. The templates they map to are `cpu → "cpu-usage"`, `memory → "memory-usage"`, `disk → "disk-usage"`:

| template | name | default rule | schedule |
|---|---|---|---|
| cpu-usage | High CPU usage | CPU stays above 85% for about 10 minutes, includes top processes | every 5 min |
| memory-usage | High memory usage | Memory above 90% for about 10 minutes, includes biggest processes | every 5 min |
| disk-usage | Disk space low | A filesystem goes above 85%, includes largest folders (params: `mountPath`, `thresholdPercent`) | every 30 min |

When the page opens, the server's managed cron/alert state is loaded once through the cron manager's `inspect` action (see the Alerts/Cron spec). That returns `health` (with `installed` and `serviceRunning` for cron) and `managedJobs`. The jobs for each template are then filtered by `templateId`. Button state machine:

| state | condition | label | tone | tooltip | click |
|---|---|---|---|---|---|
| offline | not connected | Set alert | idle, disabled | "Connect to the server to set alerts." | none |
| loading | inspect running | Set alert | idle, spinner | "Checking this server's alerts…" | none |
| error | inspect failed | Retry | warn (amber, triangle icon) | "Couldn't check this server's alerts: <err>" | re-run inspect |
| off (cron issue) | cron missing (`!installed`) or stopped (`!serviceRunning`) | Set alert | off (red) | template summary | opens setup modal, which shows "Cron is not installed/running on this server" plus an "Open Cron Jobs" button |
| many | >1 job for this template | "N alerts" | on (green) | "This server has N <name> alerts. Manage them in Alerts." | navigates to the Alerts tab filtered by template name |
| on | one job, enabled | Alert on | on (green) | "Alerting above X%. Click to edit or turn it off." | opens setup modal in edit mode |
| off | no job, or a disabled job | Set alert | off (red) | template summary, or "This alert is turned off. Turn it back on with its saved settings." | opens setup modal |

Button styling: height 22 px, 11.5 px semibold text, bell icon (triangle for warn). Tones: idle is gray, off is red-tinted, on is green-tinted, warn is amber.

### 1.6 Top Processes table

The heading is "Top Processes" with an icon. It's a borderless table with no pagination, size "middle". Columns:

| column | field | width | render | sort |
|---|---|---|---|---|
| PID | pid | 80 | number | none |
| Process | name (`comm`) | flex, ellipsis | tooltip "Owner: <user \|\| unknown>" | none |
| CPU % (header tooltip: "CPU usage of the process. On multi-core systems, this can exceed 100% (100% = 1 full core).") | cpu | 180 | `cpu.toFixed(1)%` + small progress bar (gradient #108ee9→#87d068) | numeric, **default descending** |
| Memory % | memory | 180 | `toFixed(1)%` + bar (#1677ff→#52c41a) | numeric |
| (actions) | | 70, centered | Quit button | none |

The table refreshes with every 2 s poll. The rows are the 10 highest by `%CPU` (`sort -rnk4`).

**Quit button**: small, danger, trash icon, aria-label "Quit <name>". It's disabled with a reason tooltip in these cases:
* pid == 1: "PID 1 is the init system — terminating it would halt the server."
* pid == 2 or ppid == 2: "Kernel threads are managed by the kernel and cannot be terminated."
* pid is one of the session's own PIDs: "This process is part of your own SSH session — quitting it would drop this connection."
* otherwise the tooltip is "Quit <name>". While that pid is being signalled, the button shows a spinner.

#### 1.6.1 Self-PID probe (once per connection)

This runs on the main `sessionId` when the connection becomes `connected`, and resets on disconnect:

```bash
echo "__SELF__$(id -un)"
p=$$; while [ -n "$p" ] && [ "$p" -gt 1 ] 2>/dev/null; do
  echo "__SELF__$p";
  p=$(ps -o ppid= -p "$p" 2>/dev/null | tr -d " ");
done
```

Parse: keep trimmed lines that start with `__SELF__` and strip the prefix. The first is `user` (the session user); the rest are integer PIDs (the shell and its ancestors, i.e. sshd). If there are no lines, or the call throws, set `probeFailed = true`.

#### 1.6.2 Quit dialog

Opening it on a row resets the dialog: phase `confirm`, "include children" checked. It immediately runs a process-tree probe (main `sessionId`):

```bash
ps -eo pid,ppid,args 2>/dev/null | awk '{
  pid=$1; ppid=$2; $1=""; $2=""; sub(/^ +/, "");
  printf "__T__%s|%s|%s\n", pid, ppid, $0
}'
```

Parse lines starting with `__T__`: `split("|")` gives pid, ppid, and the rest re-joined with `|` as args. Then:
* `command` = the target pid's args. For display: the basename of argv0 plus the remaining args, truncated to 120 chars with "…".
* `children` = BFS over ppid→children from the target pid, excluding pid 1, pid 2 and the session self-PIDs. All descendants count, not just direct children.

Modal: width 500, warning icon, title `Quit "<name>" (PID <pid>)?`. It can't be closed while busy, and the mask doesn't close it.

Body, by phase:

* **confirm**:
  * muted line: `Owner: <user|unknown> · CPU x.x% · Memory y.y%`
  * the full command line in a mono code block, if known
  * "Quit sends SIGTERM: the process shuts itself down, flushing writes, closing connections and removing its lock files. It can also ignore the signal."
  * "Force Quit sends SIGKILL: the kernel ends the process immediately. Nothing is flushed or cleaned up, and unsaved work or in-flight requests are lost."
  * If there are children: a checkbox "Also quit its N child process(es)" (default checked), a list of up to 6 `pid · <short args (60 chars)>` plus "…and K more". When unchecked, it adds the note "The child processes will keep running, re-parented to init. Anything they hold — a listening port, a lock file — stays held."
  * If the owner differs from the session user: "Owned by <user> — ending it will need sudo on this server."
  * If probeFailed: warning block "This server's own session PIDs could not be read, so DevOpsFlow cannot confirm this is not your SSH connection. Check the process before continuing."
  * Footer buttons: `Cancel`, `Force Quit` (danger), `Quit` (primary).
* **needsSudo**: warning block `Permission denied. This process belongs to "<user>", so ending it needs root. DevOpsFlow will retry the same signal with sudo — nothing has been sent yet.`, then "Or run it yourself:" and the code `sudo kill -9 <pid>`. Footer: `Cancel`, `Retry <Quit|Force Quit> with sudo`.
* **needsPassword**: a password field (placeholder "Sudo password", autofocus, Enter submits). Prompt: "This server asks for a password before running sudo, and this session did not connect with one. Enter your sudo password to send the signal as root." After a rejection the text changes to "That sudo password was rejected by the server. Nothing was sent — check it and try again." and the field turns red. Scope note: "Kept in memory for this tab only, reused for further actions here, and never written to disk or into the command itself." Footer: `Cancel`, `Authenticate & <Quit|Force Quit>` (disabled while the field is empty).
* **stillRunning**: warning "Still running after 3 seconds — SIGTERM was ignored, or the shutdown is taking longer than that. Force Quit ends it immediately, without cleanup." Footer: `Cancel`, `Force Quit`.

#### 1.6.3 Signal algorithm

`pids = [target.pid, ...(includeChildren ? children.map(pid) : [])]`. Every pid must be a positive integer; otherwise refuse.

The signal command, run on the main `sessionId`:
* plain: `kill -TERM 1234 5678; echo "__EXIT__$?"`
* sudoN: `sudo -n kill -KILL 1234; echo "__EXIT__$?"`
* sudoS: `sudo -S -p '' kill -TERM 1234; echo "__EXIT__$?"`, sent via `ssh_execute_command_with_stdin` with `stdin = "<pw>\n"`

The exit code comes from `/__EXIT__(-?\d+)/` in stdout. Classify using `stderr + "\n" + stdout`:
1. `/sorry, try again|incorrect password|authentication failure/i` → badPassword
2. `/password is required|askpass|you must have a tty|no tty/i` → needsPassword
3. `/not permitted|permission denied|must be root/i` → permission
4. `/no such process/i` → gone (treated as success)
5. exit 0 → ok. Exit non-null and non-zero → permission. Otherwise → error.

Flow for `signal(TERM|KILL, {sudo, password})`:
1. Mode: `sudo ? (password ? sudoS : sudoN) : plain`.
2. If sudo, no password, and the result is needsPassword: look up a known password (tab memory → `connection.sudoPassword` → `connection.password` → `get_session_sudo_password`). If one is found, retry with sudoS.
3. Still needsPassword → phase `needsPassword`, remember the pending signal.
4. badPassword → clear the remembered password, mark rejected, phase `needsPassword`.
5. permission: if this wasn't sudo, go to phase `needsSudo`. If it was sudo, show toast error "sudo refused this on the server. Run manually: sudo kill -9 <pid>".
6. error → toast "<Quit|Force Quit> failed: <stderr|unknown error>".
7. Otherwise, wait for exit: poll every **500 ms** until a deadline of **3000 ms for TERM** or **1500 ms for KILL**:
   ```bash
   for p in 1234 5678; do S=""; [ -d /proc/$p ] && S=$(awk '{print $3}' /proc/$p/stat 2>/dev/null); echo "__STATE__$p:${S:-X}"; done
   ```
   Parse with `/__STATE__(\d+):(\S+)/g`. A pid is alive unless its state is `X` (gone) or `Z` (zombie). No markers means state unknown, which is treated as success. An empty alive list means gone. Past the deadline with pids still alive means "alive".
8. Alive after TERM → phase `stillRunning`. Alive after KILL → toast `Still running after SIGKILL: <name> (PID n)` or `<k> child processes (PID a, b)`.
9. Success → toast `<name> (PID n) terminated` or `<name> (PID n) and k child processes terminated`. Store the password used (if any) in tab memory, close the dialog, and re-fetch metrics.

The buttons map like this: `Quit` = TERM, plain. `Force Quit` = KILL, plain. `Retry … with sudo` = the pending signal with sudo and no password. `Authenticate & …` = the pending signal with sudo and the typed password.

## 2. Logs

Per-server tab "Logs" (CtrlOps instance tab key `"9"`). Layout: a 264 px **source rail** on the left (detected + custom log sources, grouped) and a **log viewer** on the right (toolbar, line list, footer). There is no polling: sources are detected once per connection, and the viewer reads a snapshot, then streams new lines live over a dedicated interactive shell.

Source: `InstanceDetailsPage-BYSULllB.js` lines ~21700-21790 (command builders), ~25440-25700 (live stream + strings), ~36330-38170 (rail, hooks, page). Shared viewer engine (line buffer, level detection, toolbar, download): `useBackupTracking-Cid1uwNq.js` lines ~1750-2100, ~5990-6380, ~32650-34760. The PM2 log view reuses the same engine (see the PM2 section).

### 2.1 Sessions and transports

| Purpose | Transport | Session id |
|---|---|---|
| Source discovery, snapshot reads, "load older", custom-path check, truncate/delete | `invoke("ssh_execute_command", { sessionId, command })` → `{ success, output \| data, stderr, exitCode, error }` | main session `instance-<tabId>` |
| Snapshot read with a sudo password | `invoke("ssh_execute_command_with_stdin", { sessionId, command, stdin })` (stdin = `"<password>\n"`) | main session |
| Live follow (streaming) | interactive PTY shell: `invoke("ssh_open_shell", { sessionId: shellKey, cols: 80, rows: 24, onData: Channel })`, then `invoke("ssh_write", { sessionId: shellKey, data })`, and `invoke("ssh_close_shell", { sessionId: shellKey })` on unmount | `shellKey = "instance-<tabId>::logs"` (PM2 viewer uses `::pm2`) |
| Download | script runner: `invoke("ssh_execute_private_command_with_stdin", { sessionId, command, stdin, timeoutMs: 85000 })` | main session |
| Save to disk | `invoke("plugin:dialog\|save", { options: { title: "Download log", defaultPath } })`, then `invoke("export_data_to_file", { path, data })` | local |
| Sudo password lookup | `invoke("get_session_sudo_password", { sessionId })` | main session |

Shell-quoting helper used everywhere (`ft`): `q(s) = "'" + s.replace(/'/g, "'\\''") + "'"`.

### 2.2 Source discovery

Runs **once** when `connectionStatus` becomes `"connected"` (flag is reset on disconnect, so it runs again after a reconnect). It runs again only when the user clicks **Rescan logs** in the rail header, or after a file is deleted. There is no timer.

Command (lines joined with `\n`, sent as one `ssh_execute_command`):

```bash
cat > /tmp/.dof_logs.sh << 'EOFLOGS'
#!/bin/bash
emit() {
  p="$4"
  if [ -e "$p" ]; then
    sz=$(stat -c%s "$p" 2>/dev/null || echo 0)
    mt=$(stat -c%Y "$p" 2>/dev/null || echo 0)
    rd=0; [ -r "$p" ] && rd=1
    echo "$1||$2||$3||$p||$rd||$sz||$mt"
  fi
}
if [ -f /etc/debian_version ]; then FAM=debian;
elif [ -f /etc/redhat-release ] || [ -f /etc/system-release ]; then FAM=rhel;
else FAM=unknown; fi
echo "!!L!!"
echo "FAM||$FAM"
emit web nginx-access file /var/log/nginx/access.log
emit web nginx-error file /var/log/nginx/error.log
for f in /var/log/nginx/*.log; do case "$f" in */access.log|*/error.log) ;; *) emit web nginx-vhost glob "$f";; esac; done
if [ "$FAM" = "rhel" ]; then
  emit web apache-access file /var/log/httpd/access_log
  emit web apache-error file /var/log/httpd/error_log
else
  emit web apache-access file /var/log/apache2/access.log
  emit web apache-error file /var/log/apache2/error.log
fi
for f in /var/log/caddy/*.log; do emit web caddy glob "$f"; done
emit web haproxy file /var/log/haproxy.log
for f in "$HOME"/.pm2/logs/*.log; do emit runtime pm2 glob "$f"; done
for f in /var/log/php*-fpm.log /var/log/php-fpm/*.log /var/log/php/*.log; do emit runtime php-fpm glob "$f"; done
for f in /var/log/supervisor/*.log; do emit runtime supervisor glob "$f"; done
for f in /var/log/gunicorn/*.log; do emit runtime gunicorn glob "$f"; done
if command -v systemctl >/dev/null 2>&1 && systemctl cat docker.service >/dev/null 2>&1; then echo "runtime||docker||journal||docker.service||1||0||0"; fi
emit database mysql file /var/log/mysql/error.log
emit database mariadb file /var/log/mariadb/mariadb.log
for f in /var/log/postgresql/*.log; do emit database postgres glob "$f"; done
for f in /var/log/redis/*.log; do emit database redis glob "$f"; done
for f in /var/log/mongodb/*.log; do emit database mongodb glob "$f"; done
if [ "$FAM" = "rhel" ]; then
  emit system syslog file /var/log/messages
  emit system auth file /var/log/secure
else
  emit system syslog file /var/log/syslog
  emit system auth file /var/log/auth.log
fi
emit system kernel file /var/log/kern.log
emit system fail2ban file /var/log/fail2ban.log
emit system ufw file /var/log/ufw.log
if command -v journalctl >/dev/null 2>&1; then echo "system||journal||journal||journalctl||1||0||0"; fi
if command -v docker >/dev/null 2>&1 && docker ps >/dev/null 2>&1; then
  docker ps --format "{{.Names}}" | while read name; do
    echo "containers||docker-container||docker||${name}||1||0||0"
  done
fi
echo "!!E!!"
EOFLOGS
bash /tmp/.dof_logs.sh
```

**Parsing** (`FE`):
1. Take the text between markers with `/!!L!!\s*([\s\S]*?)!!E!!/`. No match: `{ osFamily: "unknown", sources: [] }`.
2. Split on `\n`, trim, and drop empty lines. Split each line on `||`.
3. `FAM||<fam>` sets `osFamily` (`debian` | `rhel` | `unknown`). Nothing in the UI uses it.
4. Skip any other line with fewer than 7 fields: `[group, id, kind, path, readable, size, mtime]`.
5. De-duplicate by `path`; the first occurrence wins.
6. Build each source:
   - `group`: `web` | `runtime` | `containers` | `database` | `system`
   - `id` (type key), `kind`: `file` | `glob` | `journal` | `docker`, `path`
   - `unit = (kind === "journal" && path !== "journalctl") ? path : null` (so "Docker engine" → `unit = "docker.service"`)
   - `key = "<group>:<path>"`, `readable = field === "1"`, `size = Number || 0`, `mtime = Number || 0` (epoch seconds), `isCustom = false`
   - `label`/`icon` from the tables below.

Fixed labels (by `id`):

| id | label | icon |
|---|---|---|
| nginx-access | Nginx · access | web |
| nginx-error | Nginx · error | web |
| apache-access | Apache · access | web |
| apache-error | Apache · error | web |
| haproxy | HAProxy | web |
| docker | Docker engine | pm2 |
| mysql | MySQL · error | db |
| mariadb | MariaDB | db |
| syslog | System log | system |
| auth | Auth log | auth |
| kernel | Kernel log | system |
| fail2ban | fail2ban | auth |
| ufw | UFW firewall | auth |
| journal | systemd journal | system |

Prefixed labels: `"<prefix> · <basename without .log>"`. Prefixes are pm2→PM2, nginx-vhost→Nginx, php-fpm→PHP, postgres→PostgreSQL, redis→Redis, mongodb→MongoDB, caddy→Caddy, supervisor→Supervisor, gunicorn→Gunicorn, docker-container→Docker. Icons: pm2/supervisor/gunicorn/docker-container→pm2 (Zap); php-fpm→php (Code); postgres/redis/mongodb→db; nginx-vhost/caddy→web. Any other id: label = basename, icon = file.

Icon glyph map: web→Globe, db→Database, pm2→Zap, php→Code, auth→Shield, system→Settings, file→FileText.

Errors: if the invoke returns `success === false` with no output, throw `stderr || error || "Log detection failed"`. The error is kept in state; the rail then simply shows its empty state.

### 2.3 Custom paths

- **Persistence**: local IndexedDB store `"logPaths"`. Each record is `{ id: "<connectionId>::<path>", connectionId, path, label: basename(path), readable: bool, addedAt: Date.now() }`. On load, records for this connection are read. Any record with `hidden` set or an empty `path` is deleted. Each custom source is `{ group: "custom", id: "custom", kind: "file", path, unit: null, key: "custom:<path>", label, icon: "file", readable, size: 0, mtime: 0, isCustom: true, recordId }`.
- **Add UI** (rail footer): a monospace input (placeholder `/var/log/app.log`) and a green "+" button (title "Add this path"). Enter also submits. The button shows a spinner while adding. Errors appear in red under the input and clear when the user types.
- **Validation**, in order:
  - empty → "Enter a file path."
  - not starting with `/` → "Use an absolute path (starting with /)."
  - already in the custom list → "That path is already added."
- **Remote check** (`ssh_execute_command`), where `P` is the quoted path:
  ```bash
  if [ -d P ]; then echo IS_DIR; elif [ ! -e P ]; then echo MISSING; elif [ ! -f P ]; then echo NOT_FILE; elif [ -r P ]; then echo OK_R; else echo OK_NR; fi
  ```
  - `IS_DIR` → "That's a folder, not a log file. Add a file inside it — e.g. /var/log/syslog."
  - `NOT_FILE` → "Not a regular file, so it can't be read as a log."
  - `MISSING` → "File not found on the server."
  - `OK_NR` → save with `readable: false`. Otherwise `readable: true`.
  - Any thrown error shows `error.message`. Fallback text: "Could not add path."
- **Remove**: there is no separate "remove from list" action. The rail row's trash icon opens the **Delete file** confirmation (§2.9), which removes the file on the server. Once that succeeds, a custom entry's record is removed from IndexedDB, then discovery re-runs.

### 2.4 Source rail UI

- **Header**: "Log Sources" plus the total count (mono, dim). A **Rescan logs** icon button (RefreshArrow; shows a spinner and is disabled while discovery runs).
- **Search box**: placeholder "Search log files…", with an X button to clear. Filtering is a case-insensitive substring match on `label` or `path`.
- **Groups**, in this order: Web Servers (`web`), Runtime & Apps (`runtime`), Containers (`containers`), Databases (`database`), System & Auth (`system`), Custom Paths (`custom`). Sources with an unknown group go to Custom. Empty groups are hidden.
  - Inside a group, items are sorted by `mtime` descending, then by label (localeCompare).
  - Each group header is collapsible (chevron, uppercase label, item count). Groups start expanded.
- **Row**:
  - icon, label, and a meta line `"<size> · <age>"`.
  - Size: B/KB/MB/GB/TB at base 1024. Use one decimal when the value is below 10 (except bytes); omit when 0.
  - Age from `mtime`: `now` / `Ns` / `Nm` / `Nh` / `Nd`; omit when 0.
  - A Shield icon (tooltip "Needs sudo to read") appears when `readable === false`.
  - A hover-only Trash button (title "Delete this log file") appears for sources with a path whose kind is not `journal` or `docker`. While that delete runs, the row shows a spinner instead.
  - The active row has `aria-current`.
- **States**:
  - loading with no sources: nav skeleton
  - no sources: "No logs detected"
  - search with no match: "No logs match “<q>”" with a "Clear search" link
- **Plan gating** (CtrlOps-specific, optional in Rigs): some rows can be locked (`logs.files`). Locked rows are disabled, and clicking one opens an upsell. A "N more — upgrade" link sits under the list.
- **Default selection**: when nothing is selected, pick the first unlocked item in display order.
  - If the user is neither root nor in the sudo role (`preferReadable`), prefer instead the first `journal` source that is not `readable === false`, then the first readable source, then the first item.
  - If the active source disappears after a rescan, the selection resets.

### 2.5 Command builders (verbatim)

Definitions:

- `sudoPrefix(sudo, sudoStdin)` = `sudo ? (sudoStdin ? "sudo -S -p '' " : "sudo -n ") : ""`
- `isGz(path)` = `/\.gz$/i`
- `isJournal` = `kind === "journal"`
- `isDocker` = `kind === "docker"` (the path is the container name)
- Since map (seconds): `{ "10m": 600, "1h": 3600, "6h": 21600, "24h": 86400, "7d": 604800 }`
  - journal since flag: ` --since "-<secs>s"`
  - docker since flag: ` --since <secs>s`
  - `all` → empty string

Journal core (`Ko(src, sudoPfx, since, extra)`):
```
${sudoPfx}journalctl${unit ? ` -u ${q(unit)}` : ""}${extra}${journalSince(since)} --no-pager -o short-iso
```

**Snapshot read** (`qS`, with `lines` = N):
- journal: `Ko(src, pfx, since, " -n N")`
- docker: `${pfx}docker logs --tail N${dockerSince} ${q(path)}`
- gz file: `${pfx}zcat -- ${q(path)} | tail -n N`
- file: `${pfx}tail -n N -- ${q(path)}`

**Load older** (`JS`, loaded = lines already in the buffer, chunk = page size, total = loaded + chunk). Let `drop = loaded > 0 ? awk -v k=<loaded> '{ if (NR>k) print buf[NR%k]; buf[NR%k]=$0 }' : cat`. This prints the first `total-loaded` lines, which drops the newest `loaded` lines that are already shown.
- journal: `Ko(src, pfx, since, " -n <total>") | <drop>`
- docker: `${pfx}docker logs --tail <total>${dockerSince} ${q(path)} | <drop>`
- gz: `${pfx}zcat -- ${q(path)} | tail -n <total> | <drop>`
- file: `${pfx}tail -n <total> -- ${q(path)} | <drop>`

**Live follow** (`XS`; sudo is only ever `sudo -n` here):
- journal: `Ko(src, pfx, since, " -n N -f") + " 2>&1"` → e.g. `journalctl -u 'nginx.service' -n 200 -f --since "-3600s" --no-pager -o short-iso 2>&1`
- docker: `${pfx}docker logs -f --tail N${dockerSince} ${q(path)} 2>&1`
- file: `${pfx}tail -n N -F -- ${q(path)} 2>&1`
- `.gz` files never follow.

**Download source command** (`QS`; no sudo prefix, because the whole script is run with sudo when needed; `maxLines` is a plan cap, normally null):
- journal: `Ko(src, "", "all", maxLines ? " -n M" : "")`
- docker: `docker logs${M ? ` --tail M` : ""} ${q(path)}`
- gz: `zcat -- ${q(path)} | ${M ? `tail -n M` : "cat"}`
- file: `M ? tail -n M -- ${q(path)} : cat -- ${q(path)}`

**Truncate**: `${s}truncate -s 0 -- ${q(path)} || ${s}sh -c "> ${q(path)}"`.
**Delete**: `${s}rm -f -- ${q(path)}`.
In both, `s = "sudo -n "` only when the source is unreadable and the user is not root.

### 2.6 Snapshot read and error classification

`fetchSnapshot(source, lines, { forceSudo, since })`. A request counter discards stale responses. On a source change the buffer is cleared, and status is set to `loading`.

1. `useSudo = canSudo && (forceSudo || (!isRoot && source.readable === false))`, where `canSudo = isRootUser || role === "sudo"` (role comes from the header's SUDO detection).
2. If `useSudo`, resolve the password:
   - First use the cached in-memory password for this session+connection.
   - Otherwise use `connection.sudoPassword || connection.password || invoke("get_session_sudo_password", { sessionId })`.
   - With a password: build the command with `sudo -S -p '' ` and run it with `ssh_execute_command_with_stdin` (stdin `"<pw>\n"`).
   - Without one: build it with `sudo -n ` and run `ssh_execute_command`.
3. Classify `(stderr, exitCode)` with `tr`, in this order:
   - `permission` if stderr matches `/permission denied/i`, `/sudo:\s.*(password is required|no tty|not allowed|a terminal is required)/i`, or `/operation not permitted/i`
   - `notfound` if `/no such file or directory|cannot open|does not exist/i`
   - `error` if `exitCode` is non-zero and stderr is non-empty
   - otherwise `ok`
4. If the result is `permission`, sudo was not used, the user is not root and `canSudo`, retry once with sudo.
5. Outcomes:
   - `permission`: clear the buffer and set status `permission`. If a password was used, mark it **rejected** and forget the cached password.
   - `notfound`: status `notfound`.
   - `error`: status `error`, with `{ message: stderr.trim(), exitCode, ms }`.
   - A thrown error also gives `error`, with `message`.
   - `ok`: parse the output into the buffer (raw mode, §2.8) and set status `ok`. `hasMore = parsedLineCount >= lines && parsedLineCount < 20000`.

### 2.7 Live follow (streaming shell)

- **Opening the shell**: the first follow calls `ssh_open_shell` on `instance-<tabId>::logs`. On `-shell-connected` it writes the init line `PS1=''; unset PROMPT_COMMAND; stty -echo 2>/dev/null` followed by `\n`, then starts the stream.
- **Writes**: every write is `ssh_write { data: command + "\n" }`, serialised per shell.
- **Start a stream**: write `echo '__LOGS_''BEGIN__'; <follow command>`. The marker `__LOGS_BEGIN__` is split in two halves inside quotes, so the shell's own echo of the command can never contain the whole marker.
- **Output filtering**, applied to each chunk from the Channel (`{ output, raw }`):
  1. Strip ANSI/terminal escapes using these regexes in order: `/\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)?/g`, `/\x1b\[[0-9;?]*[ -/]*[@-~]/g`, `/\x1b[()][0-9A-Z]/g`, `/\x1b[()]/g`, `/\x1b[=>]/g`, `/\x1b[A-Z\\]/g`.
  2. Until the marker has been seen, append to a carry buffer. If it does not contain `__LOGS_BEGIN__`, keep the last 14 chars as carry and emit nothing. Once it is found, emit only what comes after the first `\n` following the marker. After that, pass all text through.
- **First chunk**:
  - If it matches the failure regex below, the stream is treated as failed. It is stopped, and a snapshot read runs instead, which shows the proper error panel:
    `/^(?:tail: cannot open .*(?:permission denied|no such file)|tail: .*: is a directory|sudo: .*(?:password is required|a terminal is required|no tty)|journalctl: .*permission|error response from daemon|error: no such container)/im`
  - Otherwise the buffer is reset and fed from this chunk, and the view jumps to the bottom.
- **"Tail done" detection**: 400 ms after the first output, `firstRead` becomes false and `liveFrom` is set to the next line id. Lines after that are "new" and get a green left accent. If no output arrives within **2000 ms**, `firstRead` is also set to false.
- **Stop / restart**:
  - Stop writes a Ctrl-C byte (`"\x03"` + `\n`).
  - Restart with new parameters: write Ctrl-C, wait **250 ms**, then start the new stream.
  - On unmount: Ctrl-C, then `ssh_close_shell`.
- **Live-connection budget**, counted per app tab across all live viewers:
  - Opening when 6 are already open is refused. Toast: "6 live connections are open. Close one to open another." The viewer falls back to a one-time read with the footer "Live updates are off: 6 live connections are open." and a Follow action.
  - When the count is exactly 4 before opening, show the warning "5 live connections are open. Each one uses its own SSH connection."
- **UI throttling**: buffer updates re-render at most every **100 ms**.

**Opening a source** (`open`):
1. If the user explicitly stopped live, do a snapshot read only.
2. If the path ends in `.gz`: snapshot read. Mode is "one-time gz". Footer: "One-time read. Compressed files cannot follow." The Follow control is disabled with the tooltip "Compressed files cannot follow."
3. If the source does not need sudo (readable, or the user is root): start following directly. Nothing else is read first; the stream's `-n N` provides the tail. If following is refused by the budget, use mode "capped" and do a snapshot read.
4. Otherwise (the source needs sudo):
   - Do a snapshot read with sudo first.
   - If it succeeded with `sudo -n` (passwordless), start following with `sudo -n`.
   - If a password was needed, use mode "one-time sudo". Footer: "One-time read. This log needs a sudo password for live view." Follow is disabled with the tooltip "This log needs a sudo password, so live view is off."

A source re-opens when any of these changes: the source key, the line count, the server-side since (journal/docker only), or the reload counter. When the tab is hidden, following stops. When it is shown again, the source re-opens, unless the user had stopped live and nothing changed. On disconnect the stream is dropped and the panel shows "Disconnected".

### 2.8 Line buffer and parsing

- **Raw mode** (server logs): each `\n`-separated line becomes an entry. A trailing partial line is held until its newline arrives.
- **Entry fields**: `{ id, ms, text, full, level, service: null, kind: "line", cut }`.
  - Lines longer than 10000 chars are truncated for display and suffixed `… (cut)`.
  - A single partial line longer than 4 MiB is flushed as-is.
- **Capacity**: the buffer holds 5000 lines. The oldest lines are dropped, and a note "N older lines are not shown." is displayed. Loading older lines raises the cap to 20000 lines.
- **Pause**: new lines go to a `held` list (capped the same way). The footer shows "Stream paused · N new lines". Resume merges the held lines in; any that were dropped are reported as "N lines dropped while paused."
- **Timestamp detection** (`Lp`, first 160 chars). Try these in order:
  1. `/\[(\d{2})\/([A-Za-z]{3})\/(\d{4}):(\d{2}):(\d{2}):(\d{2}) ([+-]\d{4})\]/` (nginx/apache CLF, zoned)
  2. `/^\[[A-Za-z]{3} ([A-Za-z]{3}) (\d{1,2}) (\d{2}):(\d{2}):(\d{2})(?:\.\d+)? (\d{4})\]/` (apache error log)
  3. `/^([A-Za-z]{3})\s+(\d{1,2}) (\d{2}):(\d{2}):(\d{2})\b/` (syslog). Uses the current year; if the result is more than one day in the future, use the previous year.
  4. `/(?:^|[\s[(])(\d{4})[-/](\d{2})[-/](\d{2})[T ](\d{2}):(\d{2}):(\d{2})(?:[.,](\d{1,9}))?(?:\s?(Z|UTC|GMT|[+-]\d{2}:?\d{2})(?![\d:]))?/` (ISO / journal short-iso), only if the match index is ≤ 40. `Z`/`UTC`/`GMT` mean UTC. `±HH:MM` and `±HHMM` are offsets. With no zone, local time is assumed.
  5. `/\b(\d{1,2}) ([A-Za-z]{3}) (\d{4}) (\d{2}):(\d{2}):(\d{2})/` (e.g. redis), only if the index is ≤ 40.

  Values are range-checked: month 0-11, day 1-31, hour ≤ 23, minute ≤ 59, second ≤ 60.
- **Level detection** (`AE`). The result is `INF`/`WRN`/`ERR`/`DBG` or null. Try in order:
  1. **JSON object line** (`{...}`): first key found among `level, severity, log.level (or log.level nested), loglevel, lvl, levelname`, matched case-insensitively.
     - Numeric value < 10 (syslog scale): ≤3 ERR, 4 WRN, 5-6 INF, 7 DBG.
     - Numeric value ≥ 10 (bunyan/pino scale): ≥50 ERR, ≥40 WRN, ≥30 INF, else DBG.
     - String value: word map (below).
  2. **logfmt**: `/(?:^|\s)(?:level|lvl)=("?)(\w+)\1/i`, then the word map.
  3. **Bracket tag** within the first 80 chars, starting before index 40: `/\[([^[\]\n]{1,24})\]/g`. Single letters map e/w/i/d. Also: word map, `note`→INF, `system`→INF.
  4. **glog prefix** `/^([IWEF])\d{4} /` (I→INF, W→WRN, E/F→ERR). Otherwise, strip a leading prefix with:
     `/^\s*(?:(?:\d{4}[-/]\d{2}[-/]\d{2}(?:[T ]\d{2}:\d{2}:\d{2}(?:[.,]\d+)?)?(?:Z|[+-]\d{2}:?\d{2})?|\d{2}:\d{2}:\d{2}(?:[.,]\d+)?)(?:\s+(?:UTC|GMT))?\s*)?(?:[|-]\s*)?(?:\[[^\]\n]*\]:?\s*)*(?:[A-Za-z_][\w.-]*\[\d+\]:\s*|\d+:\s*)?/`
     (applied to the first 400 chars). If the remainder starts with `LOG:` → INF. Else take the first word with `/^([A-Za-z]+\d?)(?=[\s:|[]|$)/` and apply the word map.
  5. **HTTP status**: `"(GET|POST|...)\s[^"]*"\s+(\d{3})` (access log), or `/(?:^|\s)(?:GET|POST|PUT|PATCH|DELETE|HEAD|OPTIONS)\s+\/\S*\s+([1-5]\d{2})(?=\s|$)/`. Status ≥500 → ERR, ≥400 → WRN, otherwise null (stop here, no keyword fallback).
  6. **Keywords** (non-JSON lines, first 2000 chars):
     - `/\b(error|err|fatal|fail(ed|ure)?|critical|crit|emerg|alert|panic|exception|denied|refused|segfault)\b/i` → ERR
     - `/\b(warn(ing)?|deprecated|notice|retry|slow)\b/i` → WRN

  Word map:
  - ERR: error, err, fatal, crit, critical, panic, emerg, emergency, alert, severe
  - WRN: warn, warning, wrn
  - INF: info, inf, notice, information
  - DBG: debug, dbg, trace, trc, verbose, fine, debug1-debug5
- **Continuation lines** inherit the previous line's level. A line is a continuation if it matches `/^(\s+\S|at\s|Caused by|Traceback|\.\.\. \d+ more|\s*\^)/` or, after the prefix strip, `/^(?:STATEMENT|DETAIL|HINT|CONTEXT|QUERY|LOCATION):/`.
- **Highlight segments** per line:
  - timestamp span (tone "time")
  - HTTP status code: tone ok (2xx) / redirect (3xx) / client (4xx) / server (5xx)
  - level token (tone = level)
  - search matches (case-insensitive)
- **JSON lines** (`{...}` or `[...]` that parse) get a chevron toggle ("Open JSON" / "Close JSON") that shows the pretty-printed JSON with 2-space indent.

### 2.9 Viewer toolbar and controls

Left to right:

1. **lines ▾** (tooltip "Lines to tail"): options 100, 200, 500, 1000, 5000. Default 200. Persisted globally in localStorage `ctrlops.logs.lineCount`, so the choice applies to every log viewer. Changing it re-opens the source.
2. **since ▾** (tooltip "Show the logs since a time"): All, 10 min, 1 h, 6 h, 24 h, 7 days.
   - **journal / docker sources**: server-side. Added to the command and triggers a re-read.
   - **file sources**: client-side filter on the loaded lines by parsed time. A line with no time inherits the last seen time. A note row "Looks only at the N loaded lines. Load older to look further back." is shown.
   - Disabled, with tooltip "These lines have no time.", when it is client-side and no loaded line has a time.
3. **Level chips** INF / WRN / ERR / DBG, each with a coloured dot and a count of loaded lines at that level.
   - Toggling turns on a multi-select filter. When any chip is on, only lines with those levels are shown.
   - Tooltip: INFO / WARN / ERROR / DEBUG, plus " — shown" when on.
   - Colours: INF #7ee578, WRN #f5b301, ERR #ff365f, DBG #93c5fd.
4. **Search** (placeholder "Search logs…", X to clear; 150 ms debounce): case-insensitive substring match on the line text. Matches are highlighted.
5. **Count**: "X of Y lines" (shown / loaded).
6. **Toggles**:
   - **Follow / Pause / Resume**. When not following, this is a Play button titled "Follow" that starts the stream; disabled with a reason in the gz/sudo cases. When following, it is Pause/Resume.
   - **Timestamps** (Clock): default **off** for server logs. Shows local `HH:MM:SS` in a gutter (`--:--:--` when a line has none). The tooltip has the UTC time and date. Disabled ("These lines have no time.") when no line has a time.
   - **Wrap** (tooltip "Wrap long lines"): default on, persisted in `ctrlops.logs.wrap`.
   - **Color lines by level** (Palette): default off, persisted in `ctrlops.logs.lineColor`.
     - When on, the whole line text is tinted: ERR red-400, WRN amber-300, DBG #93c5fd, INF/none #a6e22e at 90% opacity.
     - Whatever this toggle says, WRN and ERR rows always get a faint background and a 2 px left bar, and the level label column is always coloured.
   - **Select lines** (ListChecks): selection mode, described below.
   - **Copy selected lines**: shown only when there is a selection.
7. **Actions**:
   - **Clear view** (Trash) asks first in a popconfirm: "Clear the log view?" / "This removes the lines on screen. The logs on the server stay; Reload shows them again." / buttons Clear (danger), Cancel. It clears only the client buffer.
   - **Reload logs** (spinner while busy) re-opens the source. When the first read finishes, toast "Reloaded log tail".
   - **Download logs**: §2.10.
   - **Expand / Collapse log view** (Maximize2/Minimize2): hides the source rail so the viewer takes the full width.
8. **"…" More actions** menu (MoreHorizontal). Present only for sources that have a path and whose kind is not journal or docker:
   - "Truncate file…" (danger)
   - "Delete file…" (danger)

   Both open the confirmation modal:
   - Title: "Truncate this log file?" or "Delete this log file?"
   - Rows: **File**: path. **What changes**: "The file becomes empty." / "The file is removed from the server." **What stays**: "The file and its permissions." / "The other logs on this server." **Undo**: "You cannot undo this." (shown as a warning).
   - It also shows the exact command that will run, in a script preview.
   - Confirm button "Truncate" / "Delete". Esc closes; cancel is blocked while busy.
   - The command runs with `ssh_execute_command`. If the invoke returns `success === false`, show a failure notice inside the modal ("CtrlOps cannot truncate this log file." / "CtrlOps cannot delete this log file."). The notice has the message and a copyable report (Log, Command, Time).
   - Special case: deleting a custom path whose stderr matches `/is a directory/i` only removes it from the list. Toast: "Removed from the list. The folder on the server was not touched."
   - On success:
     - Truncate: toast "Log cleared", then reload (resolves when the reload finishes or after 8 s).
     - Delete: toast "Log file deleted". If it was a custom entry, remove its record, then re-run discovery.

**Header row** above the toolbar: the source label in bold, then the path in mono (`journal · <unit>` for a unit, or "systemd journal"), then a copy button ("Copy path").

**Keyboard**: Cmd/Ctrl+F while the viewer has focus focuses and selects the search box (captured on the viewer card). Copying a native text selection that spans 2 or more lines copies formatted lines: `[HH:MM:SS ]LEVEL text`, with the time only if timestamps are on. Toast: "Copied N lines".

**Selection mode**:
- Click a line to toggle it. Shift+click selects a range. Click-dragging across lines toggles all of them.
- A bar shows "N lines selected" (or the hint "Click or drag over lines to select them. Do it again to clear them. Shift + click selects a range.") with "Select all N shown", "Clear selection", and "Download selected".
- **Download selected** writes the selected lines as `[service | ][ts ]text`. The save dialog's default name is `<name>-logs-selected-YYYYMMDD-HHMMSS.txt`. Secrets are redacted.

**Per-line hover actions**: "Copy line" (copies the full line).

**Day separators**: a row `— Sun 3 Mar —` is inserted whenever the local date changes between timed lines. One is also inserted before the first line if its date is not today.

**Load older** appears at the top of the list once the tail has loaded:
- Button label: "Load N older lines". When live, it reads "Stop live and load N older lines" (clicking it stops following first). While loading: "Loading older lines…".
- It also triggers automatically 160 ms after the user scrolls to the top. Auto-load does not happen while live, while filters or search are active, or under a plan cap.
- Page size = the current lines value.
- End notes:
  - "Beginning of log"
  - "No older lines in this time range." (server-side since is active)
  - "20,000-line limit reached. Download the log to see more."
- Errors from the read:
  - permission → "Lost read access to this log."
  - notfound → "The log was rotated or removed."
  - other → stderr, or "Could not read older lines."
  - These show in a notice "CtrlOps cannot read the older lines." with a Retry button.

**Auto-scroll**: the list follows the bottom while auto-scroll is on, not paused, not in selection mode, and no text is selected. Scrolling up turns auto-scroll off and shows a "Jump to latest" button.

### 2.10 Download (full log)

1. Open a save dialog: title "Download log", default name `<label>-logs-YYYYMMDD-HHMMSS.txt` (label is sanitised; fallback "log").
2. Generate a random file id, 16 hex chars, validated with `/^[a-f0-9]{16}$/`.
3. Run the prepare script (below) through the script runner.
   - Access mode is `sudoPassword` when the source needs sudo (unreadable and not root, or sudo was used for the read) and the user can sudo. If no password can be resolved, fall back to `sudoNoPassword`. Otherwise use `plain`.
   - Prepare script (`<CMD>` = the download source command from §2.5; `<ID>` = file id; `52428800` = 50 MiB):
   ```sh
   export PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/sbin:/usr/bin:/bin:$PATH"
   umask 077
   u=${SUDO_USER:-}; h=$HOME
   if [ -n "$u" ] && [ "$(id -u)" = 0 ]; then h=$(getent passwd "$u" 2>/dev/null | cut -d: -f6); [ -n "$h" ] || h=$HOME; fi
   d="$h/.cache/ctrlops/tmp"
   mkdir -p "$d" 2>/dev/null && [ -w "$d" ] || { echo "DL_PATH="; echo "DL_SIZE=0"; echo "DL_TRUNCATED=0"; echo "DL_RC=125"; exit 0; }
   f="$d/<ID>.log"
   { <CMD> 2>&1; echo "$?" > "$f.rc"; } | tail -c 52428801 > "$f"
   rc=$(cat "$f.rc" 2>/dev/null); rm -f "$f.rc"; case "$rc" in ""|*[!0-9]*) rc=1 ;; esac
   s=$(wc -c < "$f" 2>/dev/null | tr -d ' '); s=${s:-0}; t=0
   if [ "$s" -gt 52428800 ]; then t=1; tail -n +2 "$f" > "$f.2" && mv "$f.2" "$f"; s=$(wc -c < "$f" | tr -d ' '); fi
   if [ -n "$u" ] && [ "$(id -u)" = 0 ]; then chown "$u" "$h/.cache" "$h/.cache/ctrlops" "$d" "$f" 2>/dev/null; fi
   echo "DL_PATH=$f"
   echo "DL_SIZE=$s"
   echo "DL_TRUNCATED=$t"
   echo "DL_RC=$rc"
   ```
   - Parse output lines with `/^([A-Z_]+)=(.*)$/`.
     - Empty `DL_PATH` → error "The server did not write the log file."
     - Non-zero `DL_RC` → error "The command to read the log ended with exit code N." (strict mode).
4. Fetch the file in 4 MiB chunks, each with this script (plain access), then base64-decode:
   ```sh
   export PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/sbin:/usr/bin:/bin:$PATH"
   u=${SUDO_USER:-}; h=$HOME
   if [ -n "$u" ] && [ "$(id -u)" = 0 ]; then h=$(getent passwd "$u" 2>/dev/null | cut -d: -f6); [ -n "$h" ] || h=$HOME; fi
   d="$h/.cache/ctrlops/tmp"
   f="$d/<ID>.log"
   [ -f "$f" ] || { echo DL_GONE; exit 0; }
   tail -c +<offset+1> "$f" | head -c <size> | base64
   ```
5. Decode as UTF-8, strip ANSI, and redact secrets: private-key blocks, AWS key ids/secrets, `Bearer` tokens, `--password=`-style flags, `SECRET/TOKEN/PASSWORD…=value` pairs, `scheme://user:pass@` URLs. If the file was truncated, prefix the line `[CtrlOps removed the older lines. The file keeps the last 50 MB.]`. Write with `export_data_to_file`. Toast: "Downloaded <filename>".
6. Always clean up afterwards (best effort):
   ```sh
   u=${SUDO_USER:-}; h=$HOME
   if [ -n "$u" ] && [ "$(id -u)" = 0 ]; then h=$(getent passwd "$u" 2>/dev/null | cut -d: -f6); [ -n "$h" ] || h=$HOME; fi
   d="$h/.cache/ctrlops/tmp"
   rm -f "$d/<ID>.log" "$d/<ID>.log.rc" "$d/<ID>.log.2"
   ```
7. On failure, show the notice "CtrlOps cannot download the log." with the message, a report, Retry, and Dismiss.

**Script runner wrapper**, shared app infrastructure (`ssh_execute_private_command_with_stdin`):
- The command sent is:
  ```
  sh -c '<P>t=$(mktemp 2>/dev/null) || exit 125; trap '"'"'rm -f "$t"'"'"' EXIT; trap '"'"'exit 129'"'"' HUP; trap '"'"'exit 130'"'"' INT; trap '"'"'exit 143'"'"' TERM; head -c <BYTES> > "$t"; <RUN>; r=$?; rm -f "$t"; exit $r'
  ```
  This is the single-quoted form of the inner script. `<P>` is `IFS= read -r p; ` only for `sudoPassword`.
- `<RUN>` by mode:
  - plain: `sh "$t"`
  - sudoNoPassword: `sudo -n sh "$t"`
  - sudoPassword: `printf '%s\n' "$p" | sudo -k -S -p '' sh "$t"`
- stdin is `[password + "\n" if sudoPassword] + "exec </dev/null\n" + script (newline-terminated)`.
- `<BYTES>` is the UTF-8 byte length of `"exec </dev/null\n" + script`.

### 2.11 Panels (viewer states), in priority order

- **No source selected**: FileText icon. "Select a log source" / "Pick a log on the left, or add a custom path." (The Follow control is disabled with that reason.)
- **Disconnected**: AlertCircle. "Disconnected" / "The server connection dropped. Reconnect to continue."
- **Following**: no panel; the list renders.
- **permission + canSudo**: Shield. "Permission denied" / "This log needs sudo, and this server asks for a password."
  - A password input with the prompt "Type the sudo password to read this log." and an **Unlock** primary button (loading while the read runs).
  - Submit (Enter or Unlock) caches the password for this session and re-reads with `sudo -S`.
  - If the password is rejected (permission again with a password), show "The server did not accept that password. Check it, or ask an admin to give this account access."
  - The password is held in memory only (it is cleared when the session or connection changes) and is not persisted.
- **permission without sudo**: Shield. "Permission denied" / "This log needs elevated access your account doesn't have. Ask an admin, or open it with an account that has sudo."
- **notfound**: FileText. "File not found" / "The log may have been rotated or removed. Try Reload." + Reload button.
- **error**: AlertTriangle. "CtrlOps cannot read this log.", with stderr as the description. Rows: Step `logs-read`, Log path/unit, Error kind `read_failed`, Exit code, Time `N.N s`. Copyable report + Reload button.
- **ok with 0 lines**: FileText. "This log file is empty." + Reload.
- **Loading**: a logs skeleton. Shown while following during the first read, or while the snapshot status is idle/loading, and no lines have arrived yet.
- **Empty while following** (tail finished, no lines): pulsing live dot. "No output yet." / "This log has no lines yet. New lines show here." The footer is shown.
- **Filters hide everything**: "No lines match “q”" (or "No lines match the filters"), with "Clear search" and/or "Clear filters" buttons. Clear filters also resets a client-side since to All.

**Footer** (under the list):
- following: green "streaming — following new output"
- one-time sudo: dim "One-time read. This log needs a sudo password for live view."
- one-time gz: dim "One-time read. Compressed files cannot follow."
- capped: warning "Live updates are off: 6 live connections are open." + Follow
- otherwise: dim "Not following" + Follow
- paused: "Stream paused · N new lines"

### 2.12 State reset rules

- Viewer UI state (levels, query, since, paused, timestamps, wrap, colour, expanded, open JSON) is kept in memory per viewer id `logs:<sessionId>`, so it survives switching tabs.
- Changing the source resets `levels`, `query`, `since`, and `jsonOpen`, and sets `paused = false`. Changing the source also resets the selection, the typed sudo password, and the one-time mode.

### 2.13 Notes for Rigs

- CtrlOps plan gating (`logs.files` locked rows, `logs.lines` cap/upsell, "manual" older loading under a cap) can be dropped.
- Analytics events (`LOGS.SOURCES_DETECTED`, `SOURCE_OPEN`, `ACTION`, `DOWNLOAD`, `FOLLOW_TOGGLE`, `LOAD_OLDER`, `SUDO_RETRY`, `CUSTOM_PATH_ADD`, `CLEAR`, `DELETE`) can be dropped.
- "Explain with AI" on ERR lines is excluded.
- The discovery script writes `/tmp/.dof_logs.sh` and never deletes it. Rigs could instead pipe the script to `bash -s`.

## 3. PM2

Sidebar tab key `"3"`, label "PM2". The panel has four parts: a detection hook, an install flow, a list poller, and actions. It's scoped to the **SSH login user**: PM2 runs one daemon per OS user, so this list only shows that user's processes. That's stated in the header info popover.

Header info popover ("PM2 Process Manager"): "Every process PM2 keeps alive on this server — start, restart, reload with zero downtime, scale across CPU cores, and stream logs without opening a shell." / "PM2 runs a separate daemon per OS user, so this list shows only the processes owned by the user this session is connected as:" `<user>` / "Another user — or root — has their own independent PM2 list that never appears here." / "To see or manage those, connect to the server as that user."

### 3.1 Detection (probe)

This runs on `auxSessionId` when the tab becomes active and the connection is `connected`. The result is cached in memory per `auxSessionId::connectionId` and cleared on disconnect. The probe is forced (cache bypassed) when the last status was `missing`, `inaccessible` or `readonly`, after an install succeeds, and when the user clicks Retry. Command (verbatim):

```bash
echo PM2_SHELL_OK; case "$-" in *r*) echo PM2_BLOCKED=restricted-shell;; esac; PFS="$(getent passwd "$(id -un)" | cut -d: -f7)"; [ -n "$PFS" ] && echo "PM2_LOGIN_SHELL=$PFS"; case "$PFS" in *rbash|*rksh|*rzsh|*nologin|*false|*lshell|*scponly|*rssh) echo PM2_BLOCKED=login-shell;; esac; if [ -z "$HOME" ]; then echo PM2_BLOCKED=no-home; else PFD="$HOME"; [ -d "$HOME/.pm2" ] && PFD="$HOME/.pm2"; echo "PM2_PROBE_DIR=$PFD"; if touch "$PFD/.ctrlops_pm2_wt.$$"; then rm -f "$PFD/.ctrlops_pm2_wt.$$"; else echo PM2_BLOCKED=not-writable; fi; fi; D='export NVM_DIR="${NVM_DIR:-$HOME/.nvm}"; [ -s "$NVM_DIR/nvm.sh" ] && . "$NVM_DIR/nvm.sh" >/dev/null 2>&1; command -v fnm >/dev/null 2>&1 && eval "$(fnm env 2>/dev/null)"; export PATH="$HOME/.volta/bin:$HOME/.local/bin:/usr/local/bin:/usr/bin:/usr/local/sbin:$PATH"; PP="$(command -v pm2 2>/dev/null)"; [ -z "$PP" ] && PP="$(find "$NVM_DIR/versions" -maxdepth 3 -name pm2 -type f 2>/dev/null | head -n1)"; if [ -n "$PP" ]; then if [ -x "$PP" ]; then echo "$PP"; else echo "PM2_NO_ACCESS=$PP"; fi; else echo PM2_NOT_INSTALLED; fi; NP="$(command -v node 2>/dev/null)"; [ -z "$NP" ] && NP="$(find "$NVM_DIR/versions" -maxdepth 3 -name node -type f 2>/dev/null | head -n1)"; [ -n "$NP" ] && echo "$NP" || echo NODE_NOT_FOUND; nproc 2>/dev/null || grep -c ^processor /proc/cpuinfo 2>/dev/null || echo 1; echo "PM2_USER=$(whoami)"; echo "PM2_HOME_DIR=$HOME"; echo "PM2_NODE_OPTIONS=$NODE_OPTIONS"'; LS="$(getent passwd "$(id -un)" 2>/dev/null | cut -d: -f7)"; [ -n "$LS" ] || LS="$SHELL"; case "$LS" in */zsh|*/bash) ;; *) LS=bash;; esac; "$LS" -ilc "$D"; echo "__PM2_EXIT__$?"
```

The inner script runs in the user's **interactive login shell** (`-ilc`). That's how nvm, fnm, volta and `.bashrc` PATH edits get picked up. CtrlOps uses this same login-shell wrapper for every install command:
`D='<script>'; LS="$(getent passwd "$(id -un)" 2>/dev/null | cut -d: -f7)"; [ -n "$LS" ] || LS="$SHELL"; case "$LS" in */zsh|*/bash) ;; *) LS=bash;; esac; "$LS" -ilc "$D"; echo "__PM2_EXIT__$?"`

**Parse.**
1. Strip the exit marker. Match `__PM2_EXIT__(\d+)\s*$`: the output is everything before it, and `exitCode` is the number (or null if missing). If `exitCode` is null and the result isn't read-only, treat it as an error: "The server's reply was cut short before the check finished, so pm2 could not be detected. This is usually a slow login shell — try again."
2. Split into trimmed, non-empty lines. "Last prefixed value" means the last line that starts with the prefix, with the prefix removed. Read these:
   * `user = PM2_USER=`, `homeDir = PM2_HOME_DIR=`, `isRoot = user === "root"`, `nodeOptions = PM2_NODE_OPTIONS=`, `inaccessiblePath = PM2_NO_ACCESS=`.
   * Read-only check:
     * No line starts with `PM2_SHELL_OK` → readOnly, reason `shell-blocked`.
     * Otherwise, among the `PM2_BLOCKED=` values, the first match in the order `login-shell`, `restricted-shell`, `no-home`, `not-writable` → readOnly with that reason.
     * Also keep `loginShell = PM2_LOGIN_SHELL=` and `probeDir = PM2_PROBE_DIR=`.
   * Remaining lines are those not starting with any of the prefixes above or `PM2_SHELL_OK`, `PM2_BLOCKED=`, `PM2_LOGIN_SHELL=`, `PM2_PROBE_DIR=`. From those:
     * `cores` = the last all-digit line (minimum 1).
     * `nodePath` = the last line that starts with `/` and ends in `/node`. `nodeDir` is that path minus `/node`.
     * `pm2Path` = null if any line contains `PM2_NOT_INSTALLED`, otherwise the last line that starts with `/` and ends in `/pm2`.
3. Status:
   * readOnly → `readonly`
   * no nodeDir → `missing` with `nodeMissing = true`. pm2Path is forced to null, and `pm2Present = !!pm2Path` is kept.
   * pm2Path set → `ready`
   * inaccessiblePath set → `inaccessible`
   * otherwise → `missing` (pm2 missing, node present).
   * While the probe runs the status is `probing`, and `error` if it threw.

### 3.2 Not-ready screens

While `probing` or `idle`, a centered spinner shows. On re-probe, the previous status screen stays up instead of the spinner.

* **readonly**: lock icon, title "Read-only user — PM2 not allowed", and a description that depends on the reason.
  * login-shell or restricted-shell: "This account (<user>) logs in with a restricted shell (<loginShell>), which cannot run PM2 or manage its processes. A read-only / restricted user cannot use PM2 here — connect with an account that has a normal login shell."
  * not-writable: "This account (<user>) has no write permission to <probeDir>. PM2 keeps its process list, logs and daemon socket there, so it cannot run at all — a read-only / restricted user cannot use PM2 here."
  * no-home: "This account (<user>) has no home directory, and PM2 needs one for its process list, logs and daemon socket. Use an account with a writable home directory."
  * shell-blocked: title "This account cannot run commands", description "The login shell for this account (<user>) refused to run commands, so PM2 cannot be used or even detected. This is what a nologin / no-shell account looks like. The server said: <raw output>".
  * In the first two cases, if a pm2 path was found, append " PM2 is installed at <path>, but this account may not run it."
* **inaccessible**: warning icon, "PM2 found but not accessible", "pm2 is installed at <path> but this user can't run it — it belongs to another account (often root) or lacks execute permission. Connect as that user, or install pm2 in this user's own environment." Has a [Retry] button.
* **error**: warning icon, "Could not detect PM2", the error message, and a [Retry] button.
* **missing**: the install wizard (3.3).

### 3.3 Install wizard (Node.js and PM2)

A stepper shows "Node.js → PM2" only when Node was seen missing and pm2 isn't present. The active step is 0 when Node is missing, otherwise 1.

**Step "node"** (Node missing). Title "Node.js is not installed on this server". Description: "PM2 runs on Node.js, and no node binary was found for <user>. Choose where to install it — you can change this later." If pm2 is already present: "PM2 is already installed on this server, but it cannot run without Node.js — and no node binary was found for <user>. …". CTA "Install Node.js", progress label "Installing Node.js (LTS)…" with "this usually takes under a minute". It's a radio choice of two options, each with a copyable preview command:

1. **"Just for this user"**. Tagged "Recommended" unless the user is root. **Disabled when root**, with the reason "You are connected as root, so this would install into /root — where no other account on the server could read it. Use the system-wide option below." Blurb: "Installs into <homeDir> with nvm. No admin password needed, and nothing else on the server changes." Preview: `curl -o- https://raw.githubusercontent.com/nvm-sh/nvm/HEAD/install.sh | bash && . "$HOME/.nvm/nvm.sh" && nvm install -b --lts && nvm alias default "lts/*"`
2. **"For everyone on this server"**. Tagged "Recommended" when root; shows an "Admin password" chip when not root. Blurb (root): "Installs as a system package, available to every user and system service on the server. You are already root, so nothing will ask for a password." Blurb (not root): "Installs as a system package, so other users and system services can use Node.js too." Preview (non-root): `sudo apt-get install -y nodejs && { command -v node >/dev/null || sudo apt-get install --reinstall -y nodejs; } && { command -v npm >/dev/null || sudo apt-get install -y npm; } && node -v && npm -v`. The root preview is the same without `sudo`.

The default mode is `system` if root, otherwise `user`. The hint under the CTA reads "Runs as <user> · no admin password", "Runs as root · no admin password", or "Runs with sudo · admin password may be required". Footnote: "After Node.js comes PM2, installed in the same place, and the PM2 daemon is started for you. Nothing already running on the server is touched." If pm2 is present: "PM2 is already on this server, so this is the only thing to install — once Node.js is in place your processes show up here. Nothing already running on the server is touched."

**Step "pm2"** (Node present, pm2 missing). Title "PM2 is not installed". Description: "Node.js is ready. One more step: install PM2 itself, so processes on this server can be started, restarted and watched from here. It goes wherever this account's npm already installs global packages — if npm cannot write there, you will be offered sudo." CTA "Install PM2", progress "Installing PM2…". The command preview is `npm install -g pm2`. A "Using sudo" chip appears in system mode, along with "This run will ask for an admin password if the server needs one." and an [Undo] link back to user mode. Footnote: "PM2 keeps your apps running and restarts them if they crash. Installing it does not start any app on its own."

If the previous error was a missing shared library, the system command preview becomes `sudo apt-get install -y <lib without .so suffix>`.

**Commands** (all via `ssh_execute_command` or `_with_stdin` on `auxSessionId`, `timeoutMs: 600000`; success means `__PM2_EXIT__0`):

Node, user mode (nvm), no sudo:
```bash
D='export NVM_DIR="$HOME/.nvm"; mkdir -p "$NVM_DIR"; if command -v curl >/dev/null 2>&1; then curl -o- https://raw.githubusercontent.com/nvm-sh/nvm/HEAD/install.sh | bash 2>&1; else wget -qO- https://raw.githubusercontent.com/nvm-sh/nvm/HEAD/install.sh | bash 2>&1; fi; [ -s "$NVM_DIR/nvm.sh" ] || { echo "ERROR: $NVM_DIR/nvm.sh not found after install."; exit 1; }; . "$NVM_DIR/nvm.sh"; command -v nvm >/dev/null 2>&1 || { echo "ERROR: nvm command unavailable after install."; exit 1; }; echo "NVM was installed successfully." && { find "${NVM_DIR:-$HOME/.nvm}/versions/node" -mindepth 1 -maxdepth 1 -type d 2>/dev/null | while read -r D; do [ -x "$D/bin/node" ] || rm -rf "$D"; done; true; } && nvm install -b --lts 2>&1 && nvm use --lts 2>&1 && nvm alias default "lts/*" 2>&1 && node -v 2>&1 && npm -v 2>&1'; LS="$(getent passwd "$(id -un)" 2>/dev/null | cut -d: -f7)"; [ -n "$LS" ] || LS="$SHELL"; case "$LS" in */zsh|*/bash) ;; *) LS=bash;; esac; "$LS" -ilc "$D"; echo "__PM2_EXIT__$?"
```

Node, system mode. `<SUDO>` is `sudo -n ` for the first attempt, `sudo -S -p "" ` when a password is piped on stdin, or empty for root:
```bash
D='if command -v apt-get >/dev/null 2>&1; then <SUDO>env DEBIAN_FRONTEND=noninteractive NEEDRESTART_MODE=a NEEDRESTART_SUSPEND=1 sh -c "apt-get install -y nodejs 2>&1 && { command -v node >/dev/null 2>&1 || apt-get install --reinstall -y nodejs 2>&1; } && { command -v npm >/dev/null 2>&1 || apt-get install -y npm 2>&1; }"; elif command -v dnf >/dev/null 2>&1; then <SUDO>dnf install -y nodejs 2>&1; elif command -v yum >/dev/null 2>&1; then <SUDO>yum install -y nodejs 2>&1; else echo "No supported package manager found (apt-get, dnf or yum)."; exit 1; fi && { export NVM_DIR="${NVM_DIR:-$HOME/.nvm}"; [ -s "$NVM_DIR/nvm.sh" ] && . "$NVM_DIR/nvm.sh" >/dev/null 2>&1; command -v fnm >/dev/null 2>&1 && eval "$(fnm env 2>/dev/null)"; export PATH="$HOME/.volta/bin:$HOME/.local/bin:/usr/local/bin:/usr/bin:/usr/local/sbin:$PATH"; node -v 2>&1 && npm -v 2>&1; }'; LS="$(getent passwd "$(id -un)" 2>/dev/null | cut -d: -f7)"; [ -n "$LS" ] || LS="$SHELL"; case "$LS" in */zsh|*/bash) ;; *) LS=bash;; esac; "$LS" -ilc "$D"; echo "__PM2_EXIT__$?"
```

Missing shared library: this happens when the last error matched `/error while loading shared libraries:\s*([^\s:]+)/`. Library-to-package map: `libatomic.so.1` → deb `libatomic1` / rpm `libatomic`; `libstdc++.so.6` → `libstdc++6` / `libstdc++`; `libgcc_s.so.1` → `libgcc-s1` / `libgcc`. Anything else uses the name with `.so*` stripped for both.
```bash
D='if command -v apt-get >/dev/null 2>&1; then <SUDO>env DEBIAN_FRONTEND=noninteractive NEEDRESTART_MODE=a NEEDRESTART_SUSPEND=1 apt-get install -y <deb> 2>&1; elif command -v dnf >/dev/null 2>&1; then <SUDO>dnf install -y <rpm> 2>&1; elif command -v yum >/dev/null 2>&1; then <SUDO>yum install -y <rpm> 2>&1; else echo "No supported package manager found (apt-get, dnf or yum)."; exit 1; fi; export NVM_DIR="${NVM_DIR:-$HOME/.nvm}"; [ -s "$NVM_DIR/nvm.sh" ] && . "$NVM_DIR/nvm.sh" >/dev/null 2>&1; command -v fnm >/dev/null 2>&1 && eval "$(fnm env 2>/dev/null)"; export PATH="$HOME/.volta/bin:$HOME/.local/bin:/usr/local/bin:/usr/bin:/usr/local/sbin:$PATH"; node -v 2>&1 && npm -v 2>&1'; LS="$(getent passwd "$(id -un)" 2>/dev/null | cut -d: -f7)"; [ -n "$LS" ] || LS="$SHELL"; case "$LS" in */zsh|*/bash) ;; *) LS=bash;; esac; "$LS" -ilc "$D"; echo "__PM2_EXIT__$?"
```

PM2, user mode:
```bash
D='export NVM_DIR="${NVM_DIR:-$HOME/.nvm}"; [ -s "$NVM_DIR/nvm.sh" ] && . "$NVM_DIR/nvm.sh" >/dev/null 2>&1; command -v fnm >/dev/null 2>&1 && eval "$(fnm env 2>/dev/null)"; export PATH="$HOME/.volta/bin:$HOME/.local/bin:/usr/local/bin:/usr/bin:/usr/local/sbin:$PATH"; npm install -g pm2'; LS="$(getent passwd "$(id -un)" 2>/dev/null | cut -d: -f7)"; [ -n "$LS" ] || LS="$SHELL"; case "$LS" in */zsh|*/bash) ;; *) LS=bash;; esac; "$LS" -ilc "$D"; echo "__PM2_EXIT__$?"
```

PM2, system mode (`<SUDO>` as above):
```bash
D='export NVM_DIR="${NVM_DIR:-$HOME/.nvm}"; [ -s "$NVM_DIR/nvm.sh" ] && . "$NVM_DIR/nvm.sh" >/dev/null 2>&1; command -v fnm >/dev/null 2>&1 && eval "$(fnm env 2>/dev/null)"; export PATH="$HOME/.volta/bin:$HOME/.local/bin:/usr/local/bin:/usr/bin:/usr/local/sbin:$PATH"; <SUDO>env PATH="$PATH" npm install -g pm2 2>&1'; LS="$(getent passwd "$(id -un)" 2>/dev/null | cut -d: -f7)"; [ -n "$LS" ] || LS="$SHELL"; case "$LS" in */zsh|*/bash) ;; *) LS=bash;; esac; "$LS" -ilc "$D"; echo "__PM2_EXIT__$?"
```

**Which command runs.** The user picks a mode.
* User mode: node missing → Node user install; otherwise → PM2 user install.
* System mode: kind = `library` if the last error names a missing shared library, else `node` if node is missing, else `pm2`. `pm2` → PM2 system install. `node` or `library` → the Node system install or the library install, whichever applies.

**Sudo ladder for system mode.** As root, run once with no sudo prefix. Otherwise:
1. Run with `sudo -n` (no stdin).
2. If that fails, fetch `get_session_sudo_password` (aux session first, then main). If one exists, run with `sudo -S -p ""` and stdin `pw\n`.
3. If the failure is "hopeless" (see 0.4), stop.
4. Otherwise, up to **3 times**, open the inline password prompt. Each time, run with the typed password and stop on success or on any error that isn't wrong-password or needs-password. Cancelling stops the loop.

The password prompt is inline in the wizard. Title "Admin password for <user>". Body: "<needs> on this server, and <user> has no passwordless sudo. It is used for this one command and never saved. If you do not have it, press Cancel and choose “Just for this user” instead — that route needs no password at all." The `<needs>` text by kind:
* library: "Installing the system library Node.js needs requires root on this server"
* node: "Installing Node.js from the system package manager needs root on this server"
* pm2: "Installing pm2 globally needs root on this server"

It has a password input (placeholder "Sudo password") and buttons [Continue] (disabled when empty) and [Cancel].

**Failure handling.** If the exit code isn't 0, the error text is the stdout+stderr after the noise filter in 0.4. With no exit marker it's "Install failed: no exit status"; otherwise "Install failed: exit code N". The text is classified by the first matching rule:

| match | message | sudo retry offered |
|---|---|---|
| `/error while loading shared libraries/i` | "Node.js was installed correctly but cannot start, because this server is missing a system library it needs (<lib>). It has to be installed once with admin rights — everything else is already in place, so nothing needs downloading again." | yes |
| not-a-sudoer regex | "You do not have permission to install software on this server. This user is not allowed to use sudo, so there is nothing more the app can try — ask your server administrator to grant sudo access, or connect as a user that already has it." | no |
| wrong-password regex | "That sudo password was not correct. Try again." | yes |
| needs-password regex | "This server needs a sudo password for this user, and the app does not have one yet. Click the sudo install button again and enter the password when prompted." | yes |
| package-conflict regex | "The server's package manager could not install Node.js, because two of its packages contradict each other — usually a NodeSource repository whose nodejs already contains npm, alongside the distribution's separate npm package, when only one of the two can be installed. Nothing was changed on the server. This has to be untangled on the server itself; the package manager's own report is below." | no |
| command-missing regex | the command name comes from `/Command ['"]?([\w.+-]+)['"]? not found/i` or `/(?:^\|[\s:])([\w.+-]+): command not found/i`. If it's npm: "npm is not installed on this server, and pm2 is an npm package — so there is nothing to install it with. Node.js itself was found; Debian and Ubuntu can install the nodejs package without npm, which is how a server ends up in this state. Install npm on the server — its own suggestion is shown below — then try again." If it's node or nodejs: "Node.js is not installed for this user, and pm2 needs it to run. Install Node.js first — it goes into this user's home folder and does not need admin rights." Anything else: "<cmd> is not installed on this server, and the install needs it. Install it on the server — the output below is the server's own report — then try again." With no name found: "A command the install needs is not installed on this server. The server's own output below names it — install it on the server, then try again." | yes |
| `/EACCES\|permission denied\|cannot create directory\|Read-only file system\|Operation not permitted/i` | "You do not have permission to write to that folder, so the install could not be saved." | yes |
| network regex | "The server could not reach the internet to download the files. This is a network problem, not a permission one — check the server's internet access, proxy or firewall, then try again." | no |
| disk-full regex | "The server has run out of disk space, so the download could not be saved. Free up space and try again." | no |
| `/restricted:\|\brbash\b/i` | "This account is restricted and cannot run commands freely, so the install was blocked." | yes |

When the rule allows a sudo retry (for the shared-library, wrong-password, needs-password and command-missing rules this is suppressed via `advice:false`), the message gets a suffix. If sudo was already tried: " Sudo has already been tried on this failure — try again if you have a different password to enter, otherwise your server administrator will need to grant access." Otherwise: " Retrying with sudo may work; otherwise ask your server administrator for access."

The error card's title, chosen in this order: wrong password → "That admin password was not accepted"; not a sudoer → "This account is not allowed to use sudo"; `/EACCES|EPERM|permission denied|Permission denied/` → "The install could not write to that folder"; otherwise "The install did not finish". The body is the message above, or "The server's own output is below." A "What to do" fix line and fix button depend on step and mode:
* node / user: "Installing for everyone on this server takes Node.js from the system package manager with sudo, which can write where this account could not." Button [Try for everyone on this server].
* node / system: "Install just for this user instead. It goes into the home directory, works exactly the same from here, and needs no admin password." Button [Install just for this user].
* pm2 / user: "Running the same install with sudo lets npm write to that folder. Nothing else about the install changes — pm2 still lands in the same place." Button [Use sudo].

There's also a [Show raw output] / [Hide raw output] toggle that shows a `<pre>`. On success, show the toast "Node.js installed", "Missing library installed — Node.js can start now", or "PM2 installed", then force a re-probe.

### 3.4 Process list

All PM2 commands go through this runner (`Mte`), where `NODE_OPTIONS` comes from the probe (often empty):

```bash
PATH='<nodeDir>':"$PATH" NODE_OPTIONS='<nodeOptions>' '<pm2Path>' <args> </dev/null; echo "__PM2_EXIT__$?"
```

The `PATH=` part is left out when nodeDir is unknown.

**List**: args `jlist`, sent with `ssh_execute_command { sessionId: auxSessionId, command, idleGraceMs: 750 }`. A watchdog rejects after **35 s** with "WATCHDOG: jlist never settled".

**Parse** the jlist output (after stripping the exit marker):
1. Find the first `[` followed, after optional whitespace, by `{` or `]`. Then find the last `]`. JSON.parse the slice between them. pm2 can print warnings before the JSON, which is why this search is needed.
2. If nothing parses, the error is "PM2 returned no process list: <first 160 chars>", or "PM2 returned no process list." when the output is empty. With a nonzero exit: `pm2 jlist failed (exit N): <stderr or parse error>`.
3. Binary-missing check: exit 127, or output matching `/command not found|No such file or directory|env: ['"]?node['"]?: No such file/i`. If it matches, invalidate the probe cache and re-probe.

Each process maps like this, where `env = p.pm2_env`:
```
id: p.pm_id, name: p.name || "—", script: basename(env.pm_exec_path),
status: env.status || "unknown"  (online|stopped|errored|launching|stopping|...),
mode: (env.exec_mode||"").replace("_mode","") || "fork",   // fork|cluster
cpu: p.monit.cpu, memory: p.monit.memory (bytes), restarts: env.restart_time,
pid: p.pid, uptime: status==="online" && env.pm_uptime ? fmt(now - env.pm_uptime) : "—"   // "Xd Yh" | "Xh Ym" | "Xm"
nodeEnv: env.NODE_ENV || "—", nodeVersion: env.node_version without leading "v",
maxMemoryRestart: env.max_memory_restart -> bytes label, watch: !!env.watch, autorestart: env.autorestart,
axmMonitor: env.axm_monitor || {}, axmOptions, versioning,
cpuLabel: `${cpu}%`, memLabel: bytes<=0 "0 B" | <1MiB "N KB" | "N MB" (toFixed(0))
instances: count of procs with the same name
```

**Grouping**. Processes are grouped by `name`, keeping the order each name first appears.
* A single process becomes one row: `{...p, isApp:true, appName:name, instances:1, running: status==="online"}`.
* Several processes with the same name become a **group row**: `{isGroup:true, isApp:true, appName, name, script, mode, instances:n, status: worst status of the workers (errored > stopped > unknown > online), running: any worker online, cpu: sum, memory: sum, restarts: sum, nodeVersion only if all workers share it, children: workers}`. The group row expands to show its workers.

**Totals strip**: Online (green dot, count where status is online), Errored (red), Stopped (gray), Total CPU (`sum.toFixed(1)%`), Total Mem (sum of bytes, formatted).

**Polling**. Polling runs while the tab is active, the session tab is active, the connection is connected, and pm2Path is known. The first fetch is immediate, then each fetch is scheduled with `setTimeout` after the previous one finishes. The delay depends on consecutive failures: 0 failures → **5 s**, otherwise `min(5000 * 2^min(n,3), 40000)`, i.e. 10 s, 20 s, 40 s. Polling stops while `document.hidden` and resumes when the page becomes visible. A manual refresh cancels the pending timer, waits for any in-flight call, fetches, and re-arms the timer.

Loading: the table shows its loading state until the first fetch settles. Errors show as red mono text above the table, and the stale rows stay on screen.

**Empty state** (first fetch done, no error, zero processes): Activity icon, title "No PM2 processes yet", text "Start an app in the Terminal with `pm2 start app.js` and it shows up here by itself. This list shows only the processes of <user>." Button [Open Terminal], which switches to the terminal tab.

### 3.5 Page header and table

Header: Activity icon, title "PM2 Process Manager", a status chip "PM2 · running" (only when there are processes), and the info popover. Buttons: **[Save list]**, which runs `pm2 save` (toast "Process list saved" / "Save failed: …"), and **[Restart all]**, primary, with a popconfirm titled "Restart all processes?" and body "This restarts all N processes on this server. Traffic drops briefly." (or "This restarts every process PM2 manages on this server.") and a danger "Restart all" button. It runs `pm2 restart all` (toast "Restarted all processes").

Table columns: `id` (72, centered, empty for groups) | `actions` (132) | `name` (name plus a sub-line with the script, or "N instances · <script>" for groups) | `status` (130, colored pill; online green `#35b729`, errored red `#ef4444` with a soft pulse, stopped and others gray) | `↺` restarts (52; red if >5, amber if >0, otherwise muted) | `mode` (120, "fork ×1" / "cluster ×N") | `cpu` (80, amber if >50) | `memory` (90). Horizontal scroll at 1000 px. Clicking a non-group row opens the drawer on the Logs tab.

Per-row action cell:
* **Restart/Start**. Online → a Restart icon with a popconfirm. Not online → a Start icon that runs right away with no confirm.
* **Logs** icon (not shown on group rows). Opens the drawer on the Logs tab.
* **Scale** (cluster apps only, gear icon). A popover titled "Cluster instances" with "Load-balanced across CPU cores · <cores> available" and a − / N / + stepper. "+" runs `scale <app> N+1`. "−" runs `scale <app> N-1`; when N is 1, "−" first needs a popconfirm: "Scale <app> to 0?" / "This deletes every worker and removes the app from PM2. It cannot be restarted from this tab." / [Scale to 0] (danger). Toast "Scaled <app> to N".
* **More (⋮)** opens a context menu titled with the row name. Items:
  * "Restart" for app/group rows that are not online but are running (that is, a partially running group)
  * "Stop" if online
  * "Reload" or "Reload (zero-downtime)" for cluster app/group rows, disabled when not running
  * "View details" for anything except groups, which opens the drawer on the Overview tab
  * a separator, then "Delete" (danger) for app/group rows

  Every menu item opens a centered confirm dialog that uses the copy below.

Confirmation copy. `N` is the instance count; when N > 1 the plural description is used.

| action | title | description (single / multi) | ok | danger |
|---|---|---|---|---|
| restart app | `Restart <name>?` | "The process will restart. Traffic drops briefly." / "All N instances will restart. Traffic drops briefly." | Restart | no |
| reload app | `Reload <name>?` | "A fork process restarts on reload — traffic drops briefly." / "All N instances reload one at a time — no downtime." | Reload | no |
| stop app | `Stop <name>?` | "The process stops serving traffic until started again." / "All N instances stop serving traffic until started again." | Stop | yes |
| delete app | `Delete <name>?` | "This removes the process from PM2." / "This removes all N instances from PM2." | Delete | yes |
| restart worker | `Restart worker <id>?` | "<name> — this worker restarts. Traffic drops briefly." | Restart | no |
| reload worker | `Reload worker <id>?` | cluster: "<name> — this worker reloads without dropping its connections." / fork: "<name> — a fork process restarts on reload, so traffic drops briefly." | Reload | no |
| stop worker | `Stop worker <id>?` | "<name> — this worker stops until started again." | Stop | yes |
| delete worker | `Delete worker <id>?` | "This removes the process from PM2." | Delete | yes |

The action target is `appName` for app and group rows, so actions apply to every instance; for worker rows it's `pm_id`. Commands, all through the runner on the **main `sessionId`**, with the target shell-quoted: `restart '<t>'`, `reload '<t>'`, `stop '<t>'`, `start '<t>'`, `delete '<t>'`, `scale '<app>' <n>`, `restart all`, `save`, `save --force` (silent), `resurrect` (silent, `idleGraceMs:750`).
* Success (exit 0): toast "Restarted <name>", "Reloaded <name>", "Stopped <name>", "Started <name>", or "Deleted <name>", then refresh the list.
* Failure: toast "<Verb> failed: <stderr|stdout|exit code N>". A missing exit marker shows "no exit status". A binary-missing error triggers a re-probe.
* While an action runs, its button shows a spinner. Busy keys look like `restart:<t>`.

### 3.6 Start-on-boot (below the table)

A card with a bell icon, "Start on boot", an info popover, and a switch. The subtext is "Enabled — a systemd boot script will resurrect the saved process list after any reboot." or "Disabled — processes will NOT come back automatically if the server restarts."

**Read state**. This runs immediately and then every **30 s** while the tab is active and status is `ready`, on the main `sessionId`:
```bash
command -v systemctl >/dev/null 2>&1 && { systemctl is-enabled 'pm2-<user>' 2>/dev/null; echo "PM2_STRAY=$(systemctl is-enabled pm2-undefined 2>/dev/null)"; echo "PM2_SYSTEMD_OK"; }; true
```
Parse: if `/^\s*(enabled-runtime|enabled|disabled|masked|not-found)\s*$/m` matches, the state is enabled for `enabled` or `enabled-runtime` and disabled for anything else. If it doesn't match but `PM2_SYSTEMD_OK` is present, the state is disabled. Otherwise it's null (no systemd), and the switch keeps its last value. A stray unit exists when `^PM2_STRAY=(\S+)` is present and not `not-found`; it's named `pm2-undefined.service`.

The "How this is detected" popover text:
* "PM2 has no command that reports boot startup, so the init system is asked directly:" `systemctl is-enabled pm2-<user>`
* "enabled / enabled-runtime → shown as Enabled."
* "disabled, masked or not-found → shown as Disabled. (not-found is normal: pm2 unstartup deletes the unit file.)"
* "No systemd on this host → the state cannot be read at all, so the switch keeps its last known value instead of claiming Disabled."
* "The switch itself runs pm2 startup / pm2 unstartup — retried through sudo -n when pm2 only prints its hint — then re-reads the command above to confirm what actually happened."

**Set state** (`startup` to enable, `unstartup` to disable), main `sessionId`, `idleGraceMs: 750`:
1. First try without sudo:
   `PATH='<nodeDir>':"$PATH" NODE_OPTIONS='<opts>' '<pm2>' startup -u '<user>' --hp '<home>' </dev/null; echo "__PM2_EXIT__$?"`
2. If stderr says permission (generic classifier, or `/sudo:.*(you must have a tty|askpass|no tty)/i`), or the output has pm2's hint line `/^\s*(sudo\s+env\s+PATH=.*)$/m`, escalate:
   * If a hint exists and passes validation, run the hint. Validation: it matches `/^sudo\s+env\s+PATH=\S+\s+\S+\s+(un)?startup\b/` and contains none of `/[;|&`><\n\r]|\$\(/`. Rewrite `^sudo ` to `sudo -n ` and append ` </dev/null; echo "__PM2_EXIT__$?"`. Example: `sudo -n env PATH=$PATH:/usr/bin /usr/lib/node_modules/pm2/bin/pm2 startup systemd -u deploy --hp /home/deploy </dev/null; echo "__PM2_EXIT__$?"`
   * Otherwise run the runner with sudo: `sudo -n env PATH='<nodeDir>':"$PATH" NODE_OPTIONS='<opts>' '<pm2>' startup -u '<user>' --hp '<home>' </dev/null; echo "__PM2_EXIT__$?"`
3. Classify stderr+stdout:
   * not-a-sudoer regex → "Your server login isn't allowed to use admin (sudo) rights, so PM2's start-on-boot setting could not be changed."
   * needs-password regex → "Changing start-on-boot needs an admin (sudo) password, and this connection has no way to enter one."
   * `/init system not found|unknown init system|(could not|unable to) detect.*init system/i` → "PM2 couldn't find a supported startup system (such as systemd) on this server, so it can't be set to start on boot."
   * `/command not found|env: ['"]?node['"]?: No such file/i` → "PM2 could not be found on this server, so its start-on-boot setting could not be changed."
4. If it's still a permission error, or a hint is still printed: toast error "Needs passwordless sudo to change boot startup. Run manually: <hint>", or the classified message. CtrlOps doesn't prompt for a password here; Rigs could add the stdin sudo path.
5. Re-read the state. If it equals the requested value: toast "Boot startup enabled" or "Boot startup disabled". If a stray unit exists, add " A leftover pm2-undefined.service exists; remove it with: sudo rm /etc/systemd/system/pm2-undefined.service". If it doesn't match: "Startup change did not take effect — the server still reports boot startup enabled/disabled." If it can't be read but exit is 0 (or stderr says the unit was not loaded or not found), assume success.

**Disable confirmation**. Enabling runs right away; disabling opens a dialog:
* Title "Disable start on boot?", body "This runs pm2 unstartup, which performs three steps on the server:" followed by
  * `systemctl stop pm2-<user>`
  * `systemctl disable pm2-<user>`
  * `rm /etc/systemd/system/pm2-<user>.service`
* Warning: "Stopping that unit triggers its ExecStop (pm2 kill) — that shuts down the PM2 daemon and every process it is currently managing on this server. They will not come back on their own."
* A switch "Bring processes back afterwards", **on by default**. When on: "Runs pm2 save before, then pm2 resurrect after — the processes above keep running; only the boot startup is removed." When off: "The PM2 daemon and every process it manages will stay down until you start them again."
* Button [Disable anyway]. The dialog can't be dismissed by clicking the backdrop; Esc closes it.

On confirm, with the switch on:
1. Run `save --force`. If that fails, toast warning "Could not save the current process list: <detail> — restoring from the last saved list instead."
2. Run `unstartup`.
3. If the resulting state is false, run `resurrect`. Toast "Processes restored", or the error "Boot startup was disabled, but the processes could not be restored: <detail>. Run manually: pm2 resurrect".
4. Refresh the list.

### 3.7 Process drawer

Clicking a row, or using Logs or "View details", opens a right-side drawer (width 88%) for one process id. Header: name, status pill, then `id <id> · pid <pid|—> · <mode> ×<instances> · up <uptime>`.

Action bar:
* [Restart]: popconfirm "Restart worker <id>?", disabled unless online.
* [Reload]: popconfirm "Reload worker …", disabled unless online.
* [Stop]: with popconfirm, shown when online. When not online the same slot is [Start], with no confirm.
* Delete icon: popconfirm, hidden for cluster workers.

Metric chips:
* Online: CPU (green), Mem (blue), ↺ restarts (red if >5).
* Otherwise: Status (red if errored), ↺.

Two tabs, **Logs** (default) and **Overview**.

**Overview** tab:
* Six tiles: CPU, Memory, Event loop lag (from the axm_monitor entry whose type contains `libuv/latency/p50`), Heap usage (type `v8/heap/usage`), Restarts, Uptime. The sparklines are **static decorative arrays**, not real history; Rigs can drop them.
* "Node.js runtime · v<version>": known axm metrics, matched by lower-cased key or `type`:
  * Active handles (`internal/libuv/handles`)
  * Active requests (`internal/libuv/requests`)
  * Heap size (`internal/v8/heap/total`)
  * Heap usage (`internal/v8/heap/usage`)
  * Used heap size (`internal/v8/heap/used`)
  * Event loop latency (`internal/libuv/latency/p50`)
  * Event loop latency p95 (`internal/libuv/latency/p95`)

  Values are shown as `value + " " + unit`.
* When no metrics are found, show "No runtime metrics for this process" with the explanation: "Heap, event-loop latency and handle counts come from the @pm2/io agent, which PM2 can only inject when it launches your Node script itself. Nothing is broken on the server."
  * "Metrics appear when": `pm2 start app.js --name api`, `pm2 start app.js -i max`, `pm2 start ecosystem.config.js`, plus "Fork and cluster both work, as long as the script is the .js/.mjs entry point and the process is online."
  * "They will not appear when":
    * `pm2 start npm -- start`: "PM2 instruments npm or sh, not your app running as its child."
    * `pm2 start app.py --interpreter python3`: "Non-Node interpreters and compiled binaries cannot be instrumented."
    * `pm2 start app.js --no-pmx`: "The agent was switched off — the same as pmx: false in an ecosystem file."
    * Footer: "Also when the process is stopped or errored, or just started — the first sample lands on the next refresh."
  * "CPU, memory, uptime and restarts above come from the PM2 daemon itself, so those stay accurate either way."
* "Custom metrics": any remaining axm_monitor entries, as a label/value grid.
* "Auto-restart rules":
  * Max memory restart (value or "not set")
  * Watch & reload (on/off)
  * Autorestart (off only if `autorestart === false`)
  * Last exit code: "1" if errored, otherwise "0". This is a heuristic.

**Logs** tab. This is the shared log viewer from section 2, in PM2 mode:
* **Live follow** opens a PTY stream (protocol 0.3) on shellKey `instance-<tabId>::pm2`: `'<pm2Path>' logs <id> --raw --lines <N>`. N is the selected line count (100/200/500/1000/5000, default 200, shared setting). It starts automatically when the drawer opens and the connection is up, and restarts when the line count changes or on Reload. If the live-connection cap is hit, it doesn't start; the footer shows "Live updates are off: 6 live connections are open." with a [Follow] button. Footer while following: "streaming — following new output". Otherwise "Not following" with [Follow].
* **Since filter** options: all, 10m, 1h, 6h, 24h, 7d. It's applied **client-side** by line timestamp for PM2 sources.
* **Download** runs a one-shot non-streaming read through the shared download pipeline (section 2): `'<pm2Path>' logs <id> --raw --nostream --lines <lineCap or 20000>`. The file is named after the process (fallback "pm2").
* Empty state: "No output yet." / "This process has no lines yet. New lines show here." Disconnected panel: "Disconnected" / "The server connection dropped. Reconnect to continue."
* Clear empties the buffer; Reload re-opens the stream and toasts "reloaded" when the first read finishes. Level filters, search, wrap, timestamps (off by default here), pause, select and copy all behave as in section 2.

## 4. Docker

Source: `index-D5lRfoIn.js` (most Docker code), plus the shared script runner / job framework in `index-CdPzdaog.js` and the shared host-metrics helpers and job follower in `useBackupTracking-Cid1uwNq.js`. The Docker tab is a top-level instance tab: key `docker`, route `/instance/:id/docker`, plan gate `docker.access`, marked Beta.

Conventions in this section:
- Shell text is shown exactly as sent. JS escapes are already resolved (`\\n` in JS shows as `\n`, `\${` shows as `${`).
- `ce(x)` / `Vs(x)` / `Ac(x)` are the same single-quote escaper: `'` + x with every `'` replaced by `'\''` + `'`. Below it appears as `<q:...>`.
- `PATHFIX` = `export PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/sbin:/usr/bin:/bin:$PATH"`. Most scripts start with it.

---

### 4.1 Transport: how every Docker command is run

**Dedicated SSH session.** Docker uses its own session id, `instance-<tabId>_docker` (or `main-connection_docker` for the main window). Sibling ids are `_sftp`, `_aux`, `_backup` and `_updates`. All Docker scripts go over this session id.

**Script runner `ct(...)`** (named `Go` in `index-CdPzdaog.js`). Every non-streaming Docker script goes through this one function:

```
invoke("ssh_execute_private_command_with_stdin", {
  sessionId, command, stdin, timeoutMs, outputFilter?   // outputFilter only if given
})
→ { output|stdout, stderr, exitCode, timing?{redialMs, execMs, queueMs, lockWaitMs, probeMs, resolveMs, pty} }
```

The script body never appears on the command line. The command is a small launcher that copies stdin into a temp file and runs it. There are three access modes:

```
plain:          sh -c '<L> sh "$t"; r=$?; rm -f "$t"; exit $r'
sudoNoPassword: sh -c '<L> sudo -n sh "$t"; ...'
sudoPassword:   sh -c 'IFS= read -r p; <L> printf '\''%s\n'\'' "$p" | sudo -k -S -p '\'''\'' sh "$t"; ...'
```

where `<L>` is:

```
t=$(mktemp 2>/dev/null) || exit 125; trap 'rm -f "$t"' EXIT; trap 'exit 129' HUP; trap 'exit 130' INT; trap 'exit 143' TERM; head -c <BYTES> > "$t"; [stamp]
```

- `<BYTES>` is the UTF-8 byte length of the script body. The body is `exec </dev/null\n` + script, and a trailing newline is added if missing.
- If `stamp:true`, `<L>` also contains this, so the client can measure launch latency:
  ```
  m=$(date +%s%N 2>/dev/null); case "$m" in *N*|"") m=$(date +%s)000;; *) m=${m%??????};; esac; printf "@t launch %s\n" "$m";
  ```
- **stdin** is the script body. In `sudoPassword` mode stdin is `password + "\n" + body`.
- **Secrets mode** (used by create/registry flows). The base64 secret blocks, each ending in a `.` line, are sent first. The launcher reads them into `$sec`, and the script reads `S1..Sn` with:
  ```
  S1=; while IFS= read -r l && [ "$l" != . ]; do S1="$S1$l"; done; l=
  ```
  For sudoPassword it first validates with `printf '%s\n' "$p" | sudo -k -S -p '' -v || exit`.
- Exit 125 means the launcher could not create its temp file. The UI reports this as `launch_failed`.

**Sudo failure classification.** This runs only when mode ≠ plain and exitCode ≠ 0, and it tests stderr (or stdout if stderr is empty):
- `notSudoer`: `/is not in the sudoers file|not allowed to execute|may not run sudo|afraid I can'?t do that|is not allowed to run sudo/i`
- `rejected`: `/incorrect password attempt|incorrect authentication attempt|Sorry, try again|Authentication failed/i`
- `needsPassword`: `/a password is required|interactive authentication is required|authentication is required|no tty present and no askpass|a terminal is required/i`

Any sudoFailure sends the UI back to the access gate (4.2).

**Common error-kind classifier `$t(text, exitCode, step)`**. It returns, in priority order:
1. `permission_denied` if the text matches `/permission denied while trying to connect|got permission denied|docker\.sock: connect: permission denied/i`.
2. A step-specific pattern:
   - pull: `credential_helper`, `registry_tls` (x509…), `rate_limited` (toomanyrequests), `disk_full`, `platform_mismatch`, `image_not_found`, `registry_auth`, `network`
   - image-remove: `image_has_children` (`dependent child images`), `image_in_use`, `not_found`
   - volume-remove: `volume_in_use`, `not_found`
   - network-remove: `network_in_use` (`active endpoints|is in use`), `system_network` (`pre-defined network|cannot be removed`), `not_found`
   - pause: `pause_unsupported` (`freez|cgroup`)
   - rename: `name_conflict`
   - process: `process_gone`
   - compose: `config`, `external_missing`, `env_required`, `missing_file`, `build`, `yaml`
3. A generic pattern:
   - `daemon_down` (`cannot connect to the docker daemon|is the docker daemon running|error during connect`)
   - `not_found` (`no such container|no such object`)
   - `port_in_use`
   - `log_driver_unreadable`
   - `paused`
   - `not_running`
   - `conflict`
   - `timeout` (`timed out|context deadline exceeded`)
4. A fallback by exit code: 126/127 on exec → `no_shell`, 124 → `timeout`, 125 with empty text → `launch_failed`, anything else → `other`.

**"Already in that state" counts as success** for container actions:
- start: `/already started|is already running/i`
- resume: `/is not paused/i`
- stop: `/is not running|is already stopped/i`
- remove: `/no such container/i`
- pause: `/is already paused/i`
- kill: `/is not running/i`

**Failure details panel.** Every failure keeps an error record: step, access, kind, exitCode, ms, message, outputTail. The UI shows it in an expandable "Show details" box. The box has these rows:
- Server
- Access (one of `Your login user`, `root user`, `Your login user (docker group)`, `sudo, no password`, `sudo, with password`)
- Step
- Took
- Exit code
- Error

It also has raw sections ("Command sent to the server", "Output from the server · exit N", "Error output (stderr)"), each with a copy button. The command is truncated to 20000 chars, stdout to 20000 and stderr to 4000.

**Background job framework.** Used for install, compose install, log limits, long container actions, image pull, prune, volume sizes and stack deploys. It lives in `index-CdPzdaog.js` (`cQ`/`K6`/`uQ`). Long work runs detached on the server so it survives SSH drops, and the client follows a log file.

Job paths depend on the access mode:
- **sudo/root:** `ROOT=/var/lib/ctrlops`, `JOBS=/var/lib/ctrlops/jobs`, `LOCKS=/run/ctrlops/locks`. Jobs also run under `systemd-run --scope` when available (`scope:true`).
- **plain:** `ROOT="$HOME"/'.cache/ctrlops'`, `JOBS="$HOME"/'.cache/ctrlops/jobs'`, `LOCKS="$HOME"/'.cache/ctrlops/locks'`.

**Launch script.** `<BODY>` is the job body, `<KIND>` the job kind (regex `^[a-z][a-zA-Z0-9-]{0,31}$`) and `<LOCK>` the lock name (default `install`). The body must not contain the line `CTRLOPS_JOB_BODY_END`. Optional extra locks are taken the same way with `take_lock_at` / `live_holder`.

```
set -u
umask 022
ROOT=/var/lib/ctrlops                      # or "$HOME"/'.cache/ctrlops' (+ a HOME check line)
JOBS=<jobs path>
LOCKS=<locks path>
LOCK="$LOCKS/<LOCK>"
KIND='<KIND>'
job_alive() {
  if [ -d /proc/self ]; then
    [ -d /proc/1 ] || { echo unknown; return; }
    [ -d "/proc/$2" ] || { echo no; return; }
    if [ -r "/proc/$2/cmdline" ] && ! tr '\000' ' ' < "/proc/$2/cmdline" | grep -qF "$1/run.sh"; then echo no; return; fi
    echo yes
  elif ps -p "$2" >/dev/null 2>&1; then echo yes
  else echo no
  fi
}
user=${SUDO_USER:-$(id -un)}
case "$user" in ''|*[[:cntrl:]]*) echo "JOB=error reason=user"; exit 0 ;; esac
group=$(id -gn "$user" 2>/dev/null) || group=
mkdir -p "$JOBS" "$LOCKS" || { echo "JOB=error reason=mkdir"; exit 0; }
chmod 0711 "$ROOT" "$JOBS" 2>/dev/null        # home variant: chmod 0700 "$ROOT" "$JOBS" "$LOCKS"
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

cat > "$J/job.sh" <<'CTRLOPS_JOB_BODY_END'
<BODY>
CTRLOPS_JOB_BODY_END
cat > "$J/run.sh" <<'CTRLOPS_JOB_BODY_END'
J=$1; LOCK=$2; ID=$3
trap 'stopped=1' TERM INT HUP
sh "$J/job.sh" "$J" >> "$J/job.log" 2>&1 < /dev/null
rc=$?
printf 'DONE=%s\n' "$rc" > "$J/done.tmp" && mv -f "$J/done.tmp" "$J/done"
grep -qx "jobId=$ID" "$LOCK" 2>/dev/null && rm -f "$LOCK"
[ -f "$J/locks" ] && while IFS= read -r L; do grep -qx "jobId=$ID" "$L" 2>/dev/null && rm -f "$L"; done < "$J/locks"
exit 0
CTRLOPS_JOB_BODY_END
: > "$J/job.log"
read=sudo
if [ "$user" = "$(id -un)" ]; then
  read=plain
elif [ -n "$group" ] && [ "$group" = "$user" ] && chgrp "$group" "$J" "$J/job.log" 2>/dev/null; then
  chmod 0750 "$J"; chmod 0640 "$J/job.log"; read=plain
elif command -v setfacl >/dev/null 2>&1 && setfacl -m "u:$user:rx" -m "d:u:$user:r" "$J" 2>/dev/null && setfacl -m "u:$user:r" "$J/job.log" 2>/dev/null; then
  read=plain
fi
SCOPE=
if [ -d /run/systemd/system ] && command -v systemd-run >/dev/null 2>&1 && systemd-run --scope --quiet --collect true >/dev/null 2>&1; then SCOPE="systemd-run --scope --quiet --collect --unit=ctrlops-job-$id"; fi
if command -v setsid >/dev/null 2>&1; then
  $SCOPE setsid sh "$J/run.sh" "$J" "$LOCK" "$id" < /dev/null > /dev/null 2>&1 &
else
  nohup sh "$J/run.sh" "$J" "$LOCK" "$id" < /dev/null > /dev/null 2>&1 &
fi
echo $! > "$J/pid"
printf 'JOB=started jobId=%s read=%s\n' "$id" "$read"
```

The `SCOPE` lines appear only when `scope:true`. Without a scope the background line is `setsid sh "$J/run.sh" ...`.

**Parsing the launch output.**
- Find the line that starts with `JOB=`. Its value is one of `started`, `running` or `error`.
- Read `jobId=<32 hex>`, `read=plain|sudo` (default `sudo`) and `reason=` from it.
- For `running`, also read the `user=`, `kind=` and `startedAt=` lines; these come from the lock file. A different kind holding the lock means "busy".

**Follow script.** Run every 1 s by the install follower and every 2 s by the action follower. `<OFF>` is the byte offset already read and the chunk cap is 65536 bytes.

```
JOBS=...; LOCKS=...
<job_alive>
J="$JOBS/<jobId>"
[ -d "$J" ] || { echo "FOLLOW=gone"; exit 0; }
[ -r "$J/job.log" ] || { echo "FOLLOW=denied"; exit 0; }
echo "FOLLOW=ok"
if [ -f "$J/done" ]; then cat "$J/done"
else pid=$(cat "$J/pid" 2>/dev/null); [ -n "$pid" ] && printf 'ALIVE=%s\n' "$(job_alive "$J" "$pid")"
fi
printf 'chunk='
tail -c +<OFF+1> "$J/job.log" | head -c 65536 | base64 | tr -d '\n'
echo
```

**Parsing the follow output.** Read `FOLLOW=(ok|gone|denied)`, `DONE=<rc>` and `ALIVE=yes|no|unknown`, then base64-decode the `chunk=` value and append it to the log with a streaming UTF-8 decoder. The job is finished when the chunk is shorter than 65536 bytes and `DONE` is present. If ALIVE=no with no DONE, treat it as exit 129 ("died"). If `denied` while reading as plain, switch to reading with sudo.

**Cancel script** (`refuseAfterPhase` is true for install):

```
<paths> <job_alive>
J="$JOBS/<id>"
[ -d "$J" ] || { echo "CANCEL=gone"; exit 0; }
[ -f "$J/done" ] && { echo "CANCEL=done"; exit 0; }
grep -Eq '^==> \[[4-9]/[0-9]\]' "$J/job.log" 2>/dev/null && { echo "CANCEL=refused"; exit 0; }
pid=$(cat "$J/pid" 2>/dev/null)
case "$pid" in ''|*[!0-9]*) echo "CANCEL=gone"; exit 0 ;; esac
kill -s TERM -- "-$pid" 2>/dev/null || { pkill -TERM -P "$pid" 2>/dev/null; kill -s TERM "$pid" 2>/dev/null; }
i=0
while [ $i -lt 20 ] && [ ! -f "$J/done" ] && [ "$(job_alive "$J" "$pid")" = yes ]; do sleep 0.1 2>/dev/null || sleep 1; i=$((i + 1)); done
if [ ! -f "$J/done" ] && [ "$(job_alive "$J" "$pid")" = no ]; then
  printf 'DONE=143\n' > "$J/done.tmp" && mv -f "$J/done.tmp" "$J/done"
  grep -qx "jobId=<id>" "$LOCKS/<lock>" 2>/dev/null && rm -f "$LOCKS/<lock>"
  [ -f "$J/locks" ] && while IFS= read -r L; do grep -qx "jobId=<id>" "$L" 2>/dev/null && rm -f "$L"; done < "$J/locks"
fi
echo "CANCEL=sent"
```

The result is parsed with `/CANCEL=(\w+)/`.

**Signal script** (used for "Run now" in prune):

```
J="$JOBS/<id>"; [ -d "$J" ] || { echo "SIGNAL=gone"; exit 0; }; [ -f "$J/done" ] && { echo "SIGNAL=done"; exit 0; }; : > "$J/<name>" && echo "SIGNAL=sent" || echo "SIGNAL=error"
```

**Running jobs of a prefix** (used for live stack jobs; prefix `st-`). It prints one `JOBLIST id=<id> kind=<k> started=<epoch> lock=<lockfile> ref=<base64 first line of $J/ref> user=<u>` line per job, followed by `JOBLIST=end`.

**Docker action job runner** (`BI` in useBackupTracking). It wraps a normal action script as a job body:
1. Launch with a 30 s timeout. The lock defaults to `ct-<id[:24]>` for one container, `st-<hash(project)>` for a stack or `bulk-<hash(ids)>` for several. The kind defaults to `ct-start|ct-stop|ct-resume|ct-restart|ct-remove|ct-kill|ct-pause|stack-stop|stack-restart|stack-start|stack-delete`.
2. Follow every 2 s with a 20 s timeout. It gives up as `lost` after 5 consecutive non-ok follows or after the cap (default 15 min).
3. Once the time budget passes, call `onStillRuns` (the UI toasts "The action still runs on the server…").
4. Return one of `{state: done|died|lost|busy|launch_error|sudo, output, exitCode}`.

---

### 4.2 Access gate (who runs Docker, plain vs sudo)

**Inputs.**
- The shared server role check (`##ROLEGRP|<id -nG output>`) gives `role` (sudo or standard), `elevation` (root, sudo or none), `reason` (nopass, needpw or rejected) and `groups`. That check is described with the header/SUDO badge.
- `inDockerGroup` is true when `groups` contains `docker`.

**Gate decision (`eQ`).**

| Condition | Result |
|---|---|
| role check error | gate `checkFailed` |
| role check not ready | gate `loading` |
| role is not `sudo` (Standard role) | gate `locked` |
| elevation=root | mode `root`; dockerViaSudo=false; runs `plain` |
| elevation=sudo and reason=nopass | mode `sudoNoPassword` |
| elevation=sudo, otherwise | mode `sudoPassword` |
| reason is needpw or rejected and the typed password was accepted | mode `sudoPassword` |
| no `sudo` binary and in docker group | mode `dockerGroup`; engine actions show "copy command" only |
| no `sudo` binary and not in docker group | gate `noSudo` |
| has sudo and in docker group | mode `dockerGroup`; engine actions ask for the password first |
| has sudo and not in docker group | gate `needsSudo` |

The "has sudo" fact comes from this script, run plain with a 20 s timeout:

```
command -v sudo >/dev/null 2>&1 && echo "sudo=yes" || echo "sudo=no"
```

**Access modes.**
- `readAs` runs reads and normal container actions. It equals the mode only when `dockerViaSudo` is true; otherwise it is `plain`. `dockerViaSudo` is true when mode ∉ {root, dockerGroup} and the user is not in the docker group. It also becomes true after a plain call hits `permission denied` on docker.sock (the `onPlainDenied` switch).
- `adminAs` runs engine work: install, start/restart, compose plugin, log limits. It is `root→plain`, `sudoNoPassword` or `sudoPassword`, and null otherwise.

**needsSudo screen.**
- Title "Docker needs sudo."
- Password field. Help text: "Kept in memory for this tab only. Never written to disk or into a command."
- Checkbox "Remember password on this device". Help text: "CtrlOps saves this password encrypted on this device and uses it for this server." The checkbox appears only when the connection has no saved sudo password.
- Continue button.

Submitting validates the password with the script `exit 0`, run with access `sudoPassword`, the password and a 20 s timeout.

| Result | What happens |
|---|---|
| exitCode 0 | Accepted; the optional remember step stores it. |
| exitCode 127 with no sudoFailure | "This server has no sudo command. Connect as root." |
| sudoFailure `notSudoer` | "This account has no sudo rights on this server." |
| anything else | "The sudo password did not work." |

If a saved sudo password is later rejected on any Docker call, it is deleted and the UI shows "The saved sudo password did not work. CtrlOps deleted it."

**Other gate screens** (all use a large icon, a title and a description):

| Gate | Title | Text / actions |
|---|---|---|
| loading | — | "CtrlOps checks your access." |
| checkFailed | "Could not check your access." | Retry + report + details |
| detectFailed | "Could not read the Docker state." | Retry + report + details |
| locked | "Docker needs root or sudo access." | "Your account on this server has the Standard role. Only root and sudo accounts can use Docker in CtrlOps." |
| noSudo | — | "This server has no sudo command. Connect as root." |

---

### 4.3 Detection (engine state probe)

**When it runs.** On tab open (unless a cached "hint" says to try the containers read first; then it runs right after the first read), on Refresh, and after engine start/restart.

**Call.** `ct({sessionId: dockerSession, script: DETECT, access: readAs, password, timeoutMs: 45000, label:"detect"})`. The result is cached per `dockerSessionId::connectionId`.

**Script.** `@OS` and `@PKG` are the shared OS and package-manager blocks shown right after it.

```
export PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/sbin:/usr/bin:/bin:$PATH"
LC_ALL=C; export LC_ALL
ts() { m=$(date +%s%N 2>/dev/null); case "$m" in *N*|"") m="$(date +%s)000";; *) m="${m%??????}";; esac; echo "@t $1 $m"; }
ts kernel
echo "---KERNEL---"
kernel=$(uname -s 2>/dev/null)
printf 'kernel=%s\n' "$kernel"
if [ "$kernel" != Linux ]; then echo "---END---"; exit 0; fi
T=
command -v timeout >/dev/null 2>&1 && T="timeout 10"
ts os
@OS
ts init
echo "---INIT---"
init=none
if command -v systemctl >/dev/null 2>&1; then
  s=$(systemctl is-system-running 2>/dev/null)
  [ -n "$s" ] && [ "$s" != offline ] && init=systemd
fi
[ "$init" = none ] && command -v rc-service >/dev/null 2>&1 && init=openrc
printf 'init=%s\n' "$init"
ts pkg
@PKG
ts docker
echo "---DOCKER---"
bin=$(command -v docker 2>/dev/null)
printf 'binary=%s\n' "$bin"
[ -n "$bin" ] && printf 'client=%s\n' "$($T docker --version 2>/dev/null | head -n 1)"
snap=no
command -v snap >/dev/null 2>&1 && $T snap list docker >/dev/null 2>&1 && snap=yes
printf 'snap=%s\n' "$snap"
uid=${SUDO_UID:-$(id -u)}
if [ -S "/run/user/$uid/docker.sock" ]; then echo "rootless=yes"; else echo "rootless=no"; fi
unit=no
[ "$init" = systemd ] && systemctl cat docker.service >/dev/null 2>&1 && unit=yes
printf 'unit=%s\n' "$unit"
ts state
echo "---STATE---"
state=unknown
if [ "$snap" = yes ]; then
  if $T snap services docker 2>/dev/null | grep -q ' active'; then state=active; else state=inactive; fi
elif [ "$unit" = yes ]; then
  state=$(systemctl is-active docker 2>/dev/null)
elif [ "$init" = openrc ]; then
  if rc-service docker status >/dev/null 2>&1; then state=active; else state=inactive; fi
fi
printf 'state=%s\n' "$state"
ask=no
case "$state" in active|reloading) ask=yes ;; esac
[ "$state" = unknown ] && [ -n "$bin" ] && ask=yes
ts engine
echo "---ENGINE---"
rc=
if [ "$ask" = yes ]; then
  out=$($T docker version --format '{{.Server.Version}}|{{.Server.APIVersion}}|{{range .Server.Components}}{{if eq .Name "containerd"}}{{.Version}}{{end}}{{end}}' 2>&1)
  rc=$?
  printf 'rc=%s\n' "$rc"
  printf 'server=%s\n' "$(printf '%s' "$out" | head -n 1)"
  if [ "$state" = active ] && [ "$unit" = yes ]; then
    printf 'activeMono=%s\n' "$(systemctl show docker -p ActiveEnterTimestampMonotonic --value 2>/dev/null)"
    printf 'procUptime=%s\n' "$(cut -d' ' -f1 /proc/uptime 2>/dev/null)"
  fi
fi
ts compose
echo "---COMPOSE---"
if [ -n "$bin" ]; then
  c=$($T docker compose version --short 2>/dev/null) && printf 'v2=%s\n' "$c"
  command -v docker-compose >/dev/null 2>&1 && printf 'v1=%s\n' "$($T docker-compose version --short 2>/dev/null)"
  $T docker buildx version >/dev/null 2>&1 && echo "buildx=yes"
fi
ts info
echo "---INFO---"
if [ "$rc" = 0 ]; then
  info=$($T docker info --format '{{.LoggingDriver}}|{{.Swarm.LocalNodeState}}|{{range .DriverStatus}}{{index . 1}},{{end}}|{{.DockerRootDir}}' 2>/dev/null)
  printf 'info=%s\n' "$info"
  root=${info#*|}; root=${root#*|}; root=${root#*|}
  [ -n "$root" ] && printf 'disk=%s\n' "$(df -P "$root" 2>/dev/null | awk 'NR==2 {print $2" "$3" "$5}')"
fi
ts logflags
echo "---LOGFLAGS---"
flags=no
{ [ "$unit" = yes ] && systemctl cat docker.service 2>/dev/null
  for e in $(systemctl show docker -p EnvironmentFiles --value 2>/dev/null | awk '{print $1}'); do cat "$e" 2>/dev/null; done
  cat /etc/sysconfig/docker /etc/conf.d/docker 2>/dev/null; } | grep -Eq -- '--log-(driver|opt)' && flags=yes
printf 'logFlags=%s\n' "$flags"
ts candidate
echo "---CANDIDATE---"
if [ -z "$bin" ]; then
  case "$pkg" in
    apt-get) apt-cache policy docker.io 2>/dev/null | awk '/Candidate:/ {print "candidate="$2; exit}' ;;
    dnf) dnf -C -q info docker 2>/dev/null | awk '/^Version/ { sub(/^[^:]*:[ \t]*/, ""); print "candidate=" $0; exit }' ;;
    yum) yum -C -q info docker 2>/dev/null | awk '/^Version/ { sub(/^[^:]*:[ \t]*/, ""); print "candidate=" $0; exit }' ;;
    zypper) zypper --no-refresh --non-interactive info docker 2>/dev/null | awk '/^Version/ { sub(/^[^:]*:[ \t]*/, ""); print "candidate=" $0; exit }' ;;
    apk) apk policy docker 2>/dev/null | awk 'NR==2 {sub(/:$/, "", $1); print "candidate="$1; exit}' ;;
    pacman) pacman -Si docker 2>/dev/null | awk '/^Version/ { sub(/^[^:]*:[ \t]*/, ""); print "candidate=" $0; exit }' ;;
  esac
fi
ts daemonjson
echo "---DAEMONJSON---"
[ -r /etc/docker/daemon.json ] && cat /etc/docker/daemon.json
ts journal
echo "---JOURNAL---"
[ "$state" = failed ] && [ "$unit" = yes ] && $T journalctl -u docker -n 12 --no-pager 2>/dev/null | grep -v '^-- ' | tail -n 12
ts lock
echo "---LOCK---"
[ -r /run/ctrlops/locks/install ] && cat /run/ctrlops/locks/install
ts end
echo "---END---"
```

`@OS` (shared helper, `serverOs`):

```
echo "---OS---"
ID=; VERSION_ID=; ID_LIKE=; PRETTY_NAME=; UBUNTU_CODENAME=; VERSION_CODENAME=; DEBIAN_CODENAME=
[ -r /etc/os-release ] && . /etc/os-release
printf 'id=%s\nversionId=%s\nidLike=%s\nname=%s\n' "$ID" "$VERSION_ID" "$ID_LIKE" "$PRETTY_NAME"
printf 'ubuntuCodename=%s\nversionCodename=%s\ndebianCodename=%s\n' "$UBUNTU_CODENAME" "$VERSION_CODENAME" "$DEBIAN_CODENAME"
printf 'arch=%s\n' "$(uname -m 2>/dev/null)"
```

`@PKG`:

```
echo "---PKG---"
pkg=
for p in apt-get dnf yum zypper apk pacman; do
  if command -v "$p" >/dev/null 2>&1; then pkg=$p; break; fi
done
printf 'pkg=%s\n' "$pkg"
if command -v sudo >/dev/null 2>&1; then echo "sudo=yes"; else echo "sudo=no"; fi
```

**Parsing.**
- Split the output into sections on lines matching `^---([A-Z]+)---$`. Ignore `@t <name> <ms>` timing lines.
- Inside a section, lines are `key=value`; split on the first `=` and trim the value.
- `complete` is true when the `END` section exists. If it is false, the error is "detection output incomplete".

Fields:
- `kernel`
- `os`: id lowercased, versionId, idLike split on spaces, name (defaults to `id versionId`), arch, codenames.
- `init`: systemd, openrc or none.
- `installPath`: mapped from `pkg`: apt-get→apt, dnf, yum, zypper, apk, pacman.
- `hasSudo`: `sudo != no`.
- `binary`: `!!binary`.
- `clientVersion`: regex `/version\s+v?([0-9][0-9A-Za-z.+~-]*)/i` on `client`, with a trailing comma stripped.
- `podman`: `/podman/i` on client.
- `snap`, `rootless`, `unit`: compared with `yes`.
- `state`: `STATE.state`, default `unknown`.
- `engine`: from `ENGINE`. If `rc` is absent, it is not asked. If rc=0, split `server` on `|` into version, api and containerd; `answered` is true when version is non-empty. `permissionDenied` is true when rc≠0 and the text matches `/permission denied/i`. `timedOut` is true when rc=124.
- `uptime`: `procUptime − activeMono/1e6` seconds, formatted `Xd Yh` / `Xh Ym` / `Xm`.
- `compose`: `{kind:"v2",version}`, then `{kind:"v1"}`, else `{kind:"missing"}`.
- `buildx`.
- `logging`: from `info`, split on `|` into driver, swarm, driverStatus and rootDir (the rest joined back). `imageStore` is `containerd` if driverStatus matches `/containerd\.snapshotter/`, otherwise `graph`.
- `disk`: `size used pct%` (KB) becomes `{sizeKb, usedKb, usedPct}`.
- `logFlags`.
- `candidate`.
- `daemonJson`: JSON.parse of the section; `"invalid"` on a parse error; null if empty.
- `journal`: lines tagged `err` if they match `/fail|error|fatal/i`.
- `installLock`: from the LOCK section `jobId=`, `user=`, `startedAt=`. If present, the UI re-attaches to the running install job.

**Results after detection.**
- If `engine.timedOut`: error `engine_timeout` ("docker version did not answer in 10 s").
- If mode plain and `engine.permissionDenied`: switch to sudo (onPlainDenied) and run again.
- If state is `activating` or `reloading`, or `active` but the engine did not answer and permission was not denied: poll again every **2 s**, up to **30 times** (60 s). After that, show the "noAnswer" variant.

**View derivation (`HJ`)**, checked in order:
1. kernel ≠ Linux: `notInstalled/unsupported(notLinux)` — "This server is not Linux. Docker Manager works on Linux servers."
2. podman: `unsupported(podman)` — "This server runs Podman in place of Docker."
3. rootless and not (unit or engine answered or snap): `unsupported(rootless)` — "This server runs Docker in rootless mode."
4. No binary: `notInstalled` with one of these variants:
   - `install`: installPath is set and the engine action is `run` or `askPassword`.
   - `needsRoot`: installPath is set but the user cannot elevate. "To install Docker, you need root or sudo." / "Ask an administrator to install Docker, or connect with an account that has sudo."
   - `blocked`: no package manager. "This server has no supported package manager. CtrlOps supports apt, dnf, yum, zypper, apk and pacman. Install Docker manually, then select Refresh." Includes a link to the "Docker install guide".
5. engine.permissionDenied: gate `needsSudo`.
6. Engine did not answer: view `stopped`, variant `starting` (state activating/reloading/active), `noServiceManager` (state unknown, init none, not snap) or `stopped`. It becomes `noAnswer` after the 60 s start timeout. The last journal lines are shown.
7. Otherwise: view `running`, with attention flags:
   - `compose`: compose.kind ≠ v2.
   - `logLimits`: not snap, no service log flags, daemon.json valid, driver (info driver, or daemon.json `log-driver`, default json-file) is json-file, and `log-opts.max-size` is unset.
   - `snap`.
   - `tooOld`: server version < 20.10.

**Engine info card.**
- version (server version or client version), API, containerd
- init label: `systemd`, `OpenRC`, `snap` or `no service manager`
- uptime, rootDir, imageStore

The chip shows "Engine healthy" / "Engine stopped" / "Engine starts" / "Engine unknown". The header line reads `Running · <version> · uptime <u>`.

---

### 4.4 Not installed → Install flow

**Not-installed screen.**
- Title "Docker Engine not installed".
- Text: "This host is reachable over SSH, but the Docker Engine isn’t installed yet. Install it to start managing containers, images, volumes and networks."
- Button "Install Docker".

**Consent dialog** — "Install Docker on <server>". Facts table:

| Fact | Content |
|---|---|
| OS | OS name and arch |
| Docker version | One of: "Docker 28.5.0 (or the newest stable version, if this OS has no 28.5.0) from the Docker repository." (apt/dnf); "If this server cannot use the Docker repository, CtrlOps installs the OS package, version <candidate>."; "CtrlOps installs the OS package, version <candidate>." (yum/zypper/apk/pacman); "OS package: not available." |
| Time | "About 2 to 5 minutes." |
| Changes | "Installs the Docker packages."; "Starts docker.service when the server starts."; "Adds log limits to /etc/docker/daemon.json: 10 MB and 3 files for each container."; and for pacman "This also updates all packages on this server." |

The dialog also has "Show commands" / "Hide commands" (shows the full install script), Cancel and Install.

If the access is `dockerGroup` with engineAction `askPassword`, the password prompt opens first and then the action runs. Installing needs adminAs.

**Install = background job** with kind `install`, lock `install`, scope true. It is launched by `adminAs` (launch timeout 30 s) and followed every **1 s** with the follow script. The job id is persisted in local storage at `ctrlops.docker.job.<connectionId>`, so reopening the tab re-attaches. If another login holds the lock, the UI shows "An install is running. Another login started it."

The job body is the five parts below joined with newlines: `[header, helpers, installer, PM block, compose/log/verify, main]`.

Header (pin `28.5.0`, compose `v5.6.0`):

```
J=${1:-/tmp}
OUT="$J/step.out"
PIN='28.5.0'
COMPOSE_VERSION='v5.6.0'
COMPOSE_SHA_X86='40343e21ca777173e69cff5dbafeb37c6f81f3b0d57d9e597f036e95eb63e76a'
COMPOSE_SHA_ARM='733ec76717ceb59052a9609b9dadfb523b2df8eab57a54212872d10a58078ea2'
LIMITS_JSON='{"log-driver":"json-file","log-opts":{"max-size":"10m","max-file":"3"}}'
OS_RELEASE='/etc/os-release'
DAEMON_JSON='/etc/docker/daemon.json'
PLUGIN_DIR='/usr/local/lib/docker/cli-plugins'
APT_LIST='/etc/apt/sources.list.d/docker.list'
APT_KEYRING='/etc/apt/keyrings/docker.asc'
YUM_REPO='/etc/yum.repos.d/docker-ce.repo'
WAIT_TRIES=30
WAIT_STEP=2
LIMITS_CHANGED=0
BACKUP=
ENGINE_VERSION=
REPO_TO_REMOVE=
```

Helpers:

```
phase() { printf '==> [%s/6] %s\n' "$1" "$2"; }
note() { printf '==> %s\n' "$*"; }
show() { printf '$ %s\n' "$*"; }
run() { show "$*"; "$@"; }
die() { note "error: $2"; exit "$1"; }
not_supported() {
  grep -Eqi 'unsupported distribution|not found amongst|does not have a release file|404 +not found|status code: 404|cannot download repomd|failed to download metadata|unable to locate package|no match for argument|unable to find a match|no package [^ ]+ available|not found in package names|no provider of|unable to select packages|target not found' "$1"
}
stop_on_conflict() {
  grep -Eqi 'conflicts with|--allowerasing' "$1" || return 0
  [ -z "$REPO_TO_REMOVE" ] || run rm -f "$REPO_TO_REMOVE"
  die 45 "packages on this server conflict with Docker (see the lines above)"
}
run_pkg() {
  show "$*"
  "$@" >"$OUT" 2>&1
  rc=$?
  cat "$OUT"
  [ "$rc" -eq 0 ] && return 0
  stop_on_conflict "$OUT"
  not_supported "$OUT" && return 2
  die 40 "the package manager failed (see the lines above)"
}
ver_ge() {
  awk -v a="$1" -v b="$2" 'BEGIN {
    sub(/^[0-9]+:/, "", a); sub(/^[0-9]+:/, "", b)
    split(a, x, /[^0-9]+/); split(b, y, /[^0-9]+/)
    for (i = 1; i <= 3; i++) { p = x[i] + 0; q = y[i] + 0; if (p > q) exit 0; if (p < q) exit 1 }
    exit 0 }'
}
has_systemd() { command -v systemctl >/dev/null 2>&1 && [ "$(systemctl is-system-running 2>/dev/null)" != offline ] && [ -n "$(systemctl is-system-running 2>/dev/null)" ]; }
```

Installer:

```
get_installer() {
  show "curl -fsSL https://get.docker.com -o $J/get-docker.sh"
  curl -fsSL https://get.docker.com -o "$J/get-docker.sh" || die 30 "could not download get.docker.com"
}
official() {
  if [ -n "$1" ]; then show "sh get-docker.sh --version $1"; sh "$J/get-docker.sh" --version "$1" >"$OUT" 2>&1
  else show "sh get-docker.sh"; sh "$J/get-docker.sh" >"$OUT" 2>&1; fi
  rc=$?
  cat "$OUT"
  [ "$rc" -eq 0 ] && return 0
  if [ -n "$1" ] && grep -qi 'not found amongst' "$OUT"; then
    note "pinned $1 not available for $ID $VERSION_ID; installing the newest stable"
    official ""
    return $?
  fi
  stop_on_conflict "$OUT"
  not_supported "$OUT" && return 2
  die 40 "the package manager failed (see the lines above)"
}
os_package() {
  cand=$(candidate)
  case "$cand" in
    ""|"(none)")
      if [ "$PM" = yum ] && command -v amazon-linux-extras >/dev/null 2>&1; then
        note "installing Docker from amazon-linux-extras"
        pkg_install && return 0
      fi
      die 41 "this OS has no Docker package$NO_PKG_HINT" ;;
  esac
  ver_ge "$cand" 20.10 || die 42 "the OS package is Docker $cand; CtrlOps needs 20.10 or later"
  note "installing the OS package, Docker $cand"
  pkg_install || die 41 "the OS package could not be installed"
}
```

**Package-manager block for `apt`:**

```
PM=apt
STEP3='Add Docker apt repository'
NO_PKG_HINT=
candidate() { apt-cache policy docker.io 2>/dev/null | awk '/Candidate:/ {print $2; exit}'; }
pkg_install() { run_pkg apt-get install -y docker.io; }
apt_repo() {
  parent=; code=
  case " $ID $ID_LIKE " in
    *" ubuntu "*) parent=ubuntu; code=${UBUNTU_CODENAME:-$VERSION_CODENAME} ;;
    *" debian "*|*" raspbian "*) parent=debian; code=${DEBIAN_CODENAME:-$VERSION_CODENAME} ;;
  esac
  [ -n "$parent" ] && [ -n "$code" ] || return 1
  run install -m 0755 -d "$(dirname "$APT_KEYRING")"
  show "curl -fsSL https://download.docker.com/linux/$parent/gpg -o $APT_KEYRING"
  curl -fsSL "https://download.docker.com/linux/$parent/gpg" -o "$APT_KEYRING" || die 30 "could not download the Docker key"
  chmod a+r "$APT_KEYRING"
  echo "deb [arch=$(dpkg --print-architecture) signed-by=$APT_KEYRING] https://download.docker.com/linux/$parent $code stable" > "$APT_LIST"
  show "apt-get update"
  apt-get update >"$OUT" 2>&1; rc=$?
  cat "$OUT"
  if not_supported "$OUT"; then note "Docker has no apt repository for $parent $code; removing it"; run rm -f "$APT_LIST" "$APT_KEYRING"; return 1; fi
  [ "$rc" -eq 0 ] || die 40 "apt-get update failed"
  v=$(apt-cache madison docker-ce 2>/dev/null | awk -v p="$PIN" '{ if (index($3, "5:" p "-") == 1) { print $3; exit } }')
  if [ -n "$v" ]; then set -- "docker-ce=$v" "docker-ce-cli=$v"
  else note "pinned $PIN not available for $parent $code; installing the newest stable"; set -- docker-ce docker-ce-cli; fi
  run_pkg apt-get install -y "$@" containerd.io docker-buildx-plugin docker-compose-plugin && return 0
  note "Docker packages are missing for $parent $code; removing the repository"
  run rm -f "$APT_LIST" "$APT_KEYRING"
  return 1
}
install_docker() {
  DEBIAN_FRONTEND=noninteractive; export DEBIAN_FRONTEND
  get_installer
  phase 4 'Install Docker Engine'
  official "$PIN" && return 0
  note "get.docker.com does not support this OS; trying the Docker apt repository"
  apt_repo && return 0
  os_package
}
```

**Package-manager block for `dnf`** (`rocky|almalinux|ol` skip get.docker.com):

```
PM=dnf
STEP3='Add Docker dnf repository'
NO_PKG_HINT=
candidate() { dnf -q info docker 2>/dev/null | awk '/^Version/ { sub(/^[^:]*:[ \t]*/, ""); print; exit }'; }
pkg_install() {
  dnf -q repoquery --qf '%{name}' --whatprovides docker 2>/dev/null | grep -qi podman && die 41 "here the docker package is Podman; CtrlOps v1 needs Docker Engine"
  run_pkg dnf -y install docker
}
dnf_repo() {
  case "$ID" in fedora) repo=fedora ;; rhel|rocky|almalinux|ol) repo=rhel ;; *) repo=centos ;; esac
  url="https://download.docker.com/linux/$repo/docker-ce.repo"
  run_pkg dnf -y install dnf-plugins-core
  if command -v dnf5 >/dev/null 2>&1; then set -- config-manager addrepo --from-repofile="$url" --overwrite
  else set -- config-manager --add-repo "$url"; fi
  run_pkg dnf "$@" || { run rm -f "$YUM_REPO"; return 1; }
  show "dnf -q makecache --repo docker-ce-stable"
  dnf -q makecache --repo docker-ce-stable >"$OUT" 2>&1; rc=$?
  cat "$OUT"
  if [ "$rc" -ne 0 ]; then
    if not_supported "$OUT"; then note "Docker has no dnf repository for $ID $VERSION_ID; removing it"; run rm -f "$YUM_REPO"; return 1; fi
    die 40 "dnf makecache failed"
  fi
  v=$(dnf -q list --showduplicates docker-ce 2>/dev/null | awk -v p="$PIN" '{ s = $2; sub(/^[0-9]+:/, "", s); if (index(s, p "-") == 1) last = s } END { print last }')
  if [ -n "$v" ]; then set -- "docker-ce-$v" "docker-ce-cli-$v"
  else note "pinned $PIN not available for $ID $VERSION_ID; installing the newest stable"; set -- docker-ce docker-ce-cli; fi
  run_pkg dnf -y install "$@" containerd.io docker-buildx-plugin docker-compose-plugin && return 0
  note "Docker packages are missing for $ID $VERSION_ID; removing the repository"
  run rm -f "$YUM_REPO"
  return 1
}
install_docker() {
  REPO_TO_REMOVE=$YUM_REPO
  case "$ID" in
    rocky|almalinux|ol) phase 4 'Install Docker Engine' ;;
    *)
      get_installer
      phase 4 'Install Docker Engine'
      official "$PIN" && return 0
      note "get.docker.com does not support this OS; trying the Docker dnf repository" ;;
  esac
  dnf_repo && return 0
  os_package
}
```

**Package-manager blocks for `yum`, `zypper`, `apk` and `pacman`:**

```
PM=yum
STEP3='Update package index'
NO_PKG_HINT=
candidate() { yum -q info docker 2>/dev/null | awk '/^Version/ { sub(/^[^:]*:[ \t]*/, ""); print; exit }'; }
pkg_install() {
  run_pkg yum install -y docker && return 0
  command -v amazon-linux-extras >/dev/null 2>&1 || return 2
  run_pkg amazon-linux-extras install -y docker
}
install_docker() { phase 4 'Install Docker Engine'; os_package; }
```

```
PM=zypper
STEP3='Update package index'
NO_PKG_HINT=" (on SLES, add the Containers Module first)"
candidate() { zypper --non-interactive info docker 2>/dev/null | awk '/^Version/ { sub(/^[^:]*:[ \t]*/, ""); print; exit }'; }
pkg_install() { run_pkg zypper --non-interactive install docker docker-compose; }
install_docker() { run_pkg zypper --non-interactive refresh; phase 4 'Install Docker Engine'; os_package; }
```

```
PM=apk
STEP3='Update package index'
NO_PKG_HINT=
candidate() { apk policy docker 2>/dev/null | awk 'NR==2 {sub(/:$/, "", $1); print $1; exit}'; }
pkg_install() { run_pkg apk add docker docker-cli-buildx docker-cli-compose; }
install_docker() { run_pkg apk update; phase 4 'Install Docker Engine'; os_package; }
```

```
PM=pacman
STEP3='Update package index'
NO_PKG_HINT=
candidate() { pacman -Si docker 2>/dev/null | awk '/^Version/ { sub(/^[^:]*:[ \t]*/, ""); print; exit }'; }
pkg_install() { run_pkg pacman -Syu --noconfirm --needed docker docker-compose; }
install_docker() { run_pkg pacman -Sy --noconfirm; phase 4 'Install Docker Engine'; os_package; }
```

**Compose, log limits, restart and verify** (shared by install, compose-plugin install, log limits and engine start/restart):

```
compose_binary() {
  case "$(uname -m)" in
    x86_64|amd64) a=x86_64; sum=$COMPOSE_SHA_X86 ;;
    aarch64|arm64) a=aarch64; sum=$COMPOSE_SHA_ARM ;;
    *) note "no Docker Compose build for $(uname -m)"; return 0 ;;
  esac
  run mkdir -p "$PLUGIN_DIR"
  show "curl -fsSL https://github.com/docker/compose/releases/download/$COMPOSE_VERSION/docker-compose-linux-$a -o $J/docker-compose"
  curl -fsSL "https://github.com/docker/compose/releases/download/$COMPOSE_VERSION/docker-compose-linux-$a" -o "$J/docker-compose" || die 30 "could not download Docker Compose"
  got=$(sha256sum "$J/docker-compose" 2>/dev/null | awk '{print $1}')
  [ -n "$got" ] || got=$(openssl dgst -sha256 "$J/docker-compose" 2>/dev/null | awk '{print $NF}')
  [ "$got" = "$sum" ] || die 44 "the Docker Compose download does not match its checksum"
  run install -m 0755 "$J/docker-compose" "$PLUGIN_DIR/docker-compose"
}
ensure_compose() {
  docker compose version >/dev/null 2>&1 && return 0
  note "adding the Docker Compose plugin"
  case "$PM" in
    apt) run_pkg apt-get install -y docker-compose-plugin || run_pkg apt-get install -y docker-compose-v2 ;;
    dnf) run_pkg dnf -y install docker-compose-plugin ;;
  esac
  docker compose version >/dev/null 2>&1 && return 0
  compose_binary
}
log_flags_set() {
  { has_systemd && systemctl cat docker 2>/dev/null; cat /etc/sysconfig/docker /etc/conf.d/docker 2>/dev/null; } | grep -Eq -- '--log-(driver|opt)'
}
apply_log_limits() {
  LIMITS_CHANGED=0; BACKUP=
  if log_flags_set; then note "the service file sets log options; log limits skipped"; return 0; fi
  run mkdir -p "$(dirname "$DAEMON_JSON")"
  if [ ! -s "$DAEMON_JSON" ]; then
    show "write $DAEMON_JSON (json-file, 10m x 3)"
    printf '%s\n' "$LIMITS_JSON" > "$DAEMON_JSON"
    LIMITS_CHANGED=1
    return 0
  fi
  command -v jq >/dev/null 2>&1 || { note "jq is missing; log limits skipped"; return 0; }
  drv=$(jq -r '."log-driver" // "json-file"' "$DAEMON_JSON" 2>/dev/null) || { note "daemon.json is not valid JSON; log limits skipped"; return 0; }
  [ "$drv" = json-file ] || { note "log-driver is $drv; log limits skipped"; return 0; }
  jq -e '."log-opts"."max-size"' "$DAEMON_JSON" >/dev/null 2>&1 && { note "log limits already set"; return 0; }
  BACKUP="$DAEMON_JSON.ctrlops-$(date +%Y%m%d%H%M%S)"
  run cp "$DAEMON_JSON" "$BACKUP"
  show "merge log limits into $DAEMON_JSON (your settings win)"
  if ! printf '%s\n' "$LIMITS_JSON" | jq -s '.[0] * .[1]' - "$DAEMON_JSON" > "$DAEMON_JSON.new"; then
    rm -f "$DAEMON_JSON.new"; note "the merge failed; log limits skipped"; return 0
  fi
  mv "$DAEMON_JSON.new" "$DAEMON_JSON"
  if command -v dockerd >/dev/null 2>&1 && dockerd --help 2>/dev/null | grep -q -- '--validate'; then
    if ! dockerd --validate --config-file "$DAEMON_JSON" >/dev/null 2>&1; then
      cp "$BACKUP" "$DAEMON_JSON"; note "dockerd rejected the new daemon.json; log limits not applied"; return 0
    fi
  fi
  LIMITS_CHANGED=1
}
restore_log_limits() {
  if [ -n "$BACKUP" ]; then cp "$BACKUP" "$DAEMON_JSON"; else rm -f "$DAEMON_JSON"; fi
  note "the engine did not answer with the new log limits; the old settings are back"
}
enable_restart() {
  if has_systemd; then run systemctl enable docker; run systemctl restart docker
  elif command -v rc-service >/dev/null 2>&1; then run rc-update add docker default; run rc-service docker restart
  else note "no service manager; start dockerd by hand"; fi
}
wait_engine() {
  i=0
  while [ "$i" -lt "${WAIT_TRIES:-30}" ]; do
    v=$(docker version --format '{{.Server.Version}}' 2>/dev/null) && [ -n "$v" ] && docker info >/dev/null 2>&1 && { ENGINE_VERSION=$v; return 0; }
    sleep "${WAIT_STEP:-2}"
    i=$((i + 1))
  done
  return 1
}
verify() {
  if ! wait_engine; then
    [ "$LIMITS_CHANGED" = 1 ] || die 20 "the Docker Engine does not answer"
    restore_log_limits
    enable_restart
    wait_engine || die 20 "the Docker Engine does not answer"
  fi
  show "docker version --format '{{.Server.Version}}'"
  echo "$ENGINE_VERSION"
  ver_ge "$ENGINE_VERSION" 20.10 || die 42 "Docker $ENGINE_VERSION is older than 20.10"
  note "engine $ENGINE_VERSION"
}
```

**Main install body:**

```
phase 1 'Connect over SSH'
note "running as $(id -un)"
phase 2 'Detect operating system'
show '. /etc/os-release && echo "$PRETTY_NAME $(uname -m)"'
ID=; VERSION_ID=; ID_LIKE=; PRETTY_NAME=; UBUNTU_CODENAME=; VERSION_CODENAME=; DEBIAN_CODENAME=
[ -r "$OS_RELEASE" ] && . "$OS_RELEASE"
echo "${PRETTY_NAME:-$ID $VERSION_ID} $(uname -m)"
if command -v snap >/dev/null 2>&1 && snap list docker >/dev/null 2>&1; then die 41 "Docker from snap is installed; CtrlOps does not install over it"; fi
if command -v docker >/dev/null 2>&1 && docker --version 2>/dev/null | grep -qi podman; then die 41 "docker here is Podman; CtrlOps v1 needs Docker Engine"; fi
phase 3 "$STEP3"
install_docker
ensure_compose
phase 5 'Enable docker.service'
apply_log_limits
enable_restart
phase 6 'Verify installation'
verify
note "done"
```

**Exit codes.**

| Code | Kind |
|---|---|
| 0 | ok |
| 20 | verify_failed |
| 30 | network |
| 40 | package_manager_locked |
| 41 | not_supported |
| 42 | too_old |
| 43 | not_supported |
| 44 | checksum |
| 45 | package_conflict |
| 124 | timeout |
| 129 | ssh_disconnected |
| 130, 143 | cancelled |

**Progress parsing** (`HA`). Process each log line:
- A line matching `^==> \[(\d)\/(\d)\]\s*(.*)$` is a phase marker. It sets the current phase n, and lines are counted per phase.
- `$ ...` lines are tagged `cmd`.
- Lines matching `/^(E: |ERROR|Error: |error: )|^==> error: /` are tagged `err`; everything else is `out`.
- `==> error: X` sets the error text. Other `==> X` lines are notes.
- Percentage: `phaseStart[n] + 2×linesInPhase`, capped at `phaseStart[n+1] − 1`, with `phaseStart = [0,8,22,37,56,87,98]`. It is 100 when done.
- The state comes from the `DONE=<rc>` file: done, cancelled (130/143), failed or running.
- Cancel is disabled once phase ≥ 4. The server also refuses to cancel at that point.

**Install UI.**
- Title "Installing Docker Engine…".
- Six-step list with a progress bar (pct) and a live log pane colored by line tag.
- Cancel button.
- After 30 min: "Still running after 30 minutes." with "View log".
- On failure: "The install stopped at step N: <error>.", and for too old "The OS package is Docker X. CtrlOps needs 20.10 or later." Also shows a details panel and "Retry".
- On success: "Docker Engine installed", then "Docker Engine is ready — loading dashboard…". Detection refreshes and the job state is cleared.

**Compose plugin install job** (kind `compose`):

```
<header>
<helpers>
PM='<installPath>'
<compose/log/verify block>
ensure_compose
show 'docker compose version'
docker compose version || die 41 "Docker Compose is still missing"
```

- Banner "Docker Compose is not installed." / "Stacks and Compose need the Compose plugin. CtrlOps installs a tested version."
- Button "Install Compose plugin".
- Toast "CtrlOps installed the Compose plugin." or "The Compose plugin install stopped. Try again."

**Log limits job** (kind `logLimits`):

```
<header>
<helpers>
PM=
<compose/log/verify block>
apply_log_limits
[ "$LIMITS_CHANGED" = 1 ] || exit 0
enable_restart
verify
```

- Banner "Container logs have no size limit." / "Logs can fill the disk. CtrlOps sets 10 MB and 3 files for each new container. This restarts the Docker Engine."
- Button "Apply log limits". It opens the restart-impact confirmation first.
- Result: "CtrlOps applied the log limits.", or "The log limits are not applied. The old settings are back." if the notes match `/old settings are back|not applied/`, or "The service file sets log options. CtrlOps did not change the log limits."

**Other banners.**
- Snap: "Docker from snap has limits." / "Stacks, Compose, Build and bind mounts outside your home folder are off. Snap Docker can read files only in your home folder."
- Too old: "Docker is too old." / "This server runs Docker X. CtrlOps needs 20.10 or later. Upgrade Docker to use all features."

---

### 4.5 Engine start / restart

**Stopped screen.**
- Title "Docker Engine stopped." / "The Docker Engine on this server does not run."
- Button "Start Docker"; while busy, "CtrlOps starts the Docker Engine."
- Variants:
  - noAnswer: "The Docker Engine did not start in 60 seconds. The last lines of its log are below." plus the journal lines.
  - noServiceManager: "This server has no service manager. Start dockerd manually."
- For dockerGroup users without sudo, a copy-command box shows `sudo systemctl start docker`, `sudo rc-service docker start` or `sudo snap start docker` with "Run this command as root or with sudo."

**Start/restart script.** Inline call (not a job) using `adminAs` with a 150 s timeout, label `engine-start` / `engine-restart`:

```
<header>
<helpers>
PM=
<compose/log/verify block>
run systemctl <start|restart> docker || die 40 "docker could not <start|restart>"      # or: run rc-service docker <x> / run snap <x> docker
wait_engine || die 20 "the Docker Engine does not answer"
note "engine $ENGINE_VERSION"
```

The result is `ok` (exit 0), `noAnswer` (exit 20), `sudo` or `failed`. The error message is the last `==> error: ` line. A detection refresh always follows.

**Restart confirmation** (header button "Restart Docker", shown only to root or sudo; tooltip "Only root or sudo can restart the Docker Engine.").
- Dialog title "Restart the Docker Engine on <server>?"
- Before opening, the impact read runs with `readAs` and a 20 s timeout:

```
export PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/sbin:/usr/bin:/bin:$PATH"
if command -v systemctl >/dev/null 2>&1 && systemctl cat docker.service >/dev/null 2>&1; then
  systemctl is-active --quiet docker || { echo "---ENGINE=stopped---"; exit 0; }
fi
echo "---ENGINE=running---"
ids=$(docker ps -q 2>/dev/null)
[ -n "$ids" ] && docker inspect --format '{{.Name}}|{{.HostConfig.RestartPolicy.Name}}' $ids 2>/dev/null
exit 0
```

- Parse lines with `^\/?([^|\s]+)\|(\S*)$`. Names whose policy is empty or `no` are "unprotected".
- The dialog warns "N running containers have no restart policy. They stay stopped after the restart." and offers Show details.
- Buttons: Restart / Cancel. On failure: "The Docker Engine did not restart."

**Engine-state check snippet** used at the top of every poll script (`ea[initKey]`). `initKey` is the snap / init detected, or `auto` before detection.

```
systemd: if command -v systemctl >/dev/null 2>&1 && systemctl cat docker.service >/dev/null 2>&1; then systemctl is-active --quiet docker || engine=inactive; fi
openrc:  rc-service docker status >/dev/null 2>&1 || engine=inactive
snap:    snap services docker 2>/dev/null | grep -q ' active' || engine=inactive
auto:    if command -v systemctl >/dev/null 2>&1 && systemctl cat docker.service >/dev/null 2>&1; then systemctl is-active --quiet docker || engine=inactive; elif command -v rc-service >/dev/null 2>&1 && [ -e /etc/init.d/docker ]; then rc-service docker status >/dev/null 2>&1 || engine=inactive; elif command -v snap >/dev/null 2>&1 && $T snap services docker 2>/dev/null | grep -q '^docker[.]'; then $T snap services docker 2>/dev/null | grep -q ' active' || engine=inactive; fi
```

---

### 4.6 Running view layout

**Header.**
- Title "Docker Dashboard" / "Manage Docker Engine across remote servers."
- Buttons: Refresh (re-detect and re-poll), Restart Docker, Quick Actions (primary).
- Engine chip.

**Sub-tab bar** (each tab has an info tooltip):

| Tab | Tooltip |
|---|---|
| Containers | "Apps that run on this server. Start, stop or restart them, read their logs and open a terminal. Containers from one compose file show as a stack." |
| Dashboard | "The health of this server at a glance: container counts, CPU, memory, disk, uptime and Docker storage. Use Quick Actions to start common tasks." |
| Images | "Templates that a container starts from. Pull one from a registry, create your own, run one, or delete images that no container uses." |
| Volumes | "Storage that stays after you remove a container. Use it for data such as databases and uploads. Check "in use" before you delete a volume." |
| Networks | "How containers connect to each other and to the outside. Create a network to let containers reach each other by name." |
| Logs | "Pick a container to read its output live. Reload or download the output to see why a container failed." |
| Domains | "Hostnames routed to this server, with their certificate status. Prepare a web server on ports 80 and 443 before you add a domain." |

**Which polls run per sub-tab.** "lists" are the images/networks/volumes parts; "storage" is `docker system df`.

| Section | containers | stats | detail (inspect) | host | storage | lists |
|---|---|---|---|---|---|---|
| dashboard | ✓ | – | ✓ | ✓ | ✓ | – |
| containers | ✓ | ✓ | ✓ | – | – | – |
| quickactions | ✓ | – | – | – | – | – |
| logs | ✓ | – | ✓ | – | – | – |
| images | ✓ | – | ✓ | – | ✓ | images |
| volumes | ✓ | – | – | – | – | volumes |
| networks | ✓ | – | – | – | – | networks |
| domains | ✓ | – | – | – | – | – (domains poll "full") |

Additional rules:
- An open container workspace (detail drawer) adds stats, detail, and the networks and info lists.
- The Create dialog adds containers, detail, and the images, networks, info and volumes lists.
- The Prune dialog adds storage.
- Nothing polls when the engine is not running.

---

### 4.7 Containers poll (the main loop)

**Script.** Built by `kQ` and run with `readAs`, `timeoutMs 40000` and `stamp:true`. A client-side race fails the call after 45 s. Per-command `timeout 8`.

```
export PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/sbin:/usr/bin:/bin:$PATH"
ts() { m=$(date +%s%N 2>/dev/null); case "$m" in *N*|"") m="$(date +%s)000";; *) m="${m%??????}";; esac; echo "@t $1 $m"; }
ts start
T=""; command -v timeout >/dev/null 2>&1 && T="timeout 8"
[probe only:]
[ "$(uname -s 2>/dev/null)" = Linux ] || { echo '---CTRLOPS:GUARD---'; echo notlinux; echo '---CTRLOPS:END---'; exit 0; }
if command -v podman >/dev/null 2>&1 && ! systemctl cat docker.service >/dev/null 2>&1; then { echo '---CTRLOPS:GUARD---'; echo podman; echo '---CTRLOPS:END---'; exit 0; }; fi
command -v docker >/dev/null 2>&1 || { echo '---CTRLOPS:GUARD---'; echo nobinary; echo '---CTRLOPS:END---'; exit 0; }
ts guard
[/probe only]
engine=active
<ea[initKey]>
echo '---CTRLOPS:ENGINE---'
echo "$engine"
printf 'start=%s\n' "$(systemctl show docker -p ActiveEnterTimestampMonotonic --value 2>/dev/null)"     # only when initKey=systemd
ts engine
if [ "$engine" != active ]; then echo '---CTRLOPS:END---'; exit 0; fi
[host only:]  echo '---CTRLOPS:HOST---'; <HOST lines>; ts host
[stats only:]
rs() { ts statsfrom; $T docker stats --no-stream --format '{{json .}}' 2>&1; echo "rc=$?"; ts statsto; }
sp=""; sf=$(mktemp 2>/dev/null) && { trap 'rm -f "$sf"' EXIT; rs > "$sf" & sp=$!; }
[/stats]
echo '---CTRLOPS:NOW---'
date +%s
echo '---CTRLOPS:PS---'
$T docker ps -a --no-trunc --format '<PSFORMAT>' 2>&1
echo "rc=$?"
ts ps
[workspace only: WSINSPECT/WSTOP/WSIO blocks, then ts workspace]
[stackJobs: echo '---CTRLOPS:STACKJOBS---'; ( <job list script, prefix st-> ) 2>/dev/null; ts stackjobs]
[detail only:]
echo '---CTRLOPS:INSPECT---'
ids=$($T docker container ls -aq 2>/dev/null)
[ -z "$ids" ] || $T docker container inspect $ids --format '<INSPECTFORMAT>' 2>&1
echo "rc=$?"
ts inspect
[/detail]
[stats only:]
echo '---CTRLOPS:STATS---'
if [ -n "$sp" ]; then wait "$sp"; cat "$sf"; else rs; fi
ts stats
[/stats]
ts end
echo '---CTRLOPS:END---'
```

**`<PSFORMAT>`** (default "labels"):

```
{"id":{{json .ID}},"names":{{json .Names}},"image":{{json .Image}},"state":{{json .State}},"status":{{json .Status}},"ports":{{json .Ports}},"networks":{{json .Networks}},"mounts":{{json .Mounts}},"project":{{json (.Label "com.docker.compose.project")}},"service":{{json (.Label "com.docker.compose.service")}},"oneOff":{{json (.Label "com.docker.compose.oneoff")}},"swarmStack":{{json (.Label "com.docker.stack.namespace")}},"swarmService":{{json (.Label "com.docker.swarm.service.name")}},"tags":{{json (.Label "ctrlops.tags")}},"workingDir":{{json (.Label "com.docker.compose.project.working_dir")}},"configFiles":{{json (.Label "com.docker.compose.project.config_files")}},"envFile":{{json (.Label "com.docker.compose.project.environment_file")}}}
```

Fallback: if the output matches `/template|can't evaluate field|function "json" not defined/i`, switch permanently to `{{json .}}` and retry immediately.

**`<INSPECTFORMAT>`** (default "slim"; falls back to `{{json .}}` if slim yields nothing):

```
{"name":{{json .Name}},"startedAt":{{json .State.StartedAt}},"finishedAt":{{json .State.FinishedAt}},"exitCode":{{json .State.ExitCode}},"oomKilled":{{json .State.OOMKilled}},"restartCount":{{json .RestartCount}},"restartPolicy":{{json .HostConfig.RestartPolicy.Name}},"stopTimeout":{{json .Config.StopTimeout}},"networks":{{json .NetworkSettings.Networks}},"imageId":{{json .Image}}}
```

**`<HOST lines>`** (dashboard only). `dirs` is `[DockerRootDir]` plus `/var/lib/containerd` when the image store is containerd, or `["/"]` if rootDir is unknown.

```
printf 'cpu=%s\n' "$(head -n 1 /proc/stat 2>/dev/null)"
printf 'mem=%s\n' "$(awk '/^MemTotal:/{t=$2} /^MemAvailable:/{a=$2} END{print t" "a}' /proc/meminfo 2>/dev/null)"
c=$(grep -c '^processor' /proc/cpuinfo 2>/dev/null); [ -n "$c" ] && [ "$c" != 0 ] || c=$(nproc 2>/dev/null); printf 'cores=%s\n' "$c"
printf 'load=%s\n' "$(cut -d' ' -f1-3 /proc/loadavg 2>/dev/null)"
printf 'up=%s\n' "$(cut -d' ' -f1 /proc/uptime 2>/dev/null)"
printf 'disk=%s|%s\n' '<dir>' "$(df -P '<dir>' 2>/dev/null | awk 'NR==2{m=$6; for(i=7;i<=NF;i++) m=m" "$i; print $2" "$3" "$4"|"m}')"     # per dir
```

**Workspace blocks** (container detail drawer). These run only for a valid id `^[a-f0-9]{12,64}$`. The cgroup grep uses the lowercase first 12 characters of the id.

```
echo '---CTRLOPS:WSINSPECT---'
$T docker container inspect --format '{{json .}}' '<id>' 2>&1
echo "rc=$?"
echo '---CTRLOPS:WSTOP---'
$T docker top '<id>' 2>&1
echo "rc=$?"
echo '---CTRLOPS:WSIO---'
p=<pid>
if grep -q '<id12>' "/proc/$p/cgroup" 2>/dev/null; then
  [ -r "/proc/$p/net/dev" ] && { echo "@net"; cat "/proc/$p/net/dev"; }
  cg=$(sed -n 's/^0:://p' "/proc/$p/cgroup" 2>/dev/null | head -n 1)
  if [ -n "$cg" ] && [ -r "/sys/fs/cgroup$cg/io.stat" ]; then echo "@io2"; cat "/sys/fs/cgroup$cg/io.stat";
  else b=$(sed -n 's/^[0-9]*:[^:]*blkio[^:]*://p' "/proc/$p/cgroup" 2>/dev/null | head -n 1); f="/sys/fs/cgroup/blkio$b/blkio.throttle.io_service_bytes"; if [ -n "$b" ] && [ -r "$f" ]; then echo "@io1"; cat "$f"; fi; fi
fi
echo "rc=0"
```

When each block is included:
- WSINSPECT: on the first open, every 30 s, or when the row's state changed.
- WSTOP: only while running or paused and the Processes view is shown.
- WSIO: only when the PID is known.

**Parsing (`bc`).**
- Split on `^---CTRLOPS:([A-Z]+)---$`. Collect `@t name ms` stamps separately.
- Each section's last non-empty line matching `rc=(-?\d+)` is its exit code; the remaining lines are data.
- Fields:
  - `complete`: `END` is present.
  - `guard`: first GUARD line.
  - `engine`: first ENGINE line without `=` (active or inactive).
  - `startMark`: ENGINE `start=` number. When it changes between ticks, the engine restarted externally.
  - `nowMs`: NOW × 1000.

**PS row mapping** (`bZ`). Each line is JSON. In `{{json .}}` mode, labels are parsed from the `Labels` CSV string, where a comma inside a value is joined back.

| Field | Derivation |
|---|---|
| `id` | id |
| `name` | first of `names` split on `,`, leading `/` stripped; fallback id[:12] |
| `image` | image |
| `state` | state lowercased (created/running/paused/restarting/removing/exited/dead) |
| `statusText` | status |
| `statusUptime` | `^Up (.+?)(?: \(.*\))?$` with a leading "About " removed |
| `health` | status contains `(healthy)` → healthy, `(unhealthy)` → unhealthy, `(health: starting)` → starting |
| `exitCode` | `^Exited \((-?\d+)\)` |
| `ports` | see below |
| `networks` | CSV |
| `mounts` | CSV of volume names or host paths |
| `project` | compose project |
| `service` | compose service or swarm service |
| `oneOff` | `"true"` |
| `swarm` | swarm service exists, or swarm stack without a compose project |
| `swarmStack` | swarm stack |
| `tags` | CSV of `ctrlops.tags` |
| `workingDir`, `configFiles`, `envFile` | compose labels |

Ports are parsed from the CSV by `^(?:(.*):)?([\d-]+)->([\d-]+)\/(\w+)$`, deduplicated by `hostPort>containerPort/proto`, and a non-loopback binding is preferred. The result is `{hostIp, hostPort, containerPort, proto}`. hostIp is `0.0.0.0` unless loopback (`127.0.0.1`, `::1`); a loopback-only port shows "This port accepts connections from the server only".

Hidden: containers named like `^ctrlops-(?:bk|rs)-\d{8}T\d{6}Z-[0-9a-f]{4}(?:-[a-z]+)?$` (backup/restore helpers).

**STATS mapping** (`OX`). Each JSON line, keyed by `Name`:
- `cpuPct = parseFloat(CPUPerc)`.
- `MemUsage`, `NetIO` and `BlockIO` are each split on `/` into memBytes/memLimitBytes, netRx/netTx and blockRead/blockWrite.
- Units: `b`, `kb`=1e3, `mb`=1e6, `gb`, `tb`, `kib`=1024, `mib`, `gib`, `tib`, case-insensitive, via `^([\d.]+)\s*([a-zA-Z]+)$`.

**INSPECT mapping** (`SZ`), keyed by name without the `/`: `{startedAt, finishedAt (ms), exitCode, oomKilled, restartCount, restartPolicy (default "no"), stopTimeout, networks (keys), ip (first IPAddress), imageId}`.

**Merged row** (`EZ`). The PS row plus:
- the detail fields
- for running containers, stats: `cpuPct`, `memBytes`, `memLimitBytes`, `io: {net:{rx,tx}, block:{read,write}}`
- `statsPending` while running and no stats have arrived yet
- `exitCode` taken from detail if the container exited and no code was parsed
- `oomKilled` only when exited
- `restartLoop`: state is `restarting`; or restartCount rose by ≥3 within the readings window (readings are kept 10 min and reset when the count drops); or running with restartCount ≥3 and started less than 60 s ago.

**Host reading** (`DI`). From `key=value` lines:
- `cpu`: from `/proc/stat` line 1, `total = sum of fields`, `idle = f[3]+f[4]` (idle+iowait). cpuPct = `100×(Δtotal−Δidle)/Δtotal`, computed only if the previous sample is at most 3 ticks old.
- `mem`: `MemTotal MemAvailable` in KB. used = total − available.
- `cores`, `load1` (first of the load triple), `uptimeSec`.
- `disks`: `path|size used avail|mount`, giving `{path, mount, sizeBytes, usedBytes, availBytes, pct = used/(used+avail)}`.
- After 2 failed reads, show "Could not read the server values."

**Signature.** The sorted `id:state` list. When it changes, an inspect is scheduled within 10 s.

**Scheduling.**
- Tick: **5 s** when `readAs` is plain, **10 s** when sudo.
- After a failure: `tick × 2^min(fails,3)`, capped at **40 s**. The UI shows "CtrlOps tries again automatically in N s." with a countdown and "The list shows the data from N s ago."
- Detail (inspect): on the first tick, every **30 s**, or within **10 s** of a signature change.
- Stats are first requested right after the first successful list (an immediate extra tick), then on every tick on the Containers tab.
- The loop pauses while the window is hidden (`visibilitychange`) and resumes when visible.
- Two consecutive `engine=inactive` results (or `daemon_down`) trigger re-detection, which leads to the stopped view.
- If PS rc ≠ 0 with `permission_denied` while plain: switch to sudo.

**Error states.**
- First load failed: "Could not read the containers." / "CtrlOps could not read the container list from this server. Try again." with Retry.
- Failure with stale data: an old-data banner whose title is "The server did not answer in time." (timeout), "Connection lost." (ssh) or "Could not read the containers." (other).
- Incomplete output (no END marker): kind `incomplete`. If exit 125 with no output: `launch_failed`.

---

### 4.8 Containers tab (list UI)

**Header.**
- Title "Containers" with the line "R running · S stopped · O other".
- Search "Search containers…".
- Filter by status: chips for running, stopped and other. "Clear filter".
- "Create" menu: Create Container, Create Database, from a template, from a repo, compose deploy.

**Columns:** `container · image`, `network`, `status`, `resources`, `actions`.

**Grouping.**
- Containers with a compose `project` are grouped into a collapsible stack row ("stack" badge). The row shows "N services · compose project", "X/Y up", published port count, and summed CPU/mem.
- Swarm stacks show "N services · swarm stack" and are read-only.
- Toolbar actions: "Expand all stacks" / "Collapse all stacks".

**Row content.**
- Name, image, tags, compose tooltip "Created by Docker Compose — project P, service S".
- Port chips. Each port has "Open in the browser" (http://host:port), "Copy URL" and "Forward to localhost" (port-forwarding feature). Overflow shows "+N".
- Networks.
- Status pill (running green / stopped red / starting blue / unknown grey). It shows "up X", "exited (N)", "OOM", "restarting ×N", "restart loop", or a health badge ("Health check: …" / "This container has no health check.").
- Resources: "X cpu", "Y mem".

**Row actions** (the primary action depends on state):

| State | Primary action |
|---|---|
| created/exited | Start |
| running/restarting | Stop |
| paused | Resume |

Other row actions: Restart, Logs (opens the workspace Logs tab), Delete. Overflow menu: Copy name, Copy ID.

Disabled reasons:
- removing: "Docker removes this container."
- dead: "This container is dead. You can only delete it."
- swarm: "A swarm service manages this container."
- busy: "Another action runs on this container or stack."
- While an action runs the row shows "start in progress", "stop in progress" and so on.

**Stack row actions:** Restart stack, Stack down (stop), Start, Delete Stack.

**Selection and bulk actions.**
- Checkbox per row and a "Select all rows of this page" checkbox.
- The bar reads "N selected (M hidden by filters)" and offers Start (N), Stop (N), Restart (N), Delete (N) and "Clear selection".
- While a bulk action runs: "A bulk action runs. Wait until it ends."

**Paging.** Page size options are persisted; the pager label is "rows".

**Empty states.**
- "No containers on this server." / "Create a container, or deploy a compose stack."
- "No containers match “q”" with "Clear search".
- "No containers match the filter." with "Clear filters".

**Confirmation dialogs.**
- **Delete one:** "Delete <name>?" — "CtrlOps removes this container from the server <server>. You lose the data in the container." If running, adds "This container runs. CtrlOps stops it first." and the button becomes "Stop and delete". For compose containers: "This container is part of the stack P. Docker Compose makes it again at the next deploy." The dialog can also offer to delete the container's named volumes; volume mounts come from the mounts read (see below).
- **Bulk delete:** "Delete N containers?" — "CtrlOps removes these containers from the server S." Adds "K of these containers run. CtrlOps stops them first." and requires typing `delete N` ("Type delete N to confirm.").
- **Stack down:** "Stop the stack P?" — "CtrlOps stops the N containers of this stack on the server S. The stack stays in the list." (or "No container of this stack runs…"). Button "Stop stack".
- **Delete Stack:** "Delete the stack P?" — "N containers and the networks of the stack." Checkbox "Also remove volumes" lists each volume as removed / kept / "not made by this stack", warns "Docker removes the data in these volumes.", and says "Files in <dir> are kept." Requires typing the stack name ("Type P to confirm.").
- **Kill (SIGKILL)** (workspace): "Kill <name>?" — "The programs in the container stop at once. The container loses data that it did not save." Button "Kill".

**Mounts read before delete** (`readAs`, 20 s):

```
export PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/sbin:/usr/bin:/bin:$PATH"
T=""; command -v timeout >/dev/null 2>&1 && T="timeout 20"
$T docker container inspect --format '{"name":{{json .Name}},"mounts":{{json .Mounts}}}' -- '<id1>' '<id2>' 2>&1
echo "rc=$?"
echo '---CTRLOPS:END---'
```

**Container action script** (`Z9`; action ∈ start, stop, resume, restart, kill, pause, remove). `<verb>` is start, stop, unpause, restart, kill or pause.

```
export PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/sbin:/usr/bin:/bin:$PATH"
up=""                                                           # start/restart only
# per target:
out=$(docker <verb> '<id>' 2>&1); rc=$?
#   remove instead:
#   docker stop '<id>' >/dev/null 2>&1                          # only if running/paused/restarting
#   out=$(docker rm -f '<id>' 2>&1); rc=$?
#   if [ "$rc" -ne 0 ] && printf '%s' "$out" | grep -q 'No such container'; then rc=0; out=""; fi
printf 'RESULT %s %s %s\n' '<id>' "$rc" "$(printf '%s' "$out" | tr '\n\r' '  ' | tail -c 600)"
[ "$rc" -eq 0 ] && up="$up <id>"                                # start/restart only
# start/restart: after all targets
if [ -n "$up" ]; then
  i=0; while [ $i -lt 2 ]; do sleep 1; down=""; for c in $up; do [ "$(docker container inspect --format '{{.State.Status}}' "$c" 2>/dev/null)" = running ] || down=1; done; [ -n "$down" ] && break; i=$((i+1)); done
  for c in $up; do st=$(docker container inspect --format '{{.State.Status}}|{{.State.ExitCode}}|{{.RestartCount}}' "$c" 2>/dev/null | head -n 1); printf 'STATE %s %s\n' "$c" "$st"; case "${st%%|*}" in running|paused|"") ;; *) docker logs --tail 20 "$c" 2>&1 | tail -n 20 | sed "s/^/LOG $c /" ;; esac; done
fi
# remove with volumes ticked: helper functions (see Volumes) then per volume:
printf 'VOLRESULT %s %s\n' '<vol>' "$(vol_rm '<vol>' 'vol-<hash>')"
echo '---CTRLOPS:END---'
```

**Stack action script** (`tz`; stack_stop→stop, stack_restart→restart, stack_start→start, stack_delete→`down` or `down -v`):

```
export PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/sbin:/usr/bin:/bin:$PATH"
<optional per-call lock lines>
unset COMPOSE_FILE COMPOSE_PROJECT_NAME COMPOSE_PROFILES COMPOSE_ENV_FILES
cd / 2>/dev/null
out=$(docker compose -p '<project>' <stop|restart|start|down|down -v> 2>&1); rc=$?
printf 'STACKLEFT %s\n' "$(docker ps -aq --filter label=com.docker.compose.project=<project> 2>/dev/null | wc -l | tr -d ' ')"     # delete only
docker volume ls -q --filter label=com.docker.compose.project=<project> 2>/dev/null | while IFS= read -r v; do printf 'STACKVOLLEFT %s\n' "$v"; done   # delete with -v only
printf 'RESULT %s %s %s\n' stack "$rc" "$(printf '%s' "$out" | tr '\n\r' '  ' | tail -c 600)"
echo '---CTRLOPS:END---'
```

The project name must match `^[a-z0-9][a-z0-9_-]*$`.

**Per-call lock.** When a stack action runs inline, the lock lines take a lock named after the stack. They print `LOCK=busy kind=<k>` and `---CTRLOPS:END---` if another job holds it. The UI then shows "Another action runs on this stack."

**Time budget and runner** (`dA`).
- Budget: `20 s + Σ per target`, plus 10 s per ticked volume for remove. Per target:
  - start/resume/kill/pause: 10
  - stop: stopTimeout (default 10) if live, else 0
  - restart: the stop value + 10
  - remove: stopTimeout + 10 if live, else 5
- Budget > 60 s: run as a background job (4.1). Otherwise run inline with timeout `min(budget, 80)` s.
- Access is `readAs`. If any result is `permission_denied` while plain, switch to sudo and rerun once.

**Result parsing.**
- Lines `^RESULT (\S+) (-?\d+) ?(.*)$` give `{id, rc, text}`. ok = rc==0 or "already in that state".
- Lines `^STATE (\S+)(?: (\S*))?$` (`status|exitCode|restarts`) and `^LOG (\S+) ?(.*)$` are collected.
- After start/restart, a status of `exited|dead|created|removing` means "stopped after start", and `restarting` means "restarting after start". The message is "X started, then stopped at once. Exit code N." (or "…then stopped." / "…and Docker restarts it again and again."). The detail reads "Docker shows S, exit code N, R restarts, 1–2 seconds after the start.", followed by the LOG tail and a "Recreate…" fix button.
- The result is complete only when `---CTRLOPS:END---` is present; otherwise "The action still runs on the server. The list shows the result when it ends."
- VOLRESULT lines: `ok | gone | inuse <names> | busy backup | busy unchecked | fail <text>`.

**Toasts.**
- Success: "X started", "X stopped", "X resumed", "X restarted", "X deleted", "X killed (SIGKILL)", "X paused". Stacks: "Stack P stopped" and so on.
- Bulk: "N containers started" or "K of N containers stopped. M failed."
- Failures: one notification card per target ("Could not start X." …) with Retry and details.
- After any action the list refreshes immediately.

---

### 4.9 Container workspace (detail drawer)

Opened by clicking a container. It can show several tabs at once, supports a split view ("Split logs") and full screen.

**Header.**
- Name and "image · ID <short>".
- Buttons: Start, Stop, Pause, Resume, Restart.
- "More actions": Kill (SIGKILL), Recreate, Duplicate, Delete container, View raw inspect, Copy exec command, Copy logs command, Copy ID.
- Copy exec command: `[sudo ]docker exec -it <name> sh`.
- Copy logs command: `[sudo ]docker logs -f <name>`.

**Tabs:** Overview, Logs, Terminal, Env, Volumes, Files, Network, Compose File (compose containers only), Domain.

**Overview.**
- Details rows: ID, Status, Name (editable), Tags (editable), Restart policy (editable), Start time, Created, Health ("S · N failures in a row"), Restarts, Command, Memory limit, CPU limit.
- Tiles: Memory, CPU, Network (↑x/s ↓y/s), Block I/O (read/write per s). Sparklines cover "Last N minutes" and are fed by stats and WSIO deltas:
  - net: sum of `/proc/<pid>/net/dev` columns 0 (rx) and 8 (tx), excluding `lo`
  - io2: sum of `rbytes=` / `wbytes=` in `io.stat`
  - io1: `^\d+:\d+ (Read|Write) (\d+)$` lines
- Mounted Volumes, Port Mapping, Labels.
- Processes (from `docker top`):
  - The first line holds the titles. The last column (CMD) takes the rest of the line.
  - Filter "Filter processes…", sortable columns.
  - Per-process "Stop process" (TERM) and "Kill process" (KILL), with confirmation "Kill process N?" / "Stop process N?" — "The process stops at once." For the main process: "This is the main process. The container stops."

**Process signal script:**

```
export PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/sbin:/usr/bin:/bin:$PATH"
p=<pid>
if grep -q '<id12>' "/proc/$p/cgroup" 2>/dev/null; then out=$(kill -<TERM|KILL> "$p" 2>&1); rc=$?; else out="process not in this container"; rc=3; fi
printf 'RESULT %s %s %s\n' '<id>' "$rc" "$(printf '%s' "$out" | tr '\n\r' '  ' | tail -c 600)"
echo '---CTRLOPS:END---'
```

**Edit actions.** All use the wrapper:

```
export PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/sbin:/usr/bin:/bin:$PATH"
out=$(<CMD> 2>&1); rc=$?
printf 'RESULT %s %s %s\n' '<id>' "$rc" "$(printf '%s' "$out" | tr '\n\r' '  ' | tail -c 600)"
echo '---CTRLOPS:END---'
```

| Edit | `<CMD>` | Notes |
|---|---|---|
| Rename | `docker rename '<id>' '<newname>'` | Max 128 chars; "A container with this name exists."; compose note "Compose sets its own name again on the next deploy." |
| Restart policy | `docker update --restart '<no\|always\|unless-stopped\|on-failure[:N]>' '<id>'` | Retries 0–100, 0 = no limit; auto-remove containers cannot have a policy |
| Limits | `docker update --memory <bytes>b [--memory-swap <bytes>b\|-1] --cpus <n.nn> '<id>'` | See below |

Limit rules:
- Memory must be ≥ 6 MB and CPU ≥ 0.01. Show "The container uses X now. A lower limit can stop it." when lowering below current use.
- Swap follows the memory: if swap is 0 or equals 2×mem, set it to 2× the new memory; if swap < the new memory, set it to 2× and show the note; if swap is -1, keep it.
- "No limit" needs a recreate: "Docker cannot remove a limit from a container. CtrlOps applies No limit with a recreate."

**Env tab.** Variables from inspect `Config.Env`, with search and show/hide/copy value. Note: "To change a value, change the compose file, or use Duplicate → Edit first."

**Network tab.**
- IP Address, Gateway, MAC per network.
- "Connect to a network":
  ```
  export PATH=...
  docker network connect [--alias '<alias>'] -- '<network>' '<container>' 2>&1
  echo "NET_RC=$?"
  ```
- Disconnect:
  ```
  docker network disconnect -- '<network>' '<container>' 2>&1
  echo "NET_RC=$?"
  ```

**Terminal tab** (interactive exec over a PTY).
1. Probe the shells:
   ```
   <PATH line>
   out=$(docker exec '<id>' sh -c 'for s in bash ash zsh sh; do p=$(command -v "$s" 2>/dev/null) && echo "SHELL $s $p"; done; echo "UID $(id -u 2>/dev/null)"' 2>&1); rc=$?
   printf '%s\n' "$out"
   if ! printf '%s\n' "$out" | grep -q '^SHELL '; then
     out=$(docker exec '<id>' /bin/bash -c 'echo "SHELL bash /bin/bash"; echo "UID $(id -u)"' 2>&1); rc=$?
     printf '%s\n' "$out"
   fi
   echo "PROBE_RC=$rc"
   ```
   Parse `^SHELL (bash|ash|zsh|sh) (\/[A-Za-z0-9/_.-]+)$` and `UID n`.
2. Open the PTY with `invoke("ssh_open_exec", {sessionId: "<sessionId>::docker-<kind>-<n>", cols, rows, command, onData: Channel})`. The command is `sh -c <q:INNER>`, where `<q:...>` is single-quote escaping and INNER is:
   ```
   PATH="$PATH:/usr/local/sbin:/usr/local/bin:/usr/sbin:/sbin:/usr/bin:/bin"; export PATH; umask 077; mkdir -p "$HOME/.cache/ctrlops/streams" 2>/dev/null; { echo "$$ <id>" > "$HOME/.cache/ctrlops/streams/<deviceId>-<streamId>.pid"; } 2>/dev/null; <SUDO>docker exec -it -e TERM=xterm-256color --detach-keys 'ctrl-^,ctrl-^,ctrl-^'[ -u 0] <id> <shellPath> -c <q:printf '\033]7766;%s\007' "$$"; exec <shellPath>>
   ```
   - `<SUDO>` is `exec ` (plain), `exec sudo -n -- env "PATH=$PATH" ` (sudoNoPassword) or `IFS= read -r SUDO_PROMPT; export SUDO_PROMPT; exec sudo -S -- env "PATH=$PATH" ` (sudoPassword).
   - The OSC `ESC]7766;<pid>BEL` reports the shell PID and is stripped from the display.
3. Input goes through `ssh_write {sessionId, data}`. Resizes go through `ssh_resize {sessionId, cols, rows}` (defaults 80×24, max 65535). Close with `ssh_close_shell {sessionId}`.
4. Output arrives on the event `<key>-shell-output` (`{output}`); close arrives on `<key>-shell-closed` (`{reason, exitCode}`).
5. On close, the inner shell is HUP'd: `docker exec[ -u '<user>'] '<id>' sh -c 'kill -HUP -- "$1" 2>/dev/null || kill -HUP "$1"' _ <pid>`.

`<deviceId>` is 8 hex chars persisted in localStorage `ctrlops.streamDeviceId`; `<streamId>` is 8 random hex chars.

**Sudo password over a PTY** (logs and terminal).
1. The client first writes a random prompt string plus `\n`; the remote reads it as SUDO_PROMPT.
2. The client watches the output for that prompt and answers with the password plus `\n`.
3. If a sudo rejection text appears, it stops with state `sudoRejected`.
4. If an unknown prompt (for example OTP) is still there after 1 s, it stops with `otp`: "CtrlOps cannot answer this sudo prompt. Use NOPASSWD sudo or the docker group for live logs."

**Stale stream sweep** (run periodically). It kills leftover `docker logs/exec` processes from this device that are no longer open:

```
<PATH line>
export LC_ALL=C
dev=<deviceId>
open=" <open stream ids> "
d="$HOME/.cache/ctrlops/streams"
keep() { if [ -n "$(find "$1" -mmin +1440 2>/dev/null)" ]; then rm -f "$1"; echo "SWEEP old $2"; else echo "SWEEP skip $2"; fi; }
if [ -d "$d" ]; then
  for f in "$d/$dev"-*.pid; do
    [ -f "$f" ] || continue
    sid=${f##*/}; sid=${sid#"$dev"-}; sid=${sid%.pid}
    case "$sid" in ????????) ;; *) continue ;; esac
    case "$sid" in *[!0-9a-f]*) continue ;; esac
    case "$open" in *" $sid "*) continue ;; esac
    pid=; cid=; { read -r pid cid < "$f"; } 2>/dev/null
    case "$pid" in ""|0*|1|*[!0-9]*) rm -f "$f"; echo "SWEEP gone $sid"; continue ;; esac
    if ! e=$(kill -0 "$pid" 2>&1); then
      case "$e" in *"o such process"*) rm -f "$f"; echo "SWEEP gone $sid"; continue ;; esac
    fi
    c="/proc/$pid/cmdline"
    if [ ! -r "$c" ]; then keep "$f" "$sid"; continue; fi
    cmd=" $(tr '\000' ' ' < "$c" 2>/dev/null) "
    if [ "$cmd" = "  " ]; then keep "$f" "$sid"; continue; fi
    case "$cid" in ""|*[!a-z0-9_.-]*) rm -f "$f"; echo "SWEEP reused $sid"; continue ;; esac
    case "$cmd" in
      *" docker "*|*"/docker "*)
        case "$cmd" in
          *" $cid "*) if kill -TERM "$pid" 2>/dev/null; then rm -f "$f"; echo "SWEEP stopped $sid"; else keep "$f" "$sid"; fi; continue ;;
        esac ;;
    esac
    rm -f "$f"; echo "SWEEP reused $sid"
  done
fi
find "$HOME/.cache/ctrlops/tmp" -type f -mmin +1440 -exec rm -f {} \; 2>/dev/null
echo "SWEEP done"
```

**Files tab.** Browse inside the container:
- list: `docker exec '<id>' ls -1Ap -- '<path>' 2>&1`
- size: `docker exec '<id>' du -sk -- '<path>'`
- download: `docker cp '<id>:<path>' "$t/"`, optionally gzip-tarred via `docker cp <id>:<path> - | gzip`, then SFTP download
- upload: SFTP to a temp dir, then `docker cp '<local>' '<id>:<dir>/'`
- Results are reported as `CP=ok|fail` with `==ERR … ==END` blocks.

**Recreate / Duplicate / Create Container.** These are large wizards: image source (local images, Docker Hub search, registries), ports, env, volumes, networks, limits, labels and restart policy. They create with:

```
docker create --pull never --label ctrlops.managed=true --label 'ctrlops.id=<id>' --env-file "$d/env" --label-file "$d/labels" <args...> '<image>' <cmd...>
```

followed by `docker network connect …` and `docker start`. A 5 × 1 s health wait follows; on failure the script prints `docker logs --tail 20` and cleans up with `docker rm -f -v`.

Secrets (env values) are passed as stdin secret blocks, never on the command line. Recreate renames the old container to a backup name, creates the new one, and rolls back on failure (`ROLLBACK=…` lines). This is out of scope for a monitoring v1 but noted for completeness.

---

### 4.10 Logs (Docker "Log Streams" tab and workspace Logs tab)

**Layout.**
- Left: container picker with search ("Search containers…"), grouped by stack. Empty states: "Select a container to see its logs.", "No containers on this server.", "No containers match “q”".
- Right: the shared log viewer (same component and controls as the Logs feature: search, level filters INF/WRN/ERR/DBG, timestamps, wrap, pause/follow, clear, reload, download, copy, fullscreen).
- "Split logs" compares two open containers side by side.

**Options.**
- Tail: 100, 200, 500, 1000, 5000 (default 200).
- Since keys: `all`, `start` (container StartedAt), `10m`, `1h`, `6h`, `24h`, `7d` (sent as `168h`).

**Running container → live stream** over `ssh_open_exec`, the same PTY mechanism as the terminal. The command is:

```
sh -c '<PATH line>umask 077; mkdir -p "$HOME/.cache/ctrlops/streams" 2>/dev/null; { echo "$$ <tag>" > "$HOME/.cache/ctrlops/streams/<dev>-<sid>.pid"; } 2>/dev/null; <SUDO>docker container logs --timestamps --tail <N>[ --since <S>] --follow -- <id> 2>&1'
```

For a stack, the docker part is `docker compose -p '<project>' logs --timestamps --no-color --tail <N>[ --since <S>] --follow`, with tag = project.

The PATH line here is `PATH="$PATH:/usr/local/sbin:/usr/local/bin:/usr/sbin:/sbin:/usr/bin:/bin"; export PATH; `.

**Limits.** At most **6 live streams per tab**. Past the cap, the view falls back to a snapshot with the footer "Live updates are off: 6 live connections are open." and a Follow button.

**Stopped/created container (or cap reached) → snapshot** via `ct` (60 s timeout):

```
<PATH line>
docker container logs --timestamps --tail <N>[ --since <S>] -- '<id>' 2>&1; printf '\nCTRLOPS_RC=%s\n' "$?"
```

The stack variant is `docker compose -p '<project>' logs --timestamps --no-color --tail <N>[ --since <S>] 2>&1; printf '\nCTRLOPS_RC=%s\n' "$?"`. Parse the trailing `\r?\nCTRLOPS_RC=(\d+)\r?\n?$`.

**Older lines (scroll-up pagination):**

```
<PATH line>
docker container logs --timestamps --tail <N> [--since <S>] --until <oldestTimestamp> -- '<id>' 2>&1; printf '\nCTRLOPS_RC=%s\n' "$?"
```

**Reconnect.**
- On reconnect within the same view, `--since` is set to the last seen timestamp to avoid duplicates.
- If the stream is lost, it auto-reopens after 2 s, at most once per 10 s.
- When the container's StartedAt changes (a restart), the stream reopens.

**Download.** Prepare a temp file on the server, then SFTP-download it (50 MB cap, keeping the newest bytes):

```
umask 077
u=${SUDO_USER:-}; h=$HOME
if [ -n "$u" ] && [ "$(id -u)" = 0 ]; then h=$(getent passwd "$u" 2>/dev/null | cut -d: -f6); [ -n "$h" ] || h=$HOME; fi
d="$h/.cache/ctrlops/tmp"
mkdir -p "$d" 2>/dev/null && [ -w "$d" ] || { echo "DL_PATH="; echo "DL_SIZE=0"; echo "DL_TRUNCATED=0"; echo "DL_RC=125"; exit 0; }
f="$d/<fileId>.log"
{ docker container logs --timestamps -- '<id>' 2>&1; echo "$?" > "$f.rc"; } | tail -c 52428801 > "$f"
rc=$(cat "$f.rc" 2>/dev/null); rm -f "$f.rc"; case "$rc" in ""|*[!0-9]*) rc=1 ;; esac
s=$(wc -c < "$f" 2>/dev/null | tr -d ' '); s=${s:-0}; t=0
if [ "$s" -gt 52428800 ]; then t=1; tail -n +2 "$f" > "$f.2" && mv "$f.2" "$f"; s=$(wc -c < "$f" | tr -d ' '); fi
if [ -n "$u" ] && [ "$(id -u)" = 0 ]; then chown "$u" "$h/.cache" "$h/.cache/ctrlops" "$d" "$f" 2>/dev/null; fi
echo "DL_PATH=$f"
echo "DL_SIZE=$s"
echo "DL_TRUNCATED=$t"
echo "DL_RC=$rc"
```

The script is preceded by a PATH export line. The stack variant uses `docker compose -p '<p>' logs --timestamps --no-color`. The file is then fetched with `sftp_download`.

**Footer states.**

| State | Footer |
|---|---|
| live | "streaming — following new output" |
| stopped | "Container stopped · exit N · X ago" |
| created | "Container not started" |
| paused | "Container paused" |
| lost | "Connection lost" |
| opening | "The log stream opens." |
| ended | "The log stream ended." with Reload |
| notFollowing | "Not following" with Follow |
| stack stopped | "Stack is not running · showing last lines" |

**Panels.**
- "Logging is off for this container." / "Docker keeps no logs for it." (log driver none)
- "Docker cannot read the logs of the X driver." (rc≠0 and `/does not support reading|logging driver.*(not|cannot).*read/i`)
- "This container is not on the server now." (`No such container`)
- "Type the sudo password to see live logs."
- "The sudo password is not correct."
- OTP: "CtrlOps cannot answer this sudo prompt. Use NOPASSWD sudo or the docker group for live logs."
- "CtrlOps cannot open the log stream."
- Stacks without compose: "The Compose plugin is not installed. CtrlOps cannot show the stack logs."

---

### 4.11 Dashboard sub-tab

**Engine line:** `Running · <version> · uptime <u>`.

**Attention list** ("Needs attention" chip):
- "N unhealthy containers"
- "N containers in a restart loop"
- "N containers stopped with an error" (exited with a non-zero code in the last 24 h; "killed (137)" style)
- "The Docker disk is P% full." / "X free on <mount>."
- Each item has "Show" and "Set an alert" (links to the Alerts feature).

**Container fleet.** A donut of running / paused / restarting / stopped, labelled "N running of M".

**Host tiles** (from the HOST block of the containers poll):
- CPU: % and "N cores · L load".
- Memory: used / total.
- Disk: Docker data dir disk used/total. Tooltips: "Disk of the Docker data folder <dir>, mounted on <mount>." / "Disk of the image store …" / "CtrlOps could not read the Docker data folder. This is the disk of /."
- Uptime: "since <date>".

**Storage card** — Images ("X on disk"), Volumes ("X allocated") and Build cache, each with "reclaimable".
- Script, run with `readAs` every **60 s** (checked every 5 s, paused while hidden, 15 s backoff after a failure, 25 s call timeout):
  ```
  export PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/sbin:/usr/bin:/bin:$PATH"
  T=""; command -v timeout >/dev/null 2>&1 && T="timeout 15"
  engine=active
  <ea[initKey]>
  echo '---CTRLOPS:ENGINE---'
  echo "$engine"
  if [ "$engine" != active ]; then echo '---CTRLOPS:END---'; exit 0; fi
  echo '---CTRLOPS:DF---'
  $T docker system df --format '{{json .}}' 2>&1
  echo "rc=$?"
  echo '---CTRLOPS:END---'
  ```
- Parse: each JSON row's `Type` (`Images`, `Containers`, `Local Volumes`, `Build Cache`) maps to `{count: TotalCount, active: Active, sizeBytes: Size, reclaimableBytes: Reclaimable with " (NN%)" stripped}`.
- rc≠0 with `/disk usage operation is already running/i` counts as "busy"; retry later.
- Failure text: "Could not read the disk use." / "CtrlOps could not read the disk use of Docker from this server."

**Quick Actions** ("Common Docker Engine operations for <server>."):

| Action | Description |
|---|---|
| Create Container | Run a new container from an image with ports, env and volumes. |
| Pull Image | Download an image from a registry to this host. |
| Restart Docker Engine | Restart the daemon. Running containers with restart policies come back up. |
| Compose Up | Bring up the full stack defined in docker-compose.yml. A picker lists stopped stacks; "Every stack runs." / "No compose stacks on this server." |
| Prune System | Remove stopped containers, unused networks and dangling images. |
| Prune Volumes | Delete volumes not referenced by any container to reclaim disk. |

---

### 4.12 Images / Volumes / Networks lists

**Script** (`readAs`, 25 s timeout). Each part is re-read when older than **30 s**, checked every 3 s, paused while hidden, and forced after a create or delete. Only the requested parts are included; `info` is used by the create dialogs.

```
export PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/sbin:/usr/bin:/bin:$PATH"
T=""; command -v timeout >/dev/null 2>&1 && T="timeout 15"
engine=active
<ea[initKey]>
echo '---CTRLOPS:ENGINE---'
echo "$engine"
if [ "$engine" != active ]; then echo '---CTRLOPS:END---'; exit 0; fi
echo '---CTRLOPS:IMAGES---'
{ $T docker images --no-trunc --format '{{json .}}' && $T docker images --no-trunc --filter dangling=true --format '{{json .}}'; } 2>&1
echo "rc=$?"
echo '---CTRLOPS:NETWORKS---'
$T docker network ls --no-trunc --format '{{json .}}' 2>&1
echo "rc=$?"
echo '---CTRLOPS:NETINSPECT---'
nids=$($T docker network ls -q --no-trunc 2>/dev/null); if [ -n "$nids" ]; then $T docker network inspect $nids --format '{"id":{{json .Id}},"name":{{json .Name}},"ipam":{{json .IPAM.Config}},"internal":{{json .Internal}},"attachable":{{json .Attachable}},"ipv6":{{json .EnableIPv6}},"labels":{{json .Labels}}}' 2>&1; echo "rc=$?"; else echo "rc=0"; fi
echo '---CTRLOPS:VOLUMES---'
$T docker volume ls --format '{"name":{{json .Name}},"driver":{{json .Driver}},"scope":{{json .Scope}},"mountpoint":{{json .Mountpoint}},"project":{{json (.Label "com.docker.compose.project")}},"stack":{{json (.Label "com.docker.stack.namespace")}},"labels":{{json .Labels}}}' 2>&1
echo "rc=$?"
echo '---CTRLOPS:SWARMVOL---'
if [ "$($T docker info --format '{{.Swarm.ControlAvailable}}' 2>/dev/null)" = true ]; then sids=$($T docker service ls -q 2>/dev/null); [ -z "$sids" ] || $T docker service inspect $sids --format '{{$s := .Spec.Name}}{{range .Spec.TaskTemplate.ContainerSpec.Mounts}}{{$s}}|{{.Source}}{{"\n"}}{{end}}' 2>/dev/null; fi
echo '---CTRLOPS:INFO---'
$T docker info --format '{{.NCPU}}|{{.MemTotal}}' 2>/dev/null
echo '---CTRLOPS:END---'
```

Part order is always images, networks, volumes, info.

**Images parse.**
- Each JSON row gives `repository` and `tag` (`<none>` → null) and `ID`.
- `key` is `repo:tag`, else `repo@id`, else `id`. Rows are deduplicated by key.
- Fields: `shortId` = id without `sha256:`, first 12 chars; `ref` = `repo:tag` or id; `untagged` (no repo and no tag); `digestOnly` (repo, no tag); `size` (Docker's text); `createdAt`; `createdSince`.
- **In use:** a container exists whose `imageId` (from inspect) equals the image ID. Tooltip "Used by X." / "Container X uses this image."

**Images UI.**
- Line "N images · X on disk" (X from system df).
- Chips: All, In use, Unused, Untagged.
- Columns: repository, tag, image id, size, created, in use, actions.
- Actions: Run (opens Create Container prefilled), Delete, Copy ID.
- Header: "Create Image" (build wizard), "Pull Image", "Remove unused", "Refresh".
- Empty: "This server has no images." / "Create a container. CtrlOps pulls its image."

**Image delete script** (`readAs`). `mode` is `delete`, or `untag` with refs.

```
export PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/sbin:/usr/bin:/bin:$PATH"
T=""; command -v timeout >/dev/null 2>&1 && T="timeout 60"
one() { printf '%s' "$1" | tr '\n' ' ' | cut -c1-300; }
res() { echo "RESULT $1 $(one "$2")"; }
gone() { case "$1" in *"No such"*|*"no such"*|*"not found"*) return 0 ;; esac; return 1; }
IMG='sha256:<64hex>'
have=$($T docker image inspect -f '{{.Id}}' -- "$IMG" 2>&1) || { gone "$have" && res gone "" || res fail "$have"; exit 0; }
ids=$($T docker container ls -aq --no-trunc 2>/dev/null)
use=""; [ -z "$ids" ] || use=$($T docker container inspect $ids --format '{{.Image}}|{{.Config.Image}}|{{.Name}}' 2>/dev/null)
NORM='function norm(v,  k){k=v; sub(/.*\//,"",k); return (k ~ /[:@]/ || v ~ /^sha256:/) ? v : v ":latest"} {x=norm($2); r=norm(r)}'
# delete mode:
hit=$(printf '%s\n' "$use" | awk -F'|' -v a="$IMG" '$1==a {n=$3; sub(/^\//,"",n); print n}' | head -n 3 | tr '\n' ' '); [ -n "$hit" ] && { res inuse "$hit"; exit 0; }
# untag mode instead:
for r in '<ref1>' '<ref2>'; do hit=$(printf '%s\n' "$use" | awk -F'|' -v r="$r" "$NORM"' x==r {n=$3; sub(/^\//,"",n); print n}' | head -n 3 | tr '\n' ' '); [ -n "$hit" ] && { res inuse "$hit"; exit 0; }; done
out=$($T docker rmi -- "$IMG" 2>&1); rc=$?                       # or: docker rmi -- '<ref1>' '<ref2>'
if [ $rc -ne 0 ] && printf '%s' "$out" | grep -qi "referenced in multiple repositories"; then out=""; rc=0; for d in $($T docker image inspect -f '{{range .RepoDigests}}{{.}} {{end}}' -- "$IMG" 2>/dev/null); do o=$($T docker rmi -- "$d" 2>&1) || { out="$o"; rc=1; break; }; done; fi   # delete-by-id only
[ $rc -eq 0 ] && res ok "" || { gone "$out" && res gone "" || res fail "$out"; }
```

- Parse the last `RESULT <status> <text>` line: `ok`, `gone`, `inuse`, `fail`, or `none` if no RESULT line.
- Dialogs: "Delete image" — "Delete repo:tag? You must pull or build the image again to use it." / "Delete the untagged image X? You cannot pull it again." / "Delete repo@digest? …".
- "Remove tag" — "Remove the tag X?" — "The image stays with its other tags: …" with the checkbox "Also remove the other N tags and the image".
- Results: "Image X deleted", "Tag X removed", "The image is not on the server now.", "A container uses this image now.", "Could not delete the image."

**Pull Image.**
- Dialog with registry tabs (Docker Hub with search, popular images and own repos when signed in; GHCR; GitLab; Gitea; ECR; Azure; Google; Quay; custom host), Repository and Tag. Login runs `docker login` against the registry, with credentials passed as stdin secrets.
- The pull runs as a background job (kind `pull`) with this body:
  ```
  export PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/sbin:/usr/bin:/bin:$PATH"
  ctrlops_home() {
    if [ -n "${SUDO_USER:-}" ] && [ "$(id -u)" = 0 ]; then
      h=$(getent passwd "$SUDO_USER" 2>/dev/null | cut -d: -f6)
      [ -n "$h" ] || h=$(awk -F: -v u="$SUDO_USER" '$1 == u { print $6; exit }' /etc/passwd 2>/dev/null)
    else
      h=${HOME:-}
      [ -n "$h" ] || h=$(getent passwd "$(id -un)" 2>/dev/null | cut -d: -f6)
    fi
    printf '%s' "$h"
  }
  CTRLOPS_HOME=$(ctrlops_home)
  case "$CTRLOPS_HOME" in /?*) export DOCKER_CONFIG="$CTRLOPS_HOME/.docker" ;; *) CTRLOPS_HOME= ;; esac
  export DOCKER_CONTEXT=default
  if [ -n "${SUDO_USER:-}" ] && [ "$(id -u)" = 0 ]; then
    ctrlops_root=$(getent passwd 0 2>/dev/null | cut -d: -f6)
    export BUILDX_CONFIG="${ctrlops_root:-/root}/.docker/buildx"
  fi
  [ -n "${1:-}" ] && [ -d "$1" ] && printf '%s\n' '<ref>' > "$1/ref" 2>/dev/null
  if command -v timeout >/dev/null 2>&1; then T="timeout 21600"; else T=; fi
  $T docker pull -- '<ref>' 2>&1
  rc=$?
  echo "PULL_RC=$rc"
  [ "$rc" -eq 0 ] && docker image inspect --format 'PULLED={{.Id}}|{{.Os}}|{{.Architecture}}|{{with index . "Variant"}}{{.}}{{end}}' -- '<ref>' 2>&1
  exit "$rc"
  ```
- Progress parse:
  - Layer lines `^([0-9a-f]{12}): (.+)$` give per-layer status. A layer counts as done at `Pull complete` or `Already exists`; done/total gives the progress.
  - `PULL_RC=n`.
  - `PULLED=sha256…|os|arch|variant`.
  - `Status: …`.
  - Error lines match `/error|denied|not found|manifest|toomanyrequests|no space|unauthorized|timeout/i`.

**Volumes parse.** `{name, driver, scope, mountpoint, project, stack, anonymous}`. A volume is anonymous when labels include `com.docker.volume.anonymous` or the name is 64 hex chars. **In use** means it appears in any container's `mounts` list.

**Volumes UI.**
- Line "Persistent storage mounted into containers".
- Columns: name, driver, size, in use, mount point, actions.
- Badges: anonymous, "stack P", "Swarm manages this volume."
- Actions: Open in File Manager (local driver only; "You need sudo to open this folder."), Copy name, Copy mount point, Delete.
- Header: Create volume, Refresh.
- Sizes are read on demand ("Read sizes") as a background job (kind `volume-sizes`, lock `volsize`, retried up to 2×):
  ```
  export PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/sbin:/usr/bin:/bin:$PATH"
  TL=""; command -v timeout >/dev/null 2>&1 && TL="timeout 60"
  engine=active
  <ea[initKey]>
  echo '---CTRLOPS:ENGINE---'
  echo "$engine"
  if [ "$engine" != active ]; then echo '---CTRLOPS:END---'; exit 0; fi
  echo '---CTRLOPS:VOLSIZE---'
  out=$($TL docker system df -v --format '{{json .}}' 2>&1); rc=$?
  printf '%s\nrc=%s\n' "$out" "$rc"
  if [ $rc -ne 0 ] && printf '%s' "$out" | grep -qi "conflict\|verbose"; then echo '---CTRLOPS:VOLTABLE---'; $TL docker system df -v 2>&1; echo "rc=$?"; fi
  echo '---CTRLOPS:END---'
  ```
- Parse:
  - JSON: the first object's `Volumes[]` gives `Name → Size`.
  - Table fallback: start after the header `^VOLUME NAME\s+LINKS\s+SIZE`, split rows on 2+ spaces, take column 3, and stop at a blank line.
- Empty: "This server has no volumes." / "Docker makes a volume when a container needs one."

**Volume delete.** Confirmation "Delete volume X?" — "You lose the data in the volume. You cannot undo this." Requires typing the name. For compose volumes: "Stack P makes a new empty volume on its next deploy."

```
export PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/sbin:/usr/bin:/bin:$PATH"
T=""; command -v timeout >/dev/null 2>&1 && T="timeout 60"
one() { printf '%s' "$1" | tr '\n' ' ' | cut -c1-300; }
gone() { case "$1" in *"No such"*|*"no such"*|*"not found"*) return 0 ;; esac; return 1; }
vb_alive() {
  case "$1" in ''|*[!0-9]*) return 1 ;; esac
  kill -0 "$1" 2>/dev/null && return 0
  case "$(kill -0 "$1" 2>&1)" in *ermit*) return 0 ;; esac
  [ -d "/proc/$1" ]
}
vol_backup_busy() {
  vb_b=$(cat /proc/sys/kernel/random/boot_id 2>/dev/null) || vb_b=; [ -n "$vb_b" ] || vb_b=none
  vb_r=1
  for R in "${HOME:-/nonexistent}/.local/share/ctrlops/backups" /var/lib/ctrlops/backups; do
    L="$R/locks"; F="$L/$1"
    [ -d "$L" ] || continue
    [ -x "$L" ] || { vb_r=2; continue; }
    if [ -d "$F.d" ]; then
      if [ ! -x "$F.d" ] || { [ -e "$F.d/owner" ] && [ ! -r "$F.d/owner" ]; }; then vb_r=2
      else
        vb_p=; vb_o=; read -r vb_p vb_o < "$F.d/owner" 2>/dev/null
        if [ -z "$vb_p" ]; then [ -n "$(find "$F.d" -maxdepth 0 -mmin -1 2>/dev/null)" ] && return 0
        elif [ "$vb_o" = "$vb_b" ] && vb_alive "$vb_p"; then return 0; fi
      fi
    fi
    [ -f "$F" ] || continue
    if command -v flock >/dev/null 2>&1 && [ -r "$F" ]; then
      flock -n "$F" true 2>/dev/null || return 0
    else
      vb_i=$(ls -i "$F" 2>/dev/null | awk '{ print $1 }')
      if [ -n "$vb_i" ] && [ -r /proc/locks ]; then
        grep -Eq "[0-9a-f]+:[0-9a-f]+:$vb_i( |$)" /proc/locks && return 0
      else vb_r=2; fi
    fi
  done
  return $vb_r
}
vol_rm() {
  have=$($T docker volume inspect -- "$1" 2>&1 >/dev/null) || { gone "$have" && echo "gone" || echo "fail $(one "$have")"; return 0; }
  hit=$($T docker ps -a --filter "volume=$1" --format '{{.Names}}' 2>/dev/null | head -n 3 | tr '\n' ' ')
  [ -n "$hit" ] && { echo "inuse $(one "$hit")"; return 0; }
  vol_backup_busy "$2"; case $? in 0) echo "busy backup"; return 0 ;; 2) echo "busy unchecked"; return 0 ;; esac
  out=$($T docker volume rm -- "$1" 2>&1) && echo "ok" || { gone "$out" && echo "gone" || echo "fail $(one "$out")"; }
}
echo "RESULT $(vol_rm '<name>' 'vol-<hash(name)>')"
```

- `vol-<hash>` is the backup-lock name; the hash is a slug of the name.
- The volume name must match `^[a-zA-Z0-9][a-zA-Z0-9_.-]{0,254}$`.
- Messages:
  - "Volume X deleted"
  - "This volume is not on the server now."
  - "A container uses this volume now."
  - "A backup or a restore of X runs now. Try again when it ends."
  - "Could not check whether a backup or a restore of X runs: this login cannot read the backup locks. Delete it as root or with sudo."
  - "Could not delete the volume."

**Create volume:**

```
export PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/sbin:/usr/bin:/bin:$PATH"
V='<name>'
docker volume inspect -- "$V" >/dev/null 2>&1 && { echo "RESULT exists"; exit 0; }
out=$(docker volume create [--driver '<drv>'] [--opt '<k=v>' ...] [--label '<k=v>' ...] --label ctrlops.managed=true -- "$V" 2>&1) && echo "RESULT ok" || echo "RESULT fail $(printf '%s' "$out" | tr '\n' ' ' | cut -c1-300)"
```

- Name regex: `^[a-zA-Z0-9][a-zA-Z0-9_.-]+$`.
- Available drivers come from `docker info --format '{{json .Plugins.Volume}}' 2>/dev/null`.

**Networks parse.**
- Each `network ls` row is merged with the inspect row by Id or name.
- Fields: `subnet` (first IPv4 IPAM subnet), `hasIpv6`, `internal`, `attachable`, `project` (label `com.docker.compose.project`), `managed` (label `ctrlops.managed=true`), `driver`, `scope`.
- Container count comes from the PS `networks` lists.
- System networks: `bridge`, `host`, `none`, `ingress`, and `docker_gwbridge` when swarm is on. They show "Docker needs this network." / "Swarm uses this network." and cannot be deleted.

**Networks UI.**
- Line "All networks on this engine".
- Columns: name, driver, scope, subnet, containers, actions.
- Badges: system, internal, +IPv6, "stack P".
- Empty: "Docker shows no networks. Docker always has the bridge, host and none networks." / "Select Retry to read the networks again."

**Network delete.** Confirmation "Delete network X?"; for compose networks: "Compose makes this network again on the next deploy of P."

```
export PATH=...; T=...timeout 60; one(); res(); gone()   # same prologue as image delete
N='<id or name>'
have=$($T docker network inspect -- "$N" 2>&1 >/dev/null) || { gone "$have" && res gone "" || res fail "$have"; exit 0; }
hit=$($T docker ps -a --filter "network=$N" --format '{{.Names}}' 2>/dev/null | head -n 3 | tr '\n' ' ')
[ -n "$hit" ] && { res inuse "$hit"; exit 0; }
out=$($T docker network rm -- "$N" 2>&1) && res ok "" || { gone "$out" && res gone "" || res fail "$out"; }
```

**Create network:**

```
export PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/sbin:/usr/bin:/bin:$PATH"
docker network create --driver <bridge|overlay|macvlan|ipvlan> [--attachable(overlay)] [-o parent='<if>'(mac/ipvlan)] [-o ipvlan_mode='<m>'] [--subnet '<cidr>' [--gateway '<ip>'] [--ip-range '<cidr>']] [--internal] [--ipv6 [--subnet '<v6cidr>']] [--label '<k=v>'...] --label ctrlops.managed=true -- '<name>' 2>&1
echo "NET_RC=$?"
```

**Shared list states.**
- Search placeholder "Search images/volumes/networks…".
- No-match: "No X match “q”." / "No X match this filter." with Clear search / Clear filters.
- Failure: "Could not read the X." / "CtrlOps did not get the list from the server. The details below show the cause." plus an old-data age line "The list shows the data from N s ago."

---

### 4.13 Prune (Prune System / Prune Volumes / Remove unused images / Remove unused networks)

**Step 1 — preview** (`readAs`). The script's `T` is `timeout 20` and `TL` is `timeout 60`.

```
export PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/sbin:/usr/bin:/bin:$PATH"
T=""; TL=""; command -v timeout >/dev/null 2>&1 && { T="timeout 20"; TL="timeout 60"; }
engine=active
<ea[initKey]>
echo '---CTRLOPS:ENGINE---'
echo "$engine"
if [ "$engine" != active ]; then echo '---CTRLOPS:END---'; exit 0; fi
echo '---CTRLOPS:USE---'
ids=$($T docker container ls -aq 2>/dev/null); [ -z "$ids" ] || $T docker container inspect $ids --format '{"name":{{json .Name}},"state":{{json .State.Status}},"image":{{json .Image}},"project":{{json (index .Config.Labels "com.docker.compose.project")}},"networks":{{json .NetworkSettings.Networks}}}' 2>&1
echo "rc=$?"
# kind=system:
echo '---CTRLOPS:STOPPED---'
$T docker ps -a --no-trunc --size --filter status=exited --filter status=created --filter status=dead --format '{"id":{{json .ID}},"name":{{json .Names}},"state":{{json .State}},"size":{{json .Size}},"project":{{json (.Label "com.docker.compose.project")}},"oneOff":{{json (.Label "com.docker.compose.oneoff")}},"swarmService":{{json (.Label "com.docker.swarm.service.name")}}}' 2>&1
echo "rc=$?"
echo '---CTRLOPS:NET---'
$T docker network ls --no-trunc --filter dangling=true --format '{"id":{{json .ID}},"name":{{json .Name}},"driver":{{json .Driver}}}' 2>&1
echo "rc=$?"
echo '---CTRLOPS:SWARMNET---'
$T docker network ls -q --filter scope=swarm 2>&1
echo "rc=$?"
echo '---CTRLOPS:IMG---'
$T docker images --no-trunc --filter dangling=true --format '{"id":{{json .ID}},"repository":{{json .Repository}},"tag":{{json .Tag}},"size":{{json .Size}},"created":{{json .CreatedSince}}}' 2>&1
echo "rc=$?"
# kind=volumes: VOL (docker volume ls --filter dangling=true --format '{"name":…,"driver":…,"project":…,"labels":…}'), SWARMVOL, VOLSIZE ($TL docker system df -v --format '{{json .}}')
# kind=images:  IMGALL ({ docker images --no-trunc --format <fmt> && docker images --no-trunc --filter dangling=true --format <fmt>; })
# kind=networks: NET + SWARMNET
echo '---CTRLOPS:DF---'
$T docker system df --format '{{json .}}' 2>&1
echo "rc=$?"
echo '---CTRLOPS:END---'
```

**Groups shown** (each a checkbox with "N items · about X"):
- Stopped containers.
- Unused networks.
- Untagged images.
- Images with a digest only — "A compose file can name an image by its digest."
- Unused tagged images — "You must pull these images again to use them."
- Stopped stacks — "These stacks do not run. Keep them if you want to start them again."
- Build cache — "Later builds can take more time."

Items are kept, with a reason, when in use, a base image ("Other images use it as a base."), or under backup.

**Confirmation.** Type `prune` ("Type prune to confirm."). For volumes, type `delete N`. If the items changed since the preview: "The items changed. Check the list, then type the text again."

**Step 2 — run** as a background job (kind `prune-run`, lock `prune`). The body:

```
export PATH=...
T=""; command -v timeout >/dev/null 2>&1 && T="timeout 30"
LOCKS=<locks path>
JOBS=<jobs path>
engine=active
<ea[initKey]>
[ "$engine" = active ] || { echo "STEP engine inactive"; exit 3; }
one() { printf '%s' "$1" | tr '\n' ' ' | cut -c1-200; }
res() { echo "RESULT $1 $2 $3 $(one "$4")"; }
gone() { case "$1" in *"No such"*|*"not found"*) return 0 ;; esac; return 1; }
rm_container() {
  st=$($T docker container inspect -f '{{.State.Status}}' "$1" 2>&1) || { gone "$st" && res container "$1" gone || res container "$1" fail "$st"; return; }
  case "$st" in running|paused|restarting) res container "$1" changed "$st"; return ;; esac
  out=$($T docker rm "$1" 2>&1) && res container "$1" ok || { gone "$out" && res container "$1" gone || res container "$1" kept "$out"; }
}
rm_network() {
  $T docker network inspect "$1" >/dev/null 2>&1 || { res network "$1" gone; return; }
  u=$($T docker ps -aq --filter "network=$1" 2>/dev/null | head -n 1)
  [ -n "$u" ] && { res network "$1" kept "in use"; return; }
  out=$($T docker network rm "$1" 2>&1) && res network "$1" ok || { gone "$out" && res network "$1" gone || res network "$1" kept "$out"; }
}
img_used() {
  ids=$($T docker container ls -aq --no-trunc 2>/dev/null); [ -z "$ids" ] && return 1
  $T docker container inspect $ids --format '{{.Image}}' 2>/dev/null | grep -qx "$1"
}
base() { case "$1" in *"dependent child images"*) echo base ;; *) printf '%s' "$1" ;; esac; }
rm_image() {
  tags=$($T docker image inspect -f '{{len .RepoTags}}' "$1" 2>&1) || { gone "$tags" && res image "$1" gone || res image "$1" fail "$tags"; return; }
  [ "$tags" != 0 ] && { res image "$1" changed "tagged"; return; }
  img_used "$1" && { res image "$1" kept "in use"; return; }
  out=$($T docker rmi "$1" 2>&1) && res image "$1" ok || { gone "$out" && res image "$1" gone || res image "$1" kept "$(base "$out")"; }
}
rm_image_refs() {
  id=$1; shift
  have=$($T docker image inspect -f '{{.Id}}' "$id" 2>&1) || { gone "$have" && res image "$id" gone || res image "$id" fail "$have"; return; }
  for r in "$@"; do
    now=$($T docker image inspect -f '{{.Id}}' -- "$r" 2>/dev/null)
    [ "$now" = "$id" ] || { res image "$id" changed "tag moved"; return; }
  done
  img_used "$id" && { res image "$id" kept "in use"; return; }
  out=$($T docker rmi -- "$@" 2>&1) && res image "$id" ok || { gone "$out" && res image "$id" gone || res image "$id" kept "$(base "$out")"; }
}
rm_volume() {
  $T docker volume inspect "$1" >/dev/null 2>&1 || { res volume "$1" gone; return; }
  u=$($T docker ps -aq --filter "volume=$1" 2>/dev/null | head -n 1)
  [ -n "$u" ] && { res volume "$1" kept "in use"; return; }
  if [ -n "${2:-}" ]; then vol_backup_busy "$2"; case $? in 0) res volume "$1" kept backup; return ;; 2) res volume "$1" kept unchecked; return ;; esac; fi
  out=$($T docker volume rm -- "$1" 2>&1) && res volume "$1" ok || { gone "$out" && res volume "$1" gone || res volume "$1" kept "$out"; }
}
[vb_alive + vol_backup_busy helpers if volumes]
echo '---CTRLOPS:DFBEFORE---'
$T docker system df --format '{{json .}}' 2>&1; echo "rc=$?"
echo '---CTRLOPS:LOG---'
[if build cache: busy() + wait loop below]
echo "STEP removing <count>"
rm_container '<id>'            # one line per planned item, in order containers, networks, image refs, images, volumes
rm_network '<id>'
rm_image_refs '<id>' '<ref>'...
rm_image '<id>'
rm_volume '<name>' 'vol-<hash>'
[build cache:] out=$(docker builder prune --all --force 2>&1); rc=$?; t=$(printf '%s\n' "$out" | sed -n 's/^Total:[[:space:]]*//p' | tail -n 1); [ "$rc" = 0 ] && res buildcache all ok "$t" || res buildcache all fail "$out"
echo '---CTRLOPS:DFAFTER---'
$T docker system df --format '{{json .}}' 2>&1; echo "rc=$?"
echo '---CTRLOPS:LOG---'
echo "STEP done"
```

**Build-cache wait.** It waits while a pull or build runs, checking every 10 s. After 300 s it prints `STEP waitlong`; after 1800 s it cancels. The user can press "Run now", which writes the job signal file `go`.

```
busy() {
  ps -eo args= 2>/dev/null | awk '
  { n = split($0, a, " "); b = a[1]; sub(/.*\//, "", b)
    if (b == "docker-buildx") { print "build"; exit }
    if (b == "docker-compose") { for (j = 2; j <= n; j++) if (a[j] ~ /^(up|pull|build|create|run)$/) { print "compose"; exit }; next }
    if (b != "docker") next
    for (i = 2; i <= n; i++) { if (a[i] !~ /^-/) break; if (a[i] ~ /^(-H|--host|--context|-c|--config|-l|--log-level)$/) i++ }
    c = a[i]; d = a[i + 1]
    if (c ~ /^(pull|push|build|load|import|commit)$/) { print c; exit }
    if (c == "image" && d ~ /^(pull|push|build|load|import)$/) { print d; exit }
    if ((c == "buildx" || c == "builder") && d ~ /^(build|bake)$/) { print "build"; exit }
    if (c == "compose") { for (j = i + 1; j <= n; j++) if (a[j] ~ /^(up|pull|build|create|run)$/) { print "compose"; exit } }
    if (c == "system" && d == "dial-stdio") { print "remote"; exit }
  }'
  for l in "$LOCKS"/*; do
    [ -f "$l" ] || continue
    case "$l" in */prune) continue ;; esac
    jid=$(sed -n 's/^jobId=//p' "$l" 2>/dev/null)
    [ -n "$jid" ] && [ ! -f "$JOBS/$jid/done" ] && [ -d "$JOBS/$jid" ] && { echo ctrlops; return; }
  done
}
waited=0; long=0
while :; do
  [ -f "$1/go" ] && { echo "STEP runnow $waited"; break; }
  b=$(busy)
  [ -z "$b" ] && break
  echo "STEP waiting $b $waited"
  [ ! -d /proc/1 ] && [ "$long" = 0 ] && echo "STEP hiddenprocs"
  [ "$waited" -ge 300 ] && [ "$long" = 0 ] && { long=1; echo "STEP waitlong"; }
  [ "$waited" -ge 1800 ] && { echo "STEP cancelled noanswer"; exit 4; }
  sleep 10; waited=$((waited + 10))
done
```

**Parsing.** Lines `^RESULT (\S+) (\S+) (ok|kept|changed|gone|fail)\s?(.*)$` (kind ∈ container, network, image, volume, buildcache) and `^STEP (\S+)\s*(.*)$`. Freed space = DFBEFORE − DFAFTER, summing the sizes of images, containers and volumes.

**UI text.**
- While waiting: "CtrlOps waits until Docker is idle." / "A pull or a build runs on this server." / "CtrlOps cannot see the programs of other users."
- Buttons: Run now, Cancel, Run in background.
- Done: "Removed N items. About X freed." with "Kept: <item> — <reason>" lines.
- Toasts: "Prune finished. About X freed." / "Prune finished. Docker kept N items." / "The prune stopped. CtrlOps removed N items before the stop."

---

### 4.14 Compose stacks (summary)

**Grouping.** Stacks are derived from the containers poll by the `com.docker.compose.project` label. Fields: `workingDir`, `configFiles` (comma list) and `envFile`.

**Stack detail tabs:** Overview, Compose File, Deployment, Logs.
- Overview: project, config file, env file, services, network, volumes, last deploy, git.
- Containers table: service, address, status, usage.

**Actions.**
- Compose Up, Compose Down (stop), Restart, Delete Stack — see the scripts in 4.8.
- Rename, Duplicate.
- Edit compose file and "Save & redeploy".
- "Pull & redeploy".
- Redeploy a past version (Deployment history).

**Stack jobs.** These run as background jobs. The body prologue:

```
set -u
J=$1; ID=${J##*/}
C=; trap 'C=1' TERM INT HUP
<ctrlops_home / DOCKER_CONFIG block (see Pull)>
if [ -n "${SUDO_USER:-}" ] && [ "$(id -u)" = 0 ] && [ -n "${DOCKER_CONFIG:-}" ] && [ ! -e "$DOCKER_CONFIG" ]; then mkdir -m 700 "$DOCKER_CONFIG" 2>/dev/null && chown -h "$SUDO_USER" "$DOCKER_CONFIG" 2>/dev/null || :; fi
export PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/sbin:/usr/bin:/bin:$PATH"
unset COMPOSE_FILE COMPOSE_PROJECT_NAME COMPOSE_PROFILES COMPOSE_ENV_FILES
cd / 2>/dev/null
if [ -n "${DOCKER_CONFIG:-}" ]; then dc() { env -i PATH="$PATH" HOME="$HOME" DOCKER_CONFIG="$DOCKER_CONFIG" ${BUILDX_CONFIG:+BUILDX_CONFIG="$BUILDX_CONFIG"} DOCKER_CONTEXT=default docker compose "$@"; }
else dc() { env -i PATH="$PATH" HOME="$HOME" DOCKER_CONTEXT=default docker compose "$@"; }; fi
P='<project>'; WD='<workingDir>'; ACT='<action>'; NOTE='<note>'; BY='<user>'; GIT='<branch@sha>'; H="$WD/.ctrlops"
printf '%s\n' "$P" > "$J/ref"
start=$(date +%s); rc=0; at=start; bad=
step() { at=$1; echo "==> STEP $1"; }
```

The prologue also defines `mkdir_own`, `record` and `check`.

**Up / pull & redeploy.** `<ARGS>` is `-p '<p>' --project-directory '<wd>' -f '<file>'... [--env-file '<env>']`.

```
[pull:] step pull; dc <ARGS> pull || rc=$?
if [ "$rc" = 0 ] && [ -z "$C" ]; then step start; dc <ARGS> up -d [--remove-orphans] [--build] || rc=$?; fi
if [ "$rc" = 0 ] && [ -z "$C" ]; then check; fi
```

**`check()`.** Sleeps 5 s, then inspects every project container and reports services that are restarting, exited non-zero or unhealthy:

```
STACKINFO checked=<n> restarts=<a,b> stopped=<c> unhealthy=<d>
```

**`record()`.** Appends a JSON line to `<WD>/.ctrlops/deploys.jsonl` and keeps the last 50. Fields: `v`, `id`, `action`, `start`, `end`, `outcome`, `step`, `note`, `by`, `git`, `sha`, `images[{service, ref, image, digest}]`. It also snapshots the compose files on success, keeping the last 10.

**End of every stack job:**

```
if [ -n "${C:-}" ]; then rc=143; out=cancelled; elif [ "$rc" = 0 ]; then out=success; else out=failed; fi
if [ "$out" = failed ] && [ "$at" = pull ]; then NOTE="pull failed"; fi
fs=$at; step record; record "$out" "$fs"
printf 'STACKRESULT rc=%s step=%s bad=%s\n' "$rc" "$fs" "${bad#,}"
exit "$rc"
```

**Compose file validation:**

```
out=$(dc <ARGS> config --quiet 2>&1); rc=$?
if [ "$rc" = 0 ]; then echo CHECK=ok; else echo CHECK=fail; fi
echo "==ERR"; printf '%s\n' "$out" | tail -c 4000; echo "==END"
```

Optionally followed by `dc <ARGS> config --format json | head -c 2097153` between `==JSON` and `==JEND`.

**Live stack jobs.** Listed in each containers poll (`STACKJOBS` section, job prefix `st-`). They show as a chip "Deploy N/5 · <step>" with Show log, Cancel and "Still running · N min".

**Off reasons** (disable actions):
- swarm: "Docker swarm manages this stack. CtrlOps shows it read-only."
- no compose: "The Compose plugin is not installed."
- no readable files: "CtrlOps cannot read the compose file of this stack."
- snap: "Snap Docker can read files only in your home folder."
- two folders share the project name: "Only Compose Down, Restart and Delete Stack can run on this stack."
- busy, deploying, reading.

---

### 4.15 Other Docker sub-features (brief; likely out of v1 scope)

- **Domains tab.** Reverse proxy management: a Traefik or nginx container named via `$PXN`, label `ctrlops.proxy=…`, `--network host`, plus certbot (`docker run --rm -v $LE:/etc/letsencrypt … renew -q`). Port 80/443 probes use `ss -ltnp` / `netstat` / `/proc/net/tcp`, and the files live in `/var/lib/ctrlops/domains`. It shows hostnames with certificate status.
- **Create Database / templates / app catalog.** One-click app templates (images with tags like `monitoring`, `dashboard`…). Skip.
- **Build image from a git repo** (`docker build` via buildx in a job) and **registry logins** (Docker Hub, GHCR, ECR with token renewal, etc.).
- **Swarm** init/join (`docker swarm init --advertise-addr`, `docker swarm join-token worker -q`, `docker swarm join --token … host:2377`). Swarm-managed items are read-only.
- **Analytics** events (`DOCKER.TAB_OPEN`, `INSTALL_ACTION`, `ENGINE_ACTION`, `RESOURCE_ACTION`…) are not needed.

---

### 4.16 Timers and constants (cheat sheet)

| What | Value |
|---|---|
| Detect timeout | 45 s; per-command `timeout 10` |
| Starting re-detect | every 2 s, max 30× (60 s) |
| Containers poll tick | 5 s (plain) / 10 s (sudo); backoff ×2^fails up to 40 s; script `timeout 8`; call timeout 40 s; hard race 45 s |
| Inspect (detail) refresh | 30 s, or ≤10 s after the list changes |
| Workspace inspect refresh | 30 s or on state change |
| Restart-loop window | 10 min; ≥3 restarts; or running with ≥3 restarts and started <60 s ago |
| system df (storage) | every 60 s (5 s check); 15 s backoff; script `timeout 15`; call 25 s |
| Images/networks/volumes lists | each part every 30 s (3 s check); script `timeout 15`; call 25 s |
| Volume sizes | on demand; job; `timeout 60` |
| Container action | inline if budget ≤60 s (timeout min(budget,80) s), else job |
| Job launch / follow | 30 s / every 2 s (actions) or 1 s (install); follow call 20 s; cap 15 min; 5 failed follows = lost |
| Install | long-run notice after 30 min; cancel blocked from phase 4 |
| Engine start/restart | 150 s; impact read 20 s |
| Pull | job; `timeout 21600` |
| Live log streams | max 6 per tab; reopen after loss 2 s, at most once per 10 s |
| Log download | 50 MB cap (newest kept) |
| All polls | paused while the window is hidden |

## 5. OS Updates

Source: `index-BJqsKLYo.js` (the whole tab, ~12k lines), plus shared helpers in `serverOs-CkSc3Cr7.js` (OS/pkg/sudo detection, `pkg_busy`), `os-CdPB6KHl.js` (apt env prefix), `useSudoPassword-Cx790_OL.js` (sudo password), and `index-CdPzdaog.js` (script runner `Go`, background-job framework, reboot watch, sidebar "running" indicator, localStorage job stores).

Tab: sidebar key `os-updates`, label "OS Updates", icon ShieldCheck, route `/instance/:id/os-updates`, badge "new". Available to all roles that can see the instance.

### 5.0 Conventions used below

- **Scripts are shown as the effective shell text**: JS escapes are resolved (`\\n` became `\n`, `\${` became `${`). `{{NAME}}` marks a value the app puts in; each one is defined next to the script.
- `{{PATH}}` is always `export PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/sbin:/usr/bin:/bin:$PATH"`.
- `{{APTENV}}` is always `DEBIAN_FRONTEND=noninteractive NEEDRESTART_MODE=a NEEDRESTART_SUSPEND=1`.
- `{{Q(x)}}` is POSIX single-quote escaping: `'` + x with every `'` replaced by `'\''` + `'`.
- **Dedicated SSH session.** All OS Updates calls use their own session id: `instance-<tabId>_updates` (main window without a tab: `main-connection_updates`). Other tabs use `_sftp`, `_aux`, `_docker` and `_backup` sessions.

#### 5.0.1 Script runner (the only Tauri call used for remote work)

Every remote script goes through `Go({sessionId, script, access, password, timeoutMs, label, quiet})`, which calls:

```
invoke("ssh_execute_private_command_with_stdin", {
  sessionId, command, stdin, timeoutMs   // optional: outputFilter
})
→ { output | stdout, stderr, exitCode, timing?: { redialMs, ... } }
```

`access` is one of `plain` (no sudo), `sudoNoPassword` or `sudoPassword`. The script body is sent on **stdin**, never on the command line. Let `BODY` = `"exec </dev/null\n" + script` (plus a trailing `\n` if the script doesn't end with one) and `N` = the UTF-8 byte length of `BODY`. Then `command` = `sh -c {{Q(L)}}`, where `L` is:

- plain: `t=$(mktemp 2>/dev/null) || exit 125; trap 'rm -f "$t"' EXIT; trap 'exit 129' HUP; trap 'exit 130' INT; trap 'exit 143' TERM; head -c N > "$t"; sh "$t"; r=$?; rm -f "$t"; exit $r`
- sudoNoPassword: the same, but `sudo -n sh "$t"` instead of `sh "$t"`.
- sudoPassword: `IFS= read -r p; ` is prepended, and `printf '%s\n' "$p" | sudo -k -S -p '' sh "$t"` replaces `sh "$t"`.

`stdin` = `BODY` (sudoPassword: `password + "\n" + BODY`).

**Sudo failure classification.** This only applies when `access != plain` and `exitCode != 0`. Test `stderr || output` against these, in order:
- `notSudoer`: `/is not in the sudoers file|not allowed to execute|may not run sudo|afraid I can'?t do that|is not allowed to run sudo/i`
- `rejected`: `/incorrect password attempt|incorrect authentication attempt|Sorry, try again|Authentication failed/i`
- `needsPassword`: `/a password is required|interactive authentication is required|authentication is required|no tty present and no askpass|a terminal is required/i`

Mapping used everywhere: `rejected → sudo_password_wrong`, `notSudoer → no_sudo`, `needsPassword → sudo_password_needed`.

**Output section parser** ("sections"). Split the output into lines with `\r` stripped. Skip lines matching `^@t ([a-z]+) (\d+)$`. A line `^---([A-Z]+)---$` starts a new section. Every other line is appended to the current section. "Complete" means an `END` section exists. **KV parser**: for each line, split at the first `=` (key must be non-empty) and trim the value. Later keys win, except where noted.

#### 5.0.2 Sudo password handling

- `resolveKnown()` returns, in priority order: the password accepted earlier in this tab (in memory) → `connection.sudoPassword` → `connection.password` → `invoke("get_session_sudo_password", { sessionId })` (null on error).
- `accept(pw)` stores it in memory and clears the draft. `reject()` clears the stored password and sets `rejected = true` (UI shows "That password did not work. Try again."). The password is never persisted by this tab.
- **runAs from detection** (`ACCESS` section `sudo=`): `root → plain`, `nopass → sudoNoPassword`, `password → sudoPassword`. `none` or `missing` means **no sudo**: show the "noSudo" screen.

---

### 5.1 Detection (runs first, every time)

- **When**: automatically **once per connection id**, when the tab is active and the connection status is `connected` (no periodic polling). It runs again on: the **Check** button, **Retry**, submitting a sudo password, **Check again** after an apply, the reboot "Check for updates" button, and automatically when a reboot watch reports the server is back.
- **Call**: `access: "plain"`, timeout 30 s, label `os-updates-detect`.

```sh
{{PATH}}
LC_ALL=C; export LC_ALL
echo "---KERNEL---"
kernel=$(uname -s 2>/dev/null)
printf 'kernel=%s\n' "$kernel"
if [ "$kernel" != Linux ]; then echo "---END---"; exit 0; fi
echo "---OS---"
ID=; VERSION_ID=; ID_LIKE=; PRETTY_NAME=; UBUNTU_CODENAME=; VERSION_CODENAME=; DEBIAN_CODENAME=
[ -r /etc/os-release ] && . /etc/os-release
printf 'id=%s\nversionId=%s\nidLike=%s\nname=%s\n' "$ID" "$VERSION_ID" "$ID_LIKE" "$PRETTY_NAME"
printf 'ubuntuCodename=%s\nversionCodename=%s\ndebianCodename=%s\n' "$UBUNTU_CODENAME" "$VERSION_CODENAME" "$DEBIAN_CODENAME"
printf 'arch=%s\n' "$(uname -m 2>/dev/null)"
echo "---PKG---"
pkg=
for p in apt-get dnf yum zypper apk pacman; do
  if command -v "$p" >/dev/null 2>&1; then pkg=$p; break; fi
done
printf 'pkg=%s\n' "$pkg"
if command -v sudo >/dev/null 2>&1; then echo "sudo=yes"; else echo "sudo=no"; fi
echo "---ACCESS---"
u=$(id -u 2>/dev/null)
printf 'uid=%s\n' "$u"
if [ "$u" = 0 ]; then echo "sudo=root"
elif ! command -v sudo >/dev/null 2>&1; then echo "sudo=missing"
else
  e=$(sudo -n true 2>&1) && echo "sudo=nopass" || {
    case "$e" in *"not in the sudoers"*|*"may not run sudo"*|*"not allowed to"*) echo "sudo=none" ;; *) echo "sudo=password" ;; esac
    printf 'sudoMsg=%s\n' "$(printf '%s' "$e" | head -n 1)"
  }
fi
echo "---END---"
```

**Parsing**

- `os`: `id` (lowercased), `versionId`, `idLike` (lowercased, split on whitespace), `name` (falls back to `id versionId`), `arch`, and the codenames.
- `installPath` comes from `pkg`: `apt-get→apt`, `dnf`, `yum`, `zypper`, `apk`, `pacman`, else null.
- `access`: `uid`, `isRoot` (uid 0), `sudo` ∈ {root, nopass, password, none, missing} (anything unknown counts as `password`), `sudoMsg`.

**Manager** (the only supported managers are `apt`, `dnf` and `yum`):
- `id` or `idLike` includes `debian` or `ubuntu`: `apt`, but only if `pkg=apt-get`, else null.
- `id == amzn`:
  - `versionId == "2"`: `yum` (if pkg is yum or dnf).
  - Otherwise: `dnf` if pkg=dnf, `yum` if pkg=yum.
- `id` or `idLike` includes any of `rhel, fedora, centos, rocky, almalinux, ol`: `dnf` or `yum` per pkg.
- Anything else: null. This means zypper, apk and pacman systems are **unsupported**.

**Family**: `ubuntu|debian|rocky|almalinux|fedora|amzn|rhel` by `id`; `centos` or `ol`, or idLike `rhel` → `rhel`; idLike `ubuntu` → `ubuntu`; idLike `debian` → `debian`; else `other`.

**Header OS line**: `"<PRETTY_NAME> · <manager or installPath>"`.

**Outcomes**

- **No `---END---`**:
  - If stdout+stderr matches `Please login as the user "([^"]+)" rather than the user "root"`: failure `root_login_disabled`, with heading "This server does not accept logins as root".
    - Cause: `cloud-init turned root logins off on this server (disable_root): every command as root only prints "Please login as the user X" and ends after 10 s, so nothing can run.`
    - Fix: `Change this server's login user from root to "X" (edit the server, same key), then open OS Updates again...`
  - Else if exit code 142 and the output has no `---KERNEL---`: `shell_startup`.
  - Else: `detect_incomplete`. Both use the heading "Could not read this server's OS". The command shown is `uname -s; . /etc/os-release; command -v apt-get dnf yum; sudo -n true`.
- **Not Linux, or manager null**: phase `unsupported`.
- **No sudo**: phase `noSudo`. The message is "sudo is not installed on this server." for `missing`, else `sudoMsg` or "sudo: permission denied".
- **runAs = sudoPassword**: call `resolveKnown()`. With no password: phase `sudo`, which shows the password prompt.

### 5.2 Listing updates (the "check")

Runs right after detection with `access = runAs` (and the password if sudoPassword). Timeout **240 s**, label `os-updates-check`.

#### 5.2.1 Shared fragments

`{{PKG_BUSY}}` (from serverOs) detects another package tool:

```sh
pkg_busy() {
  if command -v fuser >/dev/null 2>&1; then for pl in "$R/var/lib/dpkg/lock-frontend" "$R/var/lib/dpkg/lock" "$R/var/lib/apt/lists/lock" "$R/var/cache/apt/archives/lock" "$R/var/lib/rpm/.rpm.lock" "$R/lib/apk/db/lock"; do
    [ -e "$pl" ] && PW=$(fuser "$pl" 2>/dev/null) && { PKG_WHY="${pl#"$R"} is held by pid $(echo $PW)"; return 0; }
  done; fi
  PW=$(pgrep -f '^([^ ]*/)?(apt|apt-get|aptitude|dpkg|unattended-upgrade|dnf|dnf5|yum|rpm|zypper|apk)( |$)|^[^ ]*python[0-9.]*( -[^ ]*)* ([^ ]*/)?(unattended-upgrade|dnf|dnf-3|yum)( |$)' 2>/dev/null) || return 1
  PW=${PW%%[!0-9]*}; PKG_WHY="pid $PW: $(tr '\0' ' ' 2>/dev/null < "/proc/$PW/cmdline")"; return 0
}
```

`{{BUSY}}`:

```sh
echo "---BUSY---"
R=
{{PKG_BUSY}}
bp=
if pkg_busy; then
  bp=$(echo $PW | awk '{print $1}')
  case "$PKG_WHY" in *" is held by pid "*) printf 'lock=%s\n' "${PKG_WHY%% is held by pid*}" ;; esac
fi
if [ -n "$bp" ]; then
  printf 'pid=%s\n' "$bp"
  printf 'comm=%s\n' "$(cat /proc/$bp/comm 2>/dev/null)"
  printf 'cmd=%s\n' "$(tr '\0' ' ' < /proc/$bp/cmdline 2>/dev/null | cut -c1-160)"
fi
```

`{{REFRESH(cmd)}}`. The refresh is skipped when the package system is busy:

```sh
echo "---REFRESH---"
if [ -n "$bp" ]; then echo "skipped=busy"
else
  t0=$(date +%s)
  out=$(cmd 2>&1); rc=$?
  printf 'rc=%s\nsecs=%s\n' "$rc" "$(( $(date +%s) - t0 ))"
  echo "---REFRESHOUT---"
  printf '%s\n' "$out" | tail -n 30
fi
```

`{{AUTO(apt|dnf|yum)}}` is `echo "---AUTO---"`, then the tool block (§5.6.1), then `{{SCHEDULED}}`:

```sh
command -v busctl >/dev/null 2>&1 && printf 'scheduled=%s\n' "$(busctl get-property org.freedesktop.login1 /org/freedesktop/login1 org.freedesktop.login1.Manager ScheduledShutdown 2>/dev/null)"
[ -r /run/systemd/shutdown/scheduled ] && sed -n 's/^WALL_MESSAGE=/scheduledWhy=/p' /run/systemd/shutdown/scheduled | head -n 1
printf 'now=%s\n' "$(date +%s)"
tz="$(timedatectl show -p Timezone --value 2>/dev/null || true)"
[ -n "$tz" ] || tz="$(readlink /etc/localtime 2>/dev/null | sed -n 's|.*/zoneinfo/||p')"
[ -n "$tz" ] || tz="$(cat /etc/timezone 2>/dev/null || true)"
[ -n "$tz" ] || tz="${TZ:-}"
[ -n "$tz" ] || tz="$(date +%Z)"
printf 'tz=%s\n' "$tz"
```

#### 5.2.2 apt check script

```sh
{{PATH}}
LC_ALL=C; export LC_ALL
DEBIAN_FRONTEND=noninteractive; export DEBIAN_FRONTEND
{{BUSY}}
{{REFRESH(apt-get update -q)}}
sim=$(apt-get -s -o Debug::NoLocking=1 upgrade --with-new-pkgs 2>&1); src=$?
echo "---SIM---"
printf '%s\n' "$sim" | grep -v '^Conf '
echo "---SIMRC---"
printf 'rc=%s\n' "$src"
echo "---URIS---"
apt-get --print-uris -qq -o Debug::NoLocking=1 upgrade --with-new-pkgs 2>/dev/null | awk '{print $2, $3}'
echo "---REBOOT---"
if [ -f /var/run/reboot-required ]; then echo "required=yes"; else echo "required=no"; fi
[ -r /var/run/reboot-required.pkgs ] && sort -u /var/run/reboot-required.pkgs | head -n 20 | sed 's/^/pkg=/'
echo "---RELEASE---"
f=/var/lib/ubuntu-release-upgrader/release-upgrade-available
if [ -r "$f" ]; then head -n 3 "$f"
elif command -v do-release-upgrade >/dev/null 2>&1; then timeout 30 do-release-upgrade -c 2>/dev/null | grep -m 1 "^New release"; fi
{{AUTO(apt)}}
echo "---END---"
```

**apt parsing**

- **SIM lines** use the regex `^Inst (\S+) (?:\[([^\]]*)\] )?\((\S+) (.*?) ?\[([^\]]+)\]\)(?:\s*\[.*\])?\s*$`. Groups are name, current (optional), next, origins, arch.
  - Example: `Inst openssl [3.0.2-0ubuntu1.10] (3.0.2-0ubuntu1.12 Ubuntu:22.04/jammy-updates, Ubuntu:22.04/jammy-security [amd64])`.
  - Origins are split on `,\s*`. `security = any origin matches /security/i`.
  - `source` (the "pocket" shown under the name) is taken from the security origin, or else the first origin: the text after the last `/`, else after `:`.
  - Lines **with** a current version are update rows. Lines **without** one are "new packages" (dependencies the upgrade installs). These are not listed, but they count toward the download size.
  - The first line starting `E: ` becomes `listError` (minus the `E: `). If `SIMRC rc != 0`: `listError = "apt-get -s upgrade exited with N"`. `listOutput` = the last 8 SIM lines.
- **URIS**: each line is `<file> <size>`. If file ends `.deb`: `pkg = file.split("_")[0]`, and sizes are summed per package into `sizeBytes`.
- **Row**: `{id: name, name, arch, current, next, source, type: security ? "security" : "update", security, severity: null, advisories: [], needsReboot, sizeBytes}`.
- **needsReboot (apt)**: the name matches any of these:
  - `^linux-image-`
  - `^linux-modules-`
  - `^linux-(generic|virtual|lowlatency|aws|azure|gcp|oracle|kvm|ibm|raspi)(-hwe-[\d.]+)?$`
  - `^libc6$`, `^systemd$`, `^dbus(-daemon|-system-bus-common)?$`, `^linux-firmware$`, `^(intel|amd64)-microcode$`
- **REBOOT**: `required = (required=yes)`; `reasons` = the `pkg=` lines.

#### 5.2.3 dnf / yum check script

Let `M` be `dnf` or `yum`, and `C` = `$( [ -n "$bp" ] && echo -C )`, which uses the cache only while another tool holds the lock. On **Amazon Linux 2023** (family amzn, versionId 2023), `RV` = ` $RV` and the `{{AL2023_RELEASE}}` block is included; otherwise both are empty.

```sh
{{PATH}}
LC_ALL=C; export LC_ALL
{{AL2023_RELEASE}}
{{BUSY}}
{{REFRESH(M -q makecacheRV)}}
chk=$(M -q CRV check-update 2>&1); crc=$?
echo "---CHECK---"
printf '%s\n' "$chk"
echo "---CHECKRC---"
printf 'rc=%s\n' "$crc"
echo "---ADVISORIES---"
dnf -q CRV updateinfo list --updates 2>/dev/null          # yum: yum -q C updateinfo list updates 2>/dev/null
echo "---ADVISORYINFO---"
dnf -q CRV updateinfo info --updates 2>/dev/null          # yum: yum -q C updateinfo info updates 2>/dev/null
echo "---SIZES---"
dnf -q -CRV repoquery --upgrades --latest-limit 1 --qf '%{name} %{downloadsize}' 2>/dev/null     # yum: just  :
echo "---INSTALLED---"
printf '%s\n' "$chk" | awk '/^Obsoleting/ {exit} $1 ~ /\./ {n=$1; sub(/\.[^.]*$/, "", n); print n}' | sort -u | xargs -r rpm -q --qf '%{NAME}.%{ARCH} %|EPOCH?{%{EPOCH}:}:{}|%{VERSION}-%{RELEASE}\n' 2>/dev/null | grep -v 'not installed'
echo "---REBOOT---"
if command -v needs-restarting >/dev/null 2>&1; then nr="needs-restarting -r"
elif M needs-restarting --help >/dev/null 2>&1; then nr="M needs-restarting -r"
else nr=; fi
if [ -n "$nr" ]; then
  why=$($nr 2>&1)
  case "$why" in *"Reboot is required"*) echo "needsRestarting=1" ;; *"should not be necessary"*|*"No core libraries"*) echo "needsRestarting=0" ;; esac
  printf '%s\n' "$why" | sed -n 's/^ *\* /pkg=/p' | head -n 20
fi
printf 'running=%s\n' "$(uname -r 2>/dev/null)"
printf 'newest=%s\n' "$(rpm -q --last kernel-core kernel 2>/dev/null | grep -v 'not installed' | head -n 1 | awk '{print $1}')"
{{AUTO(dnf|yum)}}
echo "---END---"
```

The exact JS spacing for the dnf commands is: `dnf -q $( [ -n "$bp" ] && echo -C ) $RV check-update` (with RV) or `dnf -q $( [ -n "$bp" ] && echo -C ) check-update` (without). The refresh is `dnf -q makecache $RV` or `dnf -q makecache`.

`{{AL2023_RELEASE}}`:

```sh
echo "---RELEASE---"
installed=$(rpm -q --qf '%{VERSION}' system-release 2>/dev/null)
rel=$(dnf check-release-update 2>&1)
case "$rel" in
  *"No such command"*) src=repoquery; newest=$(dnf -q repoquery --releasever=latest --latest-limit 1 --qf '%{version}' system-release 2>/dev/null | tail -n 1) ;;
  *) src=plugin; newest=$(printf '%s\n' "$rel" | grep -o 'releasever=[0-9][0-9.]*' | cut -d= -f2 | sort -V | tail -n 1) ;;
esac
case "$newest" in 2023.[0-9]*.[0-9]*) ;; *) newest= ;; esac
printf 'installed=%s\nnewest=%s\nsource=%s\nversions=%s\n' "$installed" "$newest" "$src" "$(printf '%s\n' "$rel" | grep -c '^ *Version ')"
printf '%s\n' "$rel" | grep -m 1 'Error encountered' | cut -c1-300 | sed 's/^/error=/'
RV=
if [ -n "$newest" ] && [ "$newest" != "$installed" ]; then RV="--releasever=$newest"; fi
printf 'rv=%s\n' "$RV"
```

**dnf/yum parsing**

- **CHECK**: stop at a line matching `/^Obsoleting Packages/i`. Split each line on whitespace:
  - 3 tokens and token0 is `name.arch` (arch ∈ `x86_64|noarch|aarch64|i[3-6]86|ppc64le|ppc64|s390x|armv7hl|armv7l`): a row `{name, arch, next, repo}`.
  - 1 token that is `name.arch`: a wrapped line; remember it.
  - 2 tokens on a line starting with whitespace while a remembered name exists: `{...remembered, next, repo}`.
  - Dedupe by `name.arch`.
- **INSTALLED**: `name.arch version` gives `current`.
- **SIZES**: `name bytes` gives `sizeBytes`.
- **ADVISORIES** lines match `^(\S+)\s+(?:([A-Za-z]+)\/)?(Sec\.|security|bugfix|enhancement|newpackage|unspecified|unknown)\s+(\S+)\s*$` (advisory, severity, type, nevra), or `^(\S+)\s+(security|bugfix|enhancement|newpackage|unspecified)\s+(\S+)\s+(\S+)(?:\s+.*)?$` (advisory, type, severity, nevra).
  - The package name comes from the nevra: strip the last `.xxx`, then drop the last two `-` segments.
  - Type normalisation: `sec.|security → security`, `bugfix`, `enhancement`, else `other`.
  - Severity: `medium → moderate`; keep only `low|moderate|important|critical`.
  - Per package, keep the max type (security > bugfix > enhancement > other), the max severity, and the list of advisory ids.
- **Row**: `{id: "name.arch", name, arch, current, next, source: repo, type: (other→"update"), security: type==="security", severity, advisories, needsReboot, sizeBytes}`.
- **needsReboot (rpm)**: `^kernel(-rt|-uek)?(-core|-modules(-core|-extra)?)?$`, `^glibc$`, `^systemd$`, `^dbus(-broker|-daemon|-libs)?$`, `^linux-firmware$`, `^microcode_ctl$`.
- **CHECKRC**: `rc` 0 or 100 is OK. Anything else: `listError = "<mgr> check-update exited with N"`.
- **REBOOT**:
  - `needsRestarting=1` → required, reasons = the `pkg=` lines.
  - `=0` → not required.
  - Otherwise compare `newest` (with the `kernel-` / `kernel-core-` prefix stripped) against `running`. If they differ: required, reason `kernel`.
- **ADVISORYINFO** is parsed into advisory records for the "What this update will fix" drawer (§5.8).

**Both managers**

- Rows are sorted by severity desc (critical 4 > important 3 > moderate 2 > low 1), then by name.
- **BUSY section**: `{pid, lock, holder}`. `holder` is a friendly name from `cmd` + `comm`:
  - `unattended-upgr` → `unattended-upgrades`
  - `apt.systemd.daily`
  - `dnf-automatic`
  - `yum-cron`
  - `packagekit` → `PackageKit`
  - else the basename of the first non-python, non-flag token, else `comm`.
- **REFRESH**: `skipped=busy` means it was skipped. Otherwise `{rc, secs, tail: REFRESHOUT lines}`. It counts as **failed** if `rc != 0`, or if there are error lines (`^(Err:\d+|W: Failed to fetch|E: Failed to fetch)`) and either no `^(Hit|Get):\d+` line exists or any error line mentions `security`.
- **downloadBytes** = the sum of the row and new-package sizes.

**Check outcome** (in order):
1. `sudoFailure=notSudoer` → `noSudo` (message = the last 3 lines of stderr).
2. `rejected` → phase `sudo` with `rejected=true` if the password was typed, and `reject()` is called.
3. `needsPassword` → phase `sudo`.
4. Not complete → `failed`. The kind comes from the error classifier (§5.10) on stdout+stderr; exit 124 with kind `other` becomes `timeout`. The command shown is `[sudo ]apt-get -s upgrade` or `[sudo ]<mgr> check-update`.
5. Refresh failed:
   - If the kind ≠ `lock_busy`: `failed`, with command `[sudo ]apt-get update` / `[sudo ]dnf makecache` / `[sudo ]yum makecache`.
   - If `lock_busy`: mark `busy` instead. The holder is parsed from `held by process (\d+) \(([^)]+)\)`.
6. `listError` → `failed`.
7. Otherwise **ready**. If a typed password was used it is `accept()`ed.

Ready results also write counts into localStorage `osUpdatesCounts`, keyed by connection id: `{security, other, rebootRequired, manager, checkedAt}`, capped at 200 entries. The app then dispatches the window event `ctrlops:os-updates-counts`. Nothing in the bundles reads this back; it is a cache only.

#### 5.2.4 Release / OS-version offer (derived from the check)

- **apt + ubuntu**: parse the RELEASE text for `New release '([^']+)' available`. If its `major.minor` differs from `versionId`, offer a **major** upgrade, which is in-app (`inApp = true`) for Ubuntu only.
- **apt + debian, and dnf/yum on rocky/almalinux/rhel/amzn2**: a static map offers the next major, `{debian:{11:"12",12:"13"}, rocky/almalinux/rhel:{8:"9",9:"10"}, amzn:{2:"2023"}}`. These are **manual only**: a card with a guide link and a "Why manual?" explanation.
  - Guide URLs:
    - ubuntu: `https://ubuntu.com/server/docs/how-to/software/upgrade-your-release/`
    - debian: `https://www.debian.org/releases/trixie/release-notes/upgrading.en.html`
    - rocky: `https://docs.rockylinux.org/guides/update_versions/`
    - almalinux: `https://wiki.almalinux.org/elevate/ELevate-quickstart-guide.html`
    - rhel: `https://docs.redhat.com/en/documentation/red_hat_enterprise_linux/9/html/upgrading_from_rhel_8_to_rhel_9/`
    - amzn2: `https://docs.aws.amazon.com/linux/al2/ug/prepare-for-al2023.html`
  - Support text per version (shown as the card sub-line):
    - ubuntu 20.04: ended May 2025
    - ubuntu 22.04: ends May 2027
    - ubuntu 24.04: ends May 2029
    - debian 12: regular security support ended 11 July 2026, LTS until June 2028
    - amzn 2: EOL 30 June 2026
    - almalinux 8 / 9: supported until 31 May 2029 / 31 May 2032
  - Extra note for `ubuntu:22.04>24.04`: Python 3.10→3.12 and PostgreSQL 14→16.
- **Point release (RHEL-like)**: if a row named `rocky-release`, `almalinux-release`, `redhat-release` or `oraclelinux-release` has a `next` whose leading `\d+(\.\d+)?` differs from versionId, show the info tag `OS VERSION <from> → <to>`: "Applying all updates moves this server to <name> <to>. Security only leaves the release at <from>."
- **AL2023**:
  - If `newest > installed` (numeric compare): kind `al2023` with `lockPackages` = the rows among `system-release, amazon-linux-repo-cdn, amazon-linux-repo-s3` (default `["system-release"]`). Those rows are hidden from the list. Notes URL: `https://docs.aws.amazon.com/linux/al2023/release-notes/relnotes-<ver>.html`.
  - If the check reported an `error`: kind `al2023_unknown`.

### 5.3 Page layout & states

**Header bar** (always visible):
- The OS line, `·`, then the status text:
  - "Reading the server…" (idle)
  - "Checking for the first time…" / "Checking…" (while running, without or with a prior result)
  - "Detected just now" (unsupported)
  - "Last check failed <relative>"
  - "Last checked <relative>"
  - "Not checked yet"
  - During a reboot watch: "Reboot sent at HH:MM", then "Reboot finished at HH:MM".
- **Auto updates** chip (§5.6): shield icon, "Auto updates", and "On" (green) or "Off". Its tooltip comes from the auto state.
- A **Check** button (refresh icon; label "Checking…" while running). It is disabled when disconnected, while an apply or release run is busy, while a reboot is being watched, or after a reboot failure.
- A 2 px progress shimmer while re-checking with a result already shown.
- Relative times re-render every **30 s** while the tab is active.

**Body by phase**
- `idle` / initial: a skeleton.
- `unsupported`: "Updates for <OS name without version> are not supported yet." plus "Supported today:" with the lines "Ubuntu, Debian — apt" and "RHEL, Rocky Linux, AlmaLinux, Amazon Linux, Fedora — dnf / yum".
- `noSudo`: the title "Your user cannot run sudo on this server, so updates cannot be installed. Ask the server admin, or connect as a user with sudo." plus the message and a **Copy report** button.
- `sudo`:
  - Text: "Checking updates needs sudo on this server." and "sudo password for <user>".
  - A password field with **Continue**. The prompt "Type the sudo password. It is used for this check only and is not saved." changes to "That password did not work. Try again." after a rejection.
  - Submitting re-runs detection + check with that password.
- `failed`: the heading ("Could not read the update list", or the detect headings), the cause and "What to do" (§5.10), rows (Command / Exit code / Took / Error kind), and "Last 8 lines of output". Buttons: **Retry** and **Copy report**.
- `ready`, top to bottom:
  1. **Reboot banner** (if `reboot.required`): amber, "This server needs a reboot to finish earlier updates.", "Waiting on: <reasons>", and a **Reboot…** button. The button is disabled with "Wait until the updates finish installing." while running, or "Not connected to this server." when offline.
  2. **Release strip** (if an offer exists and the list isn't empty). Tags are `NEW OS VERSION` / `RELEASE <x>` / `OS VERSION a → b`. Actions are **Upgrade…** (Ubuntu in-app), **Why manual?/Hide** (manual paths), or **Release notes** (AL2023). The expandable "Why not from CtrlOps" / "Before you start" lists are static text per path.
  3. **Busy banner** (if BUSY has a holder): "Another update is running on this server (<holder>). Wait a minute and check again." with **Check again**.
  4. **Empty list**:
     - If a release card exists: the card with a badge, "All updates for <from> are installed.", "<to> is available", the support text, facts, and a primary button (**Upgrade to X…** / **Update to X…** / **Read the guide**) plus links.
     - Otherwise: "This server is up to date", "Last checked <rel>", and **Check again**.
  5. **Toolbar**: search ("Search packages", matches package name or advisory id); filter chips **All / Security / Other** with counts (default is Security when any security rows exist, else All); "Showing X of Y".
  6. **No match**: "No packages match “q”" with "The search looks at package names and advisory IDs." and **Clear search**. For a filter: "No <filter> updates" with **Show all**.
  7. **Groups**: "Security" and "Other updates", each collapsible, with a count ("N update(s)") and a group checkbox (tri-state; "Select every visible … row").
  8. **Row**:
     - A checkbox ("Install the update of <name>").
     - A package icon, the name in mono, and a "needs reboot" pill (tip "This update takes effect after the server reboots.").
     - The source/pocket in mono.
     - The "will fix" cell (§5.8).
     - Version `current → next` (labels Installed / New version).
     - A type pill: Security / Bug fix / Enhancement / Regular.
     - A **What this update will fix** button.
     - An **Update** button (download icon, tip "Update only <name>"). It is disabled with a reason while running or busy ("Updates are being installed on this server." / "Another update is running on this server (<holder>)…").
- **Default selection**: all security rows are ticked. Rows the user toggles keep their state across re-checks; rows not toggled follow `security`.

**Bottom bar** (shown when ready and there are rows):
- "N selected" and "Download about <size>. The server does not reboot. Services whose packages are updated restart themselves."
- **Apply N selected update(s)**. It is disabled with "Tick the updates to install." or the busy tip.
- While a run is going: the headline · current package, plus **View progress** (re-opens the run modal).

Sizes are formatted as `<1e6: max(1, round(kB)) kB`, `<1e9: MB`, else `x.y GB`.

### 5.4 Applying updates (background job)

**Actions**:
- `apply_selected` (bottom bar)
- `apply_single` (row **Update**)
- `retry_failed` (after a partial result)
- `repair` (after `dpkg_interrupted`; adds the repair step)
- `release_update` (AL2023 "Update to …")
- Pending installs from the Ubuntu release pre-check use `apply_selected` with **phased = true**.

#### 5.4.1 Commands per manager

Package names are validated with `^[A-Za-z0-9][A-Za-z0-9.+_~:-]{0,127}$`.

- **apt**:
  1. `repair` (only if repair): `{{APTENV}} dpkg --force-confdef --force-confold --configure -a`
  2. `refresh`: `apt-get update`
  3. `install`: `{{APTENV}} apt-get install --only-upgrade -y -o DPkg::Lock::Timeout=120 -o Dpkg::Options::=--force-confdef -o Dpkg::Options::=--force-confold[ -o APT::Get::Always-Include-Phased-Updates=true] <pkgs...>`
- **dnf**: `install`: `dnf upgrade -y <pkgs...>`
- **yum**: `install`: `yum update -y <pkgs...>`
- **dnf AL2023 release move** (target must match `^2023\.\d+\.\d+$`):
  - All: `dnf upgrade --releasever=<target> -y`
  - Selected: `dnf upgrade --releasever=<target> -y <pkgs...> <lockPackages...>`
  - "All" is true for `release_update`, or when every row is selected.

The **confirm dialog command preview** joins the steps as `[sudo ]step1 && \` + newline + `  [sudo ]step2…`. `sudo ` is added unless runAs is plain.

#### 5.4.2 Confirm dialog

**Title** (by action, first match wins):
- release_update: "Move to Amazon Linux <target>?"
- apply_single: "Update <name>?"
- retry_failed: "Retry N failed update(s)?"
- repair: "Repair and retry?"
- Every row selected and at least one is non-security: "Apply all N updates?"
- All selected rows are security: "Apply N security update(s)?"
- Otherwise: "Apply N selected update(s)?"

**What will happen** (in order):
- [repair] "Finish the interrupted install first (dpkg --configure -a)"
- [release] "Moves this server to release T (from C). The other updates stay listed." (for "all": "…, with everything that changed in it.")
- "Refresh the package lists"
- "Download about X" / "Download the new versions"
- "Install N package(s) and anything they need"
- "The server does not reboot. Services whose packages are updated restart themselves." plus " Restarts: <labels>" when any package matches the service list below
- "You can reboot afterwards if needed"

**Restart labels** (regex → label):
- `^openssh-server$` → ssh
- docker-ce, docker-engine, docker.io, moby-engine, containerd, containerd.io → "docker (its containers stop for a moment)"
- nginx(-core|-full|-light|-extras)?
- apache2(-bin)? or httpd → apache
- mysql-server, mysql-community-server, mariadb-server(…) → mysql / mariadb
- `postgresql(-\d+)?(-server)?`
- `redis(-server)?`
- `php[\d.]*-fpm`
- mongodb-org-server or mongodb-server
- memcached
- haproxy
- postfix or exim4-daemon-(light|heavy) → mail
- bind9 or bind → dns (bind)
- fail2ban
- cron or cronie
- rsyslog
- chrony, ntp or ntpsec → time sync
- snapd

**Notes**:
- If any selected row is non-security and the action isn't apply_single: "This also installs non-security updates, which can change app behaviour. Prefer security only on production servers."
- If docker is in the set: "Docker restarts during this update: containers without live-restore stop for a moment."

**Command** section: collapsible ("Show full command" / "Show less") with **Copy command**. **Packages (N)** is collapsible.

**Buttons**: **Cancel**, plus a confirm labelled "Update" / "Retry failed" / "Repair and retry" / "Update" / "Apply updates". While launching, the confirm button shows a loading state.

**Launch failure text** (shown inside the dialog):
- `sudo_password_needed`: "The sudo password is not known any more. Check again and type it, then apply."
- `sudo_password_wrong`: "The sudo password did not work…"
- `no_sudo`: "This login cannot use sudo on this server, so nothing was started."
- `connection_lost`: "The connection dropped before the server answered. Check again: if the update started, the tab shows it."
- Otherwise: "The server could not start the update. <last 2 output lines>".

#### 5.4.3 Job body (the script that runs detached on the server)

```sh
set -u
{{PATH}}
LC_ALL=C; export LC_ALL
R=
{{PKG_BUSY}}
waited=0; last=
while pkg_busy; do
  p=$(echo $PW | awk '{print $1}')
  if [ "$p" != "$last" ] || [ $((waited % 10)) -eq 0 ]; then
    printf 'WAIT pid=%s waited=%s comm=%s cmd=%s\n' "$p" "$waited" "$(cat /proc/$p/comm 2>/dev/null)" "$(tr '\0' ' ' < /proc/$p/cmdline 2>/dev/null | cut -c1-120)"
    last=$p
  fi
  if [ "$waited" -ge 120 ]; then echo "RESULT=lock_busy"; exit 75; fi
  sleep 2; waited=$((waited + 2))
done
[ "$waited" -gt 0 ] && echo "WAIT=done waited=$waited"
rc=0
{{STEP(step1)}}
if [ "$rc" -ne 0 ]; then printf 'RESULT rc=%s\n' "$rc"; exit "$rc"; fi
{{STEP(step2)}}
if [ "$rc" -ne 0 ]; then printf 'RESULT rc=%s\n' "$rc"; exit "$rc"; fi
{{STEP(lastStep)}}
printf '==> STEP reboot %s\n' "$(date +%s)"
{{REBOOT_DETECT}}
printf '==> END reboot rc=0 %s\n' "$(date +%s)"
printf 'RESULT rc=%s\n' "$rc"
exit "$rc"
```

`{{STEP(s)}}` (the displayed `$ …` line includes `sudo ` unless runAs is plain; the command itself runs as root because the whole job was launched through sudo):

```sh
printf '==> STEP %s %s\n' <step> "$(date +%s)"
printf '%s\n' '$ [sudo ]<command>'
<command>
rc=$?
printf '==> END %s rc=%s %s\n' <step> "$rc" "$(date +%s)"
```

For the **apt `refresh` step**, the `<command>` + `rc=$?` part is replaced by a retry loop. `$1` is the job dir:

```sh
n=0
while :; do
apt-get update
rc=$?
if [ "$rc" -ne 0 ] && [ "$n" -lt 40 ] && tail -n 4 "$1/job.log" 2>/dev/null | grep -q 'Could not get lock /var/lib/apt/lists/lock'; then
  n=$((n + 1)); echo "Another apt-get update holds the package lists; trying again in 3 s"; sleep 3
else break; fi
done
```

`{{REBOOT_DETECT}}` for apt:

```sh
if [ -f /var/run/reboot-required ]; then echo "REBOOT=yes"; else echo "REBOOT=no"; fi
[ -r /var/run/reboot-required.pkgs ] && sort -u /var/run/reboot-required.pkgs | head -n 20 | sed 's/^/REBOOTPKG=/'
```

`{{REBOOT_DETECT}}` for dnf/yum (`M` = dnf or yum):

```sh
ans=
if command -v needs-restarting >/dev/null 2>&1; then nr="needs-restarting -r"
elif M needs-restarting --help >/dev/null 2>&1; then nr="M needs-restarting -r"
else nr=; fi
if [ -n "$nr" ]; then
  why=$($nr 2>&1)
  case "$why" in *"Reboot is required"*) ans=yes ;; *"should not be necessary"*|*"No core libraries"*) ans=no ;; esac
  [ "$ans" = yes ] && printf '%s\n' "$why" | sed -n 's/^ *\* /REBOOTPKG=/p' | head -n 20
fi
if [ -z "$ans" ]; then
  newest=$(rpm -q --last kernel-core kernel 2>/dev/null | grep -v 'not installed' | head -n 1 | awk '{print $1}')
  case "$newest" in ''|*"$(uname -r)"*) ans=no ;; *) ans=yes; echo "REBOOTPKG=kernel" ;; esac
fi
echo "REBOOT=$ans"
```

#### 5.4.4 Generic background-job framework (shared with other features)

Paths: `ROOT=/var/lib/ctrlops`, `JOBS=/var/lib/ctrlops/jobs`, `LOCKS=/run/ctrlops/locks`. The end marker is `CTRLOPS_JOB_BODY_END`; a body containing that line is rejected. Job ids are 32 lowercase hex characters. Kind/lock names must match `^[a-z][a-zA-Z0-9-]{0,31}$`.

**OS Updates job specs**:
- Apply: kind `os-updates`, lock `os-updates`.
- Auto-updates change: kind `os-updates-auto`, lock `os-updates`.
- Release upgrade: kind `os-updates-release`, lock `os-updates`.

All three share **one lock**, so only one can run per server.

`{{JOB_ALIVE}}`:

```sh
job_alive() {
  if [ -d /proc/self ]; then
    [ -d /proc/1 ] || { echo unknown; return; }
    [ -d "/proc/$2" ] || { echo no; return; }
    if [ -r "/proc/$2/cmdline" ] && ! tr '\000' ' ' < "/proc/$2/cmdline" | grep -qF "$1/run.sh"; then echo no; return; fi
    echo yes
  elif ps -p "$2" >/dev/null 2>&1; then echo yes
  else echo no
  fi
}
```

**Launch script**: run with `access = runAs` and a 30 s timeout (labels `os-updates-launch`, `os-updates-auto-launch`). `{{KIND}}` is quoted; `scope` is on for OS Updates.

```sh
set -u
umask 022
ROOT='/var/lib/ctrlops'
JOBS='/var/lib/ctrlops/jobs'
LOCKS='/run/ctrlops/locks'
LOCK="$LOCKS/os-updates"
KIND='{{KIND}}'
{{JOB_ALIVE}}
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

cat > "$J/job.sh" <<'CTRLOPS_JOB_BODY_END'
{{JOB BODY}}
CTRLOPS_JOB_BODY_END
cat > "$J/run.sh" <<'CTRLOPS_JOB_BODY_END'
J=$1; LOCK=$2; ID=$3
trap 'stopped=1' TERM INT HUP
sh "$J/job.sh" "$J" >> "$J/job.log" 2>&1 < /dev/null
rc=$?
printf 'DONE=%s\n' "$rc" > "$J/done.tmp" && mv -f "$J/done.tmp" "$J/done"
grep -qx "jobId=$ID" "$LOCK" 2>/dev/null && rm -f "$LOCK"
[ -f "$J/locks" ] && while IFS= read -r L; do grep -qx "jobId=$ID" "$L" 2>/dev/null && rm -f "$L"; done < "$J/locks"
exit 0
CTRLOPS_JOB_BODY_END
: > "$J/job.log"
read=sudo
if [ "$user" = "$(id -un)" ]; then
  read=plain
elif [ -n "$group" ] && [ "$group" = "$user" ] && chgrp "$group" "$J" "$J/job.log" 2>/dev/null; then
  chmod 0750 "$J"; chmod 0640 "$J/job.log"; read=plain
elif command -v setfacl >/dev/null 2>&1 && setfacl -m "u:$user:rx" -m "d:u:$user:r" "$J" 2>/dev/null && setfacl -m "u:$user:r" "$J/job.log" 2>/dev/null; then
  read=plain
fi
SCOPE=
if [ -d /run/systemd/system ] && command -v systemd-run >/dev/null 2>&1 && systemd-run --scope --quiet --collect true >/dev/null 2>&1; then SCOPE="systemd-run --scope --quiet --collect --unit=ctrlops-job-$id"; fi
if command -v setsid >/dev/null 2>&1; then
  $SCOPE setsid sh "$J/run.sh" "$J" "$LOCK" "$id" < /dev/null > /dev/null 2>&1 &
else
  nohup sh "$J/run.sh" "$J" "$LOCK" "$id" < /dev/null > /dev/null 2>&1 &
fi
echo $! > "$J/pid"
printf 'JOB=started jobId=%s read=%s\n' "$id" "$read"
```

**Launch result parse**:
- Find the line starting `JOB=`. `status` = `JOB` (started | running | error). `jobId` must be 32 hex characters, else status `error`.
- `read` = `read=` (default `sudo`). `reason` = `reason=`.
- When running, the lock file lines `user= kind= startedAt=` are captured as `lock`.
- What the client does with it:
  - `running` with `lock.kind` ≠ own kind → error `lock_busy` ("the lock is held by <kind>").
  - `started` → store the job.
  - `running` with the same kind → attach to the existing run.
  - `error` → error `other` with the last 800 characters of output.

**Follow script** (offset = bytes already read; max chunk 65536). It runs with `access = "plain"` if `read=plain`, else runAs. Timeout 30 s, label `os-updates-follow`.

```sh
JOBS='/var/lib/ctrlops/jobs'
LOCKS='/run/ctrlops/locks'
{{JOB_ALIVE}}
J="$JOBS/{{JOBID}}"
[ -d "$J" ] || { echo "FOLLOW=gone"; exit 0; }
[ -r "$J/job.log" ] || { echo "FOLLOW=denied"; exit 0; }
echo "FOLLOW=ok"
if [ -f "$J/done" ]; then cat "$J/done"
else pid=$(cat "$J/pid" 2>/dev/null); [ -n "$pid" ] && printf 'ALIVE=%s\n' "$(job_alive "$J" "$pid")"
fi
printf 'chunk='
tail -c +{{OFFSET+1}} "$J/job.log" | head -c 65536 | base64 | tr -d '\n'
echo
```

**Follow parse**:
- `FOLLOW=(\w+)` gives the status. `^DONE=(\d+)` gives the exit code. `ALIVE=(yes|no|unknown)` is only read when not done. `^chunk=([A-Za-z0-9+/=]*)$` is base64-decoded to bytes, then decoded with a streaming UTF-8 decoder.
- Verdicts:
  - `error` / `gone` → **lost**.
  - `denied` → if reading as plain, switch the job to `read: "sudo"`.
  - A full chunk (65536 bytes) → keep reading immediately.
  - DONE → **finished** with exitCode.
  - `ALIVE=no` → **died** (exitCode 129).
  - Otherwise → running.
- A sudo failure while following sets `needsPassword` (the run modal shows an inline password box: "Type the sudo password to keep following this run. The update itself keeps running.").
- An exception (disconnected) sets `reconnecting` ("Connection lost. The update keeps running on the server; this view follows it again as soon as the connection is back.").

**Poll cadence**: 0 ms after a full chunk; **1 s while the tab is visible**; **5 s when hidden**.

**Find runs started elsewhere**: on connect, when no job is stored locally. It runs `access: "plain"`, timeout 30 s, label `os-updates-find-run`:

```sh
JOBS='/var/lib/ctrlops/jobs'
LOCKS='/run/ctrlops/locks'
{{JOB_ALIVE}}
for L in "$LOCKS"/os-updates*; do
  [ -f "$L" ] || continue
  id=$(sed -n 's/^jobId=//p' "$L" 2>/dev/null); kind=$(sed -n 's/^kind=//p' "$L" 2>/dev/null); s=$(sed -n 's/^startedAt=//p' "$L" 2>/dev/null); u=$(sed -n 's/^user=//p' "$L" 2>/dev/null | tr -d ' ')
  case "$id" in ''|*[!0-9a-f]*) continue ;; esac
  J="$JOBS/$id"
  [ -f "$J/done" ] && continue
  pid=$(cat "$J/pid" 2>/dev/null)
  [ -n "$pid" ] && [ "$(job_alive "$J" "$pid")" = no ] && continue
  ref=$(head -n 1 "$J/ref" 2>/dev/null | base64 | tr -d '\n')
  printf 'JOBLIST id=%s kind=%s started=%s lock=%s ref=%s user=%s\n' "$id" "$kind" "${s:-0}" "${L##*/}" "$ref" "$u"
done
echo "JOBLIST=end"
```

Parse each `JOBLIST id=… kind=… started=… lock=… ref=<b64> user=…` line. If one has `lock === "os-updates"` and `kind` matches the spec, attach to it as a "foreign" run: `background: true`, `read: plain`. The run modal then says "This run was started from another window or device. It is shown here as it goes."

**Local persistence**: localStorage keys `osUpdatesJobs` (apply) and `osUpdatesReleaseJobs` (release). Each holds `{[connectionId]: {jobId, action, manager, runAs, packages, versions, rebootNames, repair, release, read, startedAt, background, exitCode?, finishedAt?, lost?, tracked?, rebootSent?…}}`, keeping the newest 50 by startedAt. The sidebar shows a "running" dot ("Applying OS updates in the background") while either store has an unfinished job. If no tab is live, the app re-checks it every **15 s** with a follow call (`maxBytes: 0`, label `os-updates-sign`, timeout 20 s): `gone` marks the job lost; DONE or dead records the exitCode (129 if dead).

#### 5.4.5 Progress parsing (run modal)

**Steps**: `repair` (only when repairing), `refresh`, `download`, `install`, `reboot`. Each step starts in state `waiting`. Lines from job.log are processed in order:
- `^==> STEP (\w+) (\d+)$` starts the step. For apt, `install` starts **download**; for dnf, `install` starts **refresh**.
- `^==> END (\w+) rc=(\d+) (\d+)$`:
  - END install: the running steps among refresh/download/install are closed with done or failed. On rc 0, waiting ones become done. On failure, install is marked failed.
  - Other steps are closed with done or failed by rc.
- `^WAIT pid=(\d*) waited=(\d+) comm=(.*?) cmd=(.*)$` → `wait = {holder, waited}` ("waiting for <holder> · N s"). `^WAIT=done` clears it.
- `RESULT=lock_busy` marks `lockBusy`. `^RESULT rc=(\d+)$` gives the result. `^REBOOT=(yes|no)$` and `^REBOOTPKG=(.+)$` fill the reboot info.
- Inside the apt install step:
  - `^(\d+) upgraded, (\d+) newly installed` → total.
  - `^Need to get (.+?) of archives\.?$` → size.
  - `^Get:(\d+) ` → download count.
  - `^Fetched (.+?) in (\S+?)s? \(` → fetched + secs, and download done.
  - `^(\(Reading database|Preparing to unpack|Unpacking )` → install running.
  - `^Unpacking (\S+?)(?::\S+)? \(` / `^Setting up (\S+?)(?::\S+)? \(` → current package. `Setting up X` for a selected package counts as installed.
- Inside the dnf install step:
  - `^(Dependencies resolved\.|Transaction Summary|Resolving dependencies|Nothing to do\.)` → refresh done.
  - `^Total download size: (.+)$`.
  - `^Downloading [Pp]ackages:?` → download running.
  - `^Total\s+.*\|\s*([\d.]+ ?[kMG]?B)\s+(\S+)\s*$`.
  - `^(Running transaction$|Running transaction check)` → install running.
  - `^\s*(?:\[\s*\d+\/\d+\]\s+)?(Upgrading|Installing|Updating|Reinstalling)\s*:?\s+(\S+)` → current package (version-release stripped), counted.

**Percent**: step weights are repair 10, refresh 10, download 20, install 55, reboot 5. Install counts partially as `done/total`. The value is clamped to 2..100.

**Headline**: "Reading the update list again…" (verifying) / "Waiting for <holder> to finish" / "Installing X of Y" / "Preparing…".

**Step sub-labels**: waiting, running…, done · N s, "a of b", downloaded size · secs, "reboot needed" / "not needed".

**Log viewer**:
- Title "`<user>@<server> — apply.log`".
- The last 400 lines, hiding lines matching `^(==> |RESULT|REBOOT|WAIT=done)`. `WAIT …` lines are rewritten to "Waiting for another package tool to finish (<holder>, N s)".
- Line colouring:
  - `^\$ ` → cmd
  - `^(E: |Error|dpkg: error|Errors were encountered|\s+-\s+Curl error)` → err
  - `^(W: |Hit:|Ign:|Get:|\(Reading database|Reading package lists|Building dependency tree|Reading state information|Preparing to unpack|\(\d+\/\d+\): )` → dim
- Empty: "Waiting for the first output…". Has a **Jump to latest** button.

**Run modal**:
- Title "Applying N security update(s)" or "Applying N update(s)", a sub-line `<server> · user@ip`, and an elapsed timer.
- Contents: the step list, headline + package, the progress bar (red if failed), a notice, and the log.
- Footer: "You can keep using CtrlOps. The OS Updates tab shows progress while this runs." with a **Run in background** button, which closes the modal and leaves the progress in the bottom bar.
- The modal is not dismissable by clicking the backdrop.

#### 5.4.6 Outcome

When the job finishes or is lost, the app first re-runs the whole check, then shows the result.
- **exit 0 → done**: the title is "N update(s) installed". Sub: "Took X · server".
  - If `REBOOT=yes`: a "Reboot needed to finish" box with "These updates take effect after a reboot:", listing the packages with from→to versions (selected packages plus the reboot-needing rows).
  - Buttons: **Done** / **Later** / **Reboot now…** (opens the reboot confirm), and **View output** / **Hide output** (last 2000 lines).
- **partial** (apt only): `dpkg: error processing (package|archive) X (` blocks, plus the list under `Errors were encountered while processing:`. It is partial when some selected packages failed but at least one was installed.
  - Each failure gets a reason:
    - "The post-install script exited with code N."
    - "The pre-install script exited with code N."
    - "The old version's removal script exited with code N."
    - "Not enough disk space in /var." (or "Not enough disk space.")
    - "A package it needs did not finish installing."
    - "It would overwrite a file that belongs to P."
    - Otherwise the first 160 characters.
  - Title "a of b installed, n failed", with a "Failed (n)" list. Button **Retry failed** (action `retry_failed` for those packages).
- **failed**:
  - The kind is `lock_busy` (exit 75 or `RESULT=lock_busy`; the cause gets the holder), `interrupted` (exit 129 or 143), or the classifier result on the last 8 log lines.
  - `job_lost` when the follow says gone. Heading "Could not find the update run".
  - The heading is otherwise "Updates could not be installed". Rows: Command (the command of the failing step), Exit code, Took, Error kind. Cause/fix come from §5.10, plus:
    - interrupted: "The update stopped before it finished: the server restarted, or the run was stopped" / "Check again to see what is installed. If dpkg says it was interrupted, use Repair and retry."
    - job_lost: "The run's folder on the server is gone (runs are kept for a day after they end)" / "Check again to see what is installed now."
    - dpkg_interrupted fix: "Repair and retry runs `sudo dpkg --configure -a`, then this update again."
  - Buttons: **Retry** (re-opens the confirm with the same packages; **Check again** for job_lost), **Repair and retry** (only when `dpkg_interrupted` and apt; adds the repair step), **Copy report**, **View output**.

**Copy report format** (all OS Updates failures):

```
OS Updates: <heading>

Server: … / Address: user@ip / OS: <osLine> / Likely cause: … / What to do: … / Command: … / Exit code: … / Took: … / Error kind: … / Ran as: root login|sudo (no password)|sudo (password) / When: ISO / CtrlOps: <version>

Last N lines of output:
…
```

Each field is on its own line, and empty fields are omitted.

### 5.5 Reboot (detection, send, watch, reconnect)

**Reboot required** comes from the check (§5.2) and from the job's `REBOOT=` line.

**Entry points**:
- The banner **Reboot…** (trigger `banner`)
- The apply result **Reboot now…** (`apply_result`)
- The release pre-check "Reboot first…" (`job`)
- The release result **Reboot now…**
- Automatic after a successful Ubuntu release upgrade (`job`)

**Confirm dialog**:
- Power icon; title "Reboot <serverName>?"; text "The SSH connection drops for about a minute. Apps on this server stop until they start again."
- **Production servers** (server type tag "production") also need the server name typed. The label is "Type the server name to confirm" with a "production" tag; the match is case-insensitive and trimmed.
- Buttons **Cancel** and **Reboot now**. Esc closes.
- Error text:
  - `sudo_password_wrong`: "sudo did not accept the password. Check again on this tab and enter the sudo password."
  - `sudo_password_needed`: "Rebooting needs the sudo password. Check again on this tab and enter it."
  - `no_sudo`: "This login cannot use sudo, so it cannot reboot the server."
  - `connection_lost`: "The server could not be reached. Nothing was sent."
  - Otherwise: "The server did not schedule the reboot." This one is followed by "— exit code N — last 2 lines".

**Step 1: read the boot state first.** `access: plain`, timeout 10 s, label `os-updates-reboot-before`:

```sh
{{PATH}}
LC_ALL=C; export LC_ALL
printf 'BOOTID=%s\n' "$(cat /proc/sys/kernel/random/boot_id 2>/dev/null)"
printf 'KERNEL=%s\n' "$(uname -r 2>/dev/null)"
printf 'UPTIME=%s\n' "$(cut -d' ' -f1 /proc/uptime 2>/dev/null)"
printf 'MARK=%s\n' "$(cat /run/ctrlops-reboot-pending 2>/dev/null)"
```

Parse KEY=VALUE into `{bootId, kernel, uptimeSec, mark}`. If there is no kernel and no bootId, that is an error (`other`).

**Step 2: send.** `access = runAs` (password via `resolveKnown`), timeout 30 s, label `os-updates-reboot`. `{{TOKEN}}` is 32 random lowercase hex characters (it must match `^[0-9a-f]{16,64}$`):

```sh
{{PATH}}
LC_ALL=C; export LC_ALL
mark=/run/ctrlops-reboot-pending
if printf '%s\n' '{{TOKEN}}' > "$mark" 2>/dev/null; then echo "MARK=ok"; else echo "MARK=no"; fi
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
  rm -f "$mark"
  echo "VIA=none"
  exit 1
fi
echo "VIA=$via"
```

Parse: `VIA` (none → failure), `MARK=ok` → markWritten, and the `ERR=` lines. If the call itself throws after it was sent, the status is `unconfirmed`, and the app watches anyway.

**Step 3: watch.** The state is persisted in localStorage `rebootWatches`, keyed by connection id. It expires after 2 h and keeps the newest 50. Shape: `{v:1, sentAt, windowAt, windowMs, bootId, kernelBefore, token, markWritten, via, trigger, isProduction, manager, family, isRoot, phase: waiting|failed|back, attempts, tries[], reason, failedAt, backAt, kernelAfter, backAfterMs, keepWaiting, resumedAt}`.

**Timings**:
- First try 10 s after sending, then every **10 s**.
- Window **5 min** (**10 min** after a major release upgrade).
- Read timeout 10 s (+2 s guard). Send timeout 30 s. The last 8 tries are kept.

**Each try**:
1. If the session is connected: run the boot read above (`access: plain`, label `os-updates-reboot-read`). If `rebooted`, the result is "back".
2. Else, unless the server uses a proxyCommand: `invoke("probe_host_reachable", { host: connection.ipAddress, port: connection.port || 22 })`. `reachable === false` gives try kind `refused` (ConnectionRefused), `not_found` (HostNotFound) or `no_answer`.
3. Then `reconnect({ ask, quiet: true, trigger: "reboot", attempt })`. This is the app's normal reconnect; `ask = true` only after the user clicks "Enter the password to reconnect".
   - `needs` or cancelled → try kind `needs_password`.
   - `!ok` → `dial_failed` if the error is a network error, else `login_refused`, which **fails immediately** with reason `login_refused`.
   - `ok` → boot read: success → back / old_boot; error → `read_failed`.

**`rebooted(watch, read)`**:
- false if there is no kernel and no bootId in the read, or if `read.mark === watch.token` (the marker file in /run survived, so no reboot happened).
- Else true if markWritten && token.
- Else compare `bootId` values.

Not rebooted gives try kind `old_boot`.

**Deadline**: at `windowAt + windowMs` the watch fails with reason `not_rebooted` if the last try was `old_boot`, else `no_answer`. If the status later turns connected and the boot read shows a reboot, the watch becomes **back**.

**While waiting**: the app switches to the OS Updates tab and shows a full-screen overlay:
- "Rebooting… waiting for the server to come back"
- "This usually takes 30–90 seconds. Server tabs are paused until SSH reconnects."
- The server name and the sent time.
- A **Back to server list** button.
- If the last try needed a password: "The server answers. Enter the password to reconnect." with an **Enter the password to reconnect** button.

The watch owns reconnection while it is waiting or failed.

**Back**:
- "Server is back online", "Now running kernel <kernelAfter>", "back after <dur>".
- A **Check for updates** button. The header Check button does the same thing; the check also starts automatically when the watch turns back. Clicking clears the watch.

**Failed**:
- Headings:
  - `no_answer`: "The server has not answered for <dur>"
  - `not_rebooted`: "The server answers, but it has not restarted"
  - `login_refused`: "The server is back, but it refused the login"
- "Likely causes" lists, and a "What to do" line:
  - Check the provider console.
  - Run `systemctl list-jobs`.
  - Check the login on Home (Edit server).
- Rows: Address `user@ip:port`, Reboot sent, Attempts ("N, every 10 s"), Waited, Last try.
- "Last tries": lines `HH:MM:SS  #n  <try label> (detail)`. Try labels:
  - no_answer: "SSH port did not answer"
  - refused: "SSH port refused the connection"
  - not_found: "the server name did not resolve"
  - dial_failed: "SSH port answered, the login did not finish"
  - login_refused: "the server refused the login"
  - needs_password: "the login needs a password"
  - old_boot: "answered from the boot before the reboot"
  - read_failed: "connected, the boot read failed"
- Buttons: **Keep waiting** (restarts the window from now) and **Copy report**.

The watch is picked up again after an app restart if it is waiting or failed (`resume`).

### 5.6 Automatic security updates (drawer)

**Header chip**: "Auto updates On/Off".
- Tip when on: "<tool> · security updates daily at HH:MM server time" (or "around 06:00 (distro schedule)") + " · reboots when needed".
- Tip when off: "<tool> · <off reason>".

Clicking it opens the drawer and re-reads the state with the auto-only read (§5.6.1). That read runs `access: plain` (no sudo), timeout 20 s, label `os-updates-auto-read`:

```sh
{{PATH}}
LC_ALL=C; export LC_ALL
{{AUTO(apt|dnf|yum)}}
echo "---END---"
```

#### 5.6.1 Tool blocks (inside `---AUTO---`)

**apt (unattended-upgrades):**

```sh
echo "tool=unattended-upgrades"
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
if [ -f /etc/apt/apt.conf.d/52ctrlops-auto-updates ]; then echo "ours=yes"; sed -n 's|^// CtrlOps skips: |skips=|p' /etc/apt/apt.conf.d/52ctrlops-auto-updates | head -n 1; fi
[ -f /etc/systemd/system/apt-daily-upgrade.timer.d/ctrlops-window.conf ] && sed -n 's/^OnCalendar=\*-\*-\* \([0-9][0-9]:[0-9][0-9]\)$/window=\1/p' /etc/systemd/system/apt-daily-upgrade.timer.d/ctrlops-window.conf | head -n 1
if [ -d /run/systemd/system ] && command -v systemctl >/dev/null 2>&1; then
  echo "systemd=yes"
  printf 'timer=%s\n' "$(systemctl is-enabled apt-daily-upgrade.timer 2>/dev/null)"
  printf 'listsTimer=%s\n' "$(systemctl is-enabled apt-daily.timer 2>/dev/null)"
  systemctl show apt-daily-upgrade.timer -p LastTriggerUSec -p NextElapseUSecRealtime -p DropInPaths 2>/dev/null
systemctl show apt-daily-upgrade.service -p Result 2>/dev/null
else
  echo "systemd=no"
  [ -f /etc/cron.daily/apt-compat ] && echo "cron=yes"
fi
log=/var/log/unattended-upgrades/unattended-upgrades.log
[ -r "$log" ] && tail -n 200 "$log" | grep -E 'Starting unattended upgrades script|Packages that will be upgraded:|No packages found that can be upgraded unattended' | tail -n 6 | sed 's/^/log=/'
[ -f /var/run/reboot-required ] && printf 'rebootSince=%s\n' "$(stat -c %Y /var/run/reboot-required 2>/dev/null)"
dpkg-query -W -f='${db:Status-Abbrev} ${Package}\n' 2>/dev/null | awk '$1=="ii" {print $2}' | grep -E '^(mysql-server(-core)?(-[0-9.]+)?|mariadb-server(-core)?(-[0-9.]+)?|postgresql-[0-9]+|mongodb-server|redis-server|docker\.io|containerd|runc)$' | sort -u | head -n 12 | sed 's/^/skipCandidate=/'
for f in /etc/apt/apt.conf.d/20auto-upgrades /etc/apt/apt.conf.d/50unattended-upgrades; do head -n 6 "$f" 2>/dev/null; done | grep -Eio 'ansible managed|puppet|chef|salt' | head -n 1 | sed 's/^/managedMark=/'
if [ -d /run/systemd/system ] && command -v systemctl >/dev/null 2>&1; then for s in puppet chef-client salt-minion; do [ "$(systemctl is-active "$s" 2>/dev/null)" = active ] && echo "managedAgent=$s"; done; fi
```

**dnf (dnf-automatic / dnf5):**

```sh
echo "tool=dnf-automatic"
case "$(readlink -f "$(command -v dnf 2>/dev/null)" 2>/dev/null)" in */dnf5) echo "dnf5=yes" ;; esac
if rpm -q dnf-automatic >/dev/null 2>&1 || rpm -q dnf5-plugin-automatic >/dev/null 2>&1; then echo "installed=yes"; else echo "installed=no"; fi
if rpm -q dnf-plugins-core >/dev/null 2>&1 || rpm -q dnf5-plugins >/dev/null 2>&1; then echo "plugins=yes"; fi
if [ -f /etc/systemd/system/ctrlops-security-updates.service ]; then echo "ours=yes"; sed -n 's/^# CtrlOps skips: /skips=/p' /etc/systemd/system/ctrlops-security-updates.service | head -n 1; fi
[ -f /etc/systemd/system/ctrlops-security-updates.timer ] && sed -n 's/^OnCalendar=\*-\*-\* \([0-9][0-9]:[0-9][0-9]\)$/window=\1/p' /etc/systemd/system/ctrlops-security-updates.timer | head -n 1
grep -q '^ExecStartPost=/usr/local/sbin/ctrlops-reboot-if-needed' /etc/systemd/system/ctrlops-security-updates.service 2>/dev/null && echo "ourReboot=yes"
grep -q '^Environment=DNF_VAR_releasever=latest' /etc/systemd/system/ctrlops-security-updates.service 2>/dev/null && echo "latest=yes"
for f in /etc/dnf/automatic.conf $(ls /etc/dnf/automatic.conf.d/*.conf 2>/dev/null); do [ -r "$f" ] && awk -F= '/^\[/ {s=$0} s=="[commands]" && $1 ~ /^[[:space:]]*(apply_updates|upgrade_type|reboot)[[:space:]]*$/ {k=$1; v=$2; gsub(/[[:space:]]/, "", k); gsub(/^[[:space:]]+|[[:space:]]+$/, "", v); print "conf." k "=" v}' "$f"; done
if [ -d /run/systemd/system ] && command -v systemctl >/dev/null 2>&1; then
  echo "systemd=yes"
  for u in ctrlops-security-updates dnf-automatic-install dnf-automatic dnf5-automatic; do printf 'unit.%s=%s\n' "$u" "$(systemctl is-enabled "$u.timer" 2>/dev/null)"; done
  t=; for u in ctrlops-security-updates dnf-automatic-install dnf5-automatic dnf-automatic; do [ "$(systemctl is-enabled "$u.timer" 2>/dev/null)" = enabled ] && { t=$u; break; }; done
  if [ -n "$t" ]; then systemctl show "$t".timer -p LastTriggerUSec -p NextElapseUSecRealtime -p DropInPaths 2>/dev/null
systemctl show "$t".service -p Result 2>/dev/null; fi
else
  echo "systemd=no"
fi
rpm -qa --qf '%{NAME}\n' 2>/dev/null | grep -E '^(mysql-server|mariadb-server|postgresql-server|postgresql[0-9]+-server|redis|valkey|moby-engine|containerd|runc)$' | sort -u | head -n 12 | sed 's/^/skipCandidate=/'
for f in /etc/dnf/automatic.conf /etc/dnf/dnf.conf; do head -n 6 "$f" 2>/dev/null; done | grep -Eio 'ansible managed|puppet|chef|salt' | head -n 1 | sed 's/^/managedMark=/'
if [ -d /run/systemd/system ] && command -v systemctl >/dev/null 2>&1; then for s in puppet chef-client salt-minion; do [ "$(systemctl is-active "$s" 2>/dev/null)" = active ] && echo "managedAgent=$s"; done; fi
```

**yum (Amazon Linux 2, yum-cron; read-only):**

```sh
echo "tool=yum-cron"
if rpm -q yum-cron >/dev/null 2>&1; then echo "installed=yes"; else echo "installed=no"; fi
if command -v systemctl >/dev/null 2>&1; then echo "systemd=yes"; printf 'yumCron=%s\n' "$(systemctl is-enabled yum-cron 2>/dev/null)"; fi
[ -f /var/lock/subsys/yum-cron ] && echo "yumFlag=yes"
[ -r /etc/yum/yum-cron.conf ] && awk -F= '/^\[/ {s=$0} s=="[commands]" && $1 ~ /^[[:space:]]*(apply_updates|update_cmd)[[:space:]]*$/ {k=$1; v=$2; gsub(/[[:space:]]/, "", k); gsub(/^[[:space:]]+|[[:space:]]+$/, "", v); print "conf." k "=" v}' /etc/yum/yum-cron.conf
```

All three are followed by `{{SCHEDULED}}` (§5.2.1).

#### 5.6.2 Parsing the auto state

Lines are parsed as `key=value` pairs. For single values the **last** occurrence wins; `list=`, `log=` and `skipCandidate=` collect every occurrence.

**Common fields**:
- `ours` (key present)
- `window` (HH:MM)
- `skips` (space-separated)
- `foreignSchedule`: basenames from `DropInPaths` other than `ctrlops-window.conf`
- `lastRun` = `LastTriggerUSec` and `nextRun` = `NextElapseUSecRealtime`. Empty, `n/a` or `0` count as null.
- `lastResult` = `Result`
- `scheduled`: from `scheduled=` (busctl output such as `(st) "reboot" 1700000000000000`), read with `"([^"]*)"\s+(\d+)` → `{mode, at: µs/1000, byCtrlops: scheduledWhy starts with "CtrlOps"}`.
- `managedBy`: Puppet, Chef, Salt or Ansible, matched from managedAgent + managedMark.
- `tz`, `now`, `systemd` (yes / no / unknown)

**apt**:
- `installed`.
- `interval`: `uu` as a number, where `always` counts as 1. `upl` the same way.
- `enablePeriodic` from `enable`; `timer` and `listsTimer`.
- `offReason`:
  - not installed → `not_installed`
  - `enable == "0"` → `periodic_disabled`
  - interval < 1 → `interval_zero`
  - timer `masked` → `timer_masked`
  - timer `disabled` → `timer_disabled`
  - systemd=no and no cron → `no_runner`
- `on` = no offReason. `setBy` = `ctrlops` if `uuFile == 52ctrlops-auto-updates`, else `server`.
- **Scope**: each `list=` line matches `^Unattended-Upgrade::(Allowed-Origins|Origins-Pattern|Package-Blacklist):: "(.*)";$`. Every non-Blacklist origin is classified:
  - security label/archive (`-security`) → security
  - empty, or `*` origin/archive → "every source"
  - `-proposed(-updates)?` → "proposed updates"
  - `-updates` → "stable updates (-updates)"
  - `-backports` → "backports"
  - Debian/Ubuntu origin with a bare codename → "Debian point releases" (Debian) or ignore (Ubuntu)
  - Debian/Ubuntu origin with no archive → "every Debian / Ubuntu suite"
  - Otherwise the origin, site or label.

  Anything other than security or ignore makes the scope `wider`, with `extras`.
- `reboot` = the `reboot` value is yes/true/1/on. `rebootTime`. `blacklist`.
- `lastInstalled`: from `log=` lines; the count after "Packages that will be upgraded:", or 0 for "No packages found…".
- `rebootSince` (epoch seconds).

**dnf**:
- `dnf5`, `installed`, `plugins`, `latest`.
- `conf.apply_updates`, `conf.upgrade_type` (default `default`), `conf.reboot` (default `never`).
- Units: `unit.ctrlops-security-updates`, `unit.dnf-automatic-install`, `unit.dnf-automatic`, `unit.dnf5-automatic`.
- `on` = installed AND (our timer enabled, or `dnf-automatic-install.timer` enabled, or [apply_updates truthy AND (`dnf5-automatic.timer` or `dnf-automatic.timer` enabled)]) AND systemd ≠ no.
- `setBy` = `ctrlops` if ours, else `server` (serverUnit = that timer).
- `scope` = `security` if ours or `upgrade_type=security`, else `wider` ("all updates").
- `reboot` = ours ? `ourReboot` : `conf.reboot != never`.

**yum**:
- `on` = installed AND `yumCron=enabled` AND yumFlag (if systemd reported) AND apply_updates truthy.
- `scope` = security if `update_cmd=security`.
- Always **readOnly** (AL2 reached end of support).

#### 5.6.3 Drawer UI

- Title "Automatic security updates". Intro: "The server installs security updates by itself every day. It never reboots on its own unless you allow it."
- A "Uses <tool> on this server (<where>). <other> servers use <other tool>." line. "<tool> is not installed yet; Turn on installs it."

**State lines**:
- "On · set up by CtrlOps" / "On · set up on this server (<file>)" / "Off · …" (one per offReason). The off reasons read:
  - not installed
  - turned off on this server
  - "daily apt jobs are off on this server (APT::Periodic::Enable "0")"
  - the daily timer is disabled / masked
  - this server has no systemd
- warn: "This server's own settings also install: …"
- "Last run X · installed N packages" or "Last run X failed (result)"
- "Next X"
- warn: "Another drop-in also sets the schedule: …"
- warn: "A reboot has been pending for N days." (or "since today", or "A reboot is pending.")
- warn: "Reboot scheduled for in N min/h", with a **Cancel reboot** button.

**Form**:
- Switch "Install security updates automatically".
- "Every day at" time (HH:MM, default `03:00`), with "Server time (<tz>)". When on without our window: "Now around 06:00 (the distro's schedule). Saving sets this time."
- Switch "Reboot after the install when needed", hint "5 minutes after the install, with a warning to anyone logged in."
- **Skip** chips: the union of `skipCandidates` and the current skips. Note: "Skipped packages still show in this tab. Update them by hand in a quiet hour."
- The time, reboot and skip controls are disabled when off, read-only, server-managed (non-apt + setBy server) or running.

**"Tonight" line**:
- "Tonight: N security updates" (or "About N security updates tonight" if the last check is over 24 h old; or "Tonight: nothing is waiting right now").
- Plus " and <wider extras>" and " · restarts <labels>".

**Notes**:
- Managed by X: "Its next run may undo this change…"
- AL2 EOL.
- AL2023: "Installs security updates from the newest Amazon Linux 2023 release…"
- serverDnf: "Set up on this server outside CtrlOps (unit). CtrlOps can only turn it off…"
- Production + reboot: "Production servers usually reboot by hand."

**Production + turning reboot on**: requires typing the server name ("Type <name> to allow automatic reboots", tag "Production").

**Command preview**:
- "Runs as root (sudo) on the server, step by step; it stops at the first step that fails."
- "Changes: …" lists:
  - "writes 52ctrlops-auto-updates and ctrlops-window.conf"
  - "installs unattended-upgrades"
  - "turns on the daily timers"
  - "sets the switch to 0 in …"
  - "removes …"
  - "writes ctrlops-security-updates.service and .timer and …"
  - "removes CtrlOps's files"
  - "turns off <unit>"
- "Undo: Turn off here."

**Buttons**: Cancel, and a primary **Turn on** / **Turn off** / **Save changes** (when nothing changed: "No changes").

**Disabled reasons**:
- "The server is not connected."
- "Reading the server's settings…"
- "Amazon Linux 2 has reached end of support."
- "This server has no systemd; CtrlOps sets automatic updates through systemd timers."
- "Your login cannot use sudo on this server."
- "An update is running on this server."
- "Type the server name to allow automatic reboots."

**Plan kind**:
- `enable_auto`: off → on
- `disable_auto`: on → off
- `change_auto`: on → on with a different window, reboot or skips. This is not allowed when the state is server-set on dnf/yum.

#### 5.6.4 Change job (`kind: os-updates-auto`)

It runs through the job framework with `access = runAs`. The password comes from the drawer's draft or `resolveKnown()`; if neither exists, an inline sudo box shows "Changing automatic updates needs sudo on this server.".

**Follow**: every **1 s** for up to **15 min**. The current step label is taken from the last `==> STEP (\S+)` line:
- settings: "Writing the settings"
- window: "Setting the install window"
- refresh: "Refreshing package lists"
- install: "Installing the tool"
- timers: "Turning on the daily timers"
- service: "Writing the service"
- reboot: "Writing the reboot check"
- reload: "Reloading systemd"
- log: "Writing to the system log"
- verify: "Checking the server"
- wait: "Waiting for another package tool to finish"

**After success**: re-read the state up to 3 times, 1 s apart. The result must match: on + `setBy=ctrlops` + same window, reboot and skips; or off.
- On a mismatch: `state_mismatch` ("The settings were written, but the server still reports something else.", or "A later file overrides CtrlOps's: <uuFile>").
- Toasts:
  - "Automatic security updates are on"
  - "…are off"
  - "…saved"

**Job body**:

```sh
set -u
{{PATH}}
LC_ALL=C; export LC_ALL
WHO="CtrlOps (OS Updates > Automatic security updates) on $(date +%F), SSH user ${SUDO_USER:-$(id -un)}"
{{LOCK_WAIT — the same R= / pkg_busy / WAIT loop as §5.4.3, only when a step is "install"}}
rc=0
printf '==> STEP %s %s\n' <step> "$(date +%s)"
<run>
rc=$?
if [ "$rc" -ne 0 ]; then printf 'RESULT step=%s rc=%s\n' <step> "$rc"; exit "$rc"; fi
… (repeat per step; for apt "refresh" use the apt-get update retry loop) …
printf 'RESULT rc=0\n'
exit 0
```

**File writer** used by the steps (`<c>` is the comment prefix: `//` for apt conf, `#` otherwise):

```sh
{ [echo '#!/bin/sh'; ]printf '<c> Written by %s.\n' "$WHO"; cat <<'EOF'
<lines>
EOF
} > <file>
```

**apt on** (enable or change):
1. `settings` → `/etc/apt/apt.conf.d/52ctrlops-auto-updates`, with lines:
   ```
   // Overrides 20auto-upgrades and 50unattended-upgrades; those files are not changed.
   // To undo, delete this file and /etc/systemd/system/apt-daily-upgrade.timer.d/ctrlops-window.conf.
   // CtrlOps skips: <pkg pkg>                       (only if skips)
   APT::Periodic::Update-Package-Lists "<max(1,upl)>";
   APT::Periodic::Unattended-Upgrade "<max(1,interval)>";
   APT::Periodic::Enable "1";                         (only if it was "0")
   Unattended-Upgrade::Automatic-Reboot "true|false";
   Unattended-Upgrade::Automatic-Reboot-Time "+5";    (only if reboot)
   Unattended-Upgrade::Package-Blacklist { "<regex-escaped pkg>$"; ... };   (only if skips)
   ```
   Package blacklist entries are the package name with regex metacharacters escaped, plus `$`.
2. `window` →
   ```
   mkdir -p /etc/systemd/system/apt-daily-upgrade.timer.d
   ```
   then the writer to `.../ctrlops-window.conf` with:
   ```
   # Install window HH:MM server time. To undo, delete this file and run systemctl daemon-reload.
   [Timer]
   OnCalendar=
   OnCalendar=*-*-* HH:MM
   RandomizedDelaySec=0
   Persistent=false
   ```
3. If not installed:
   - `refresh` → `apt-get update`
   - `install` → `{{APTENV}} apt-get install -y -o DPkg::Lock::Timeout=120 unattended-upgrades`
4. `timers` → `systemctl unmask <masked of apt-daily.timer, apt-daily-upgrade.timer>`, then `systemctl enable --now <disabled-or-masked timers>`.
5. `reload` → `systemctl daemon-reload && systemctl restart apt-daily-upgrade.timer`.
6. `log` → `command -v logger >/dev/null 2>&1 && logger -t ctrlops 'OS Updates: automatic security updates on, window HH:MM server time, reboot after the install when needed|off, N skipped' || true`.

**apt off**:
1. `settings` → 52ctrlops-auto-updates with:
   ```
   // Overrides 20auto-upgrades; that file is not changed. To undo, delete this file.
   APT::Periodic::Unattended-Upgrade "0";
   ```
2. If a window file exists: `window` → `rm -f /etc/systemd/system/apt-daily-upgrade.timer.d/ctrlops-window.conf && systemctl daemon-reload && systemctl restart apt-daily-upgrade.timer`.
3. `log` (…"automatic security updates off").

**dnf on**:
1. `install` (if needed) → `dnf install -y [dnf-automatic] [dnf-plugins-core|dnf5-plugins]`. `dnf-automatic` is added if not installed and not dnf5; the plugin package is added if reboot is on and plugins are missing.
2. `settings` (not dnf5) → `/etc/dnf/ctrlops-automatic.conf`:
   ```
   # Used only by ctrlops-security-updates.service; /etc/dnf/automatic.conf is not changed.
   [commands]
   upgrade_type = security
   download_updates = yes
   apply_updates = yes
   [emitters]
   emit_via = stdio
   [base]                      (only if skips)
   excludepkgs = a,b           (only if skips)
   ```
3. `reboot`:
   - If reboot is on: write `/usr/local/sbin/ctrlops-reboot-if-needed` (first line `#!/bin/sh`), then `chmod 755 /usr/local/sbin/ctrlops-reboot-if-needed`:
     ```
     # Runs after ctrlops-security-updates.service and reboots in 5 minutes when the server needs a reboot.
     # Decides by what needs-restarting prints; anything else (no plugin, an error) never reboots.
     # To undo, Turn off automatic updates in CtrlOps.
     out=$(dnf -q --disablerepo='*' needs-restarting -r 2>&1)        # dnf5: dnf5 -q --disable-repo='*' needs-restarting -r
     case "$out" in *"Reboot is required"*) ;; *) exit 0 ;; esac
     exec /sbin/shutdown -r +5 "CtrlOps: reboot to finish automatic security updates"
     ```
   - Otherwise: `rm -f /usr/local/sbin/ctrlops-reboot-if-needed`.
4. `service` → `/etc/systemd/system/ctrlops-security-updates.service`:
   ```
   # To undo, Turn off in CtrlOps, or: systemctl disable --now ctrlops-security-updates.timer, then delete this file, /etc/systemd/system/ctrlops-security-updates.timer, /usr/local/sbin/ctrlops-reboot-if-needed and /etc/dnf/ctrlops-automatic.conf.
   # CtrlOps skips: a b          (only if skips)
   [Unit]
   Description=CtrlOps: install security updates (dnf-automatic | dnf5 upgrade --security)
   After=network-online.target
   [Service]
   Type=oneshot
   Nice=19
   IOSchedulingClass=2
   IOSchedulingPriority=7
   Environment=DNF_VAR_releasever=latest           (AL2023 only)
   ExecStart=/usr/bin/dnf-automatic /etc/dnf/ctrlops-automatic.conf --timer --installupdates
   #   dnf5: ExecStart=/usr/bin/dnf5 -y upgrade --security --refresh[ --exclude=a,b]
   ExecStartPost=/usr/local/sbin/ctrlops-reboot-if-needed     (only if reboot)
   ```
   For dnf5 the undo comment has no " and /etc/dnf/ctrlops-automatic.conf".
5. `window` → `/etc/systemd/system/ctrlops-security-updates.timer`:
   ```
   [Unit]
   Description=CtrlOps: security updates, window HH:MM server time
   [Timer]
   OnCalendar=*-*-* HH:MM
   RandomizedDelaySec=0
   Persistent=false
   [Install]
   WantedBy=timers.target
   ```
6. `reload` → `systemctl daemon-reload && systemctl enable ctrlops-security-updates.timer && systemctl restart ctrlops-security-updates.timer`.
7. `log`.

**dnf off**:
1. If ours: `settings` → `systemctl disable --now ctrlops-security-updates.timer; rm -f /etc/dnf/ctrlops-automatic.conf /etc/systemd/system/ctrlops-security-updates.service /etc/systemd/system/ctrlops-security-updates.timer /usr/local/sbin/ctrlops-reboot-if-needed && systemctl daemon-reload`.
2. If server-set: `timers` → `systemctl disable --now <serverUnit>`.
3. `log`.

**yum**: cannot be changed (read-only).

**Failure kinds**:
- The `RESULT step=X rc=N` line gives the step and exit code.
- `RESULT=lock_busy` → `lock_busy`.
- Else the classifier (§5.10). If that gives `other` and the output matches `Read-only file system|cannot create|Permission denied|No space left on device` → `write_failed`.

**Failure headings**:
- "Could not turn on / turn off / save automatic security updates"

**Extra cause/fix pairs**:
- write_failed: "A settings file could not be written on the server" / "Check that /etc is writable…"
- state_mismatch: "Another setting on the server wins over CtrlOps's"
- job_lost / interrupted: "The change stopped on the server before it finished" / "Try again; the server keeps the settings it already had."
- connection_lost
- no_systemd

**Cancel scheduled reboot**: a confirm titled "Cancel the scheduled reboot?" with "Runs sudo shutdown -c on the server. A reboot that updates still need will be asked for again in the reboot banner." and buttons **Cancel reboot** / **Keep it**.
- Script (`access = runAs`, timeout 20 s, label `os-updates-auto-cancel-reboot`):
  ```sh
  {{PATH}}
  shutdown -c
  ```
- Then re-read the auto state up to 3 times, 1 s apart, until `scheduled` is gone. Toast "The scheduled reboot was cancelled".

### 5.7 Ubuntu major release upgrade (in-app, Ubuntu only)

**Trigger**: the strip **Upgrade…** or the card **Upgrade to Ubuntu X…**. Opening the dialog immediately runs the **pre-check** (`access = runAs`, timeout 180 s, label `os-updates-release-precheck`):

```sh
{{PATH}}
LC_ALL=C; export LC_ALL
DEBIAN_FRONTEND=noninteractive; export DEBIAN_FRONTEND
echo "---OS---"
( . /etc/os-release 2>/dev/null; printf 'versionId=%s\ncodename=%s\n' "${VERSION_ID:-}" "${VERSION_CODENAME:-${UBUNTU_CODENAME:-}}" )
{{BUSY}}
{{REFRESH(apt-get update -q)}}
echo "---OFFER---"
if command -v do-release-upgrade >/dev/null 2>&1; then
  out=$(timeout 60 do-release-upgrade -c 2>&1); printf 'rc=%s\n' "$?"
  printf '%s\n' "$out" | tail -n 4 | sed 's/^/line=/'
else echo "missing=1"; fi
echo "---PENDING---"
sim=$(apt-get -s -o Debug::NoLocking=1 -o APT::Get::Always-Include-Phased-Updates=true dist-upgrade 2>/dev/null | awk '/^Inst /{print $2}')
printf 'count=%s\n' "$(printf '%s\n' "$sim" | grep -c .)"
printf '%s\n' "$sim" | grep . | head -n 500 | sed 's/^/pkg=/'
echo "---REBOOT---"
if [ -f /var/run/reboot-required ]; then echo "required=yes"; else echo "required=no"; fi
echo "---AUDIT---"
dpkg --audit 2>&1 | head -n 12
echo "---SPACE---"
df -Pk / /var /boot /tmp 2>/dev/null | awk 'NR > 1 && !seen[$6]++ {print "mount=" $6 " avail=" $4}'
echo "---HOLDS---"
apt-mark showhold 2>/dev/null | head -n 20
echo "---SOURCES---"
for f in /etc/apt/sources.list /etc/apt/sources.list.d/*.list; do
  [ -r "$f" ] && sed -n 's/^[[:space:]]*deb\(-src\)\{0,1\}[[:space:]]\{1,\}\(\[[^]]*\][[:space:]]\{1,\}\)\{0,1\}\([a-z+]*:\/\/[^[:space:]]*\).*/uri=\3/p' "$f"
done
for f in /etc/apt/sources.list.d/*.sources; do
  [ -r "$f" ] && awk 'BEGIN { RS = ""; FS = "\n" } { on = 1; u = ""; for (i = 1; i <= NF; i++) { if ($i ~ /^Enabled:[ \t]*[Nn]o/) on = 0; if ($i ~ /^URIs:/) { u = $i; sub(/^URIs:[ \t]*/, "", u) } } if (on && u != "") { n = split(u, a, /[ \t]+/); for (j = 1; j <= n; j++) if (a[j] != "") print "uri=" a[j] } }' "$f"
done
echo "---DOCKER---"
if command -v docker >/dev/null 2>&1; then printf 'running=%s\n' "$(docker ps -q 2>/dev/null | wc -l | tr -d ' ')"; fi
echo "---END---"
```

**Check rows** (`fail` blocks the upgrade; `warn` and `info` don't):
- **offer**:
  - pass: "Ubuntu offers Ubuntu X to this server" (requires `rc=0` and `New release 'X' available` in the `line=` lines)
  - fail: "Ubuntu does not offer X to this server right now"
  - missing: "do-release-upgrade is not installed (package ubuntu-release-upgrader-core)"
- **pending**: count > 0 → fail "N updates must be installed first", with action **Install N updates**. That action opens the apply confirm for those packages, with the phased flag.
- **reboot**: required → fail, with action "Reboot first…".
- **audit**: any dpkg --audit output → fail "…run sudo dpkg --configure -a in a terminal…".
- **busy**: a holder exists → fail "Another package tool is at work (holder)…".
- **space**, per mount except /tmp:
  - `/boot`: fail below 300 MB ("at least 300 MB is needed").
  - Others: fail below 2 GB, warn below 5 GB ("Only X free on M (5 GB or more is safer)").
  - Otherwise pass "X free on M".
- **holds**: warn "Held packages stay on their version: …" (from `apt-mark showhold`).
- **sources**: info "Will be switched off: <hosts>". These are hosts of `uri=` lines not matching `(^|\.)(ubuntu\.com|canonical\.com)$`.
- **docker**: warn "N containers stop during the upgrade and the reboot; those with a restart policy start again".

**Dialog**:
- Title "Upgrade <server> to Ubuntu X?" with the danger text.
- "What will happen":
  - Switch off third-party sources
  - Download and install (0.5–2 GB)
  - Keep config files (.dpkg-dist)
  - Remove obsolete packages
  - Extra version notes
  - Reboot, then check
- "Before the upgrade" check list with "N must be fixed · N warnings" or "All checks passed", and a **Check again** button.
- Command preview:
  ```
  [sudo ]do-release-upgrade -c && \
    [sudo ]DEBIAN_FRONTEND=noninteractive do-release-upgrade -f DistUpgradeViewNonInteractive
  # when the upgrade succeeded, CtrlOps reboots the server:
  [sudo ]systemd-run --on-active=3 systemctl reboot
  ```
- Two required ticks: "I have a snapshot or backup of this server from today" and "I can reach this server's console … if SSH does not come back".
- Type the version ("Type 24.04 to confirm"). Production servers must also type the server name.
- Confirm "Upgrade to Ubuntu X". Blocked reasons:
  - "Checking the server first…"
  - "The checks could not run. Check again."
  - "Fix N checks first"
  - "Tick both boxes first"
  - "Type the version to confirm"
  - "Type the server name to confirm"

**Job** (`kind: os-updates-release`, lock `os-updates`, store `osUpdatesReleaseJobs`). `{{TARGET}}` must match `^\d{2}\.\d{2}(\.\d+)?( LTS)?$` and is cut to `NN.NN`.

```sh
set -u
{{PATH}}
LC_ALL=C; export LC_ALL
{{LOCK_WAIT (same as §5.4.3, exit 75 on timeout)}}
sshd_above() {
  p=$PPID
  while [ "${p:-0}" -gt 1 ]; do
    case "$(cat /proc/$p/comm 2>/dev/null)" in sshd|sshd-session) return 0 ;; esac
    p=$(sed 's/.*) //' /proc/$p/stat 2>/dev/null | awk '{print $2}')
  done
  return 1
}
n=0
while sshd_above && [ "$n" -lt 60 ]; do sleep 1; n=$((n + 1)); done
printf 'SSHD=%s secs=%s\n' "$(sshd_above && echo above || echo waited)" "$n"
TARGET='{{TARGET}}'
OLDCODE=$( . /etc/os-release 2>/dev/null; echo "${VERSION_CODENAME:-none}" )
printf '==> STEP check %s\n' "$(date +%s)"
printf '%s\n' '$ [sudo ]do-release-upgrade -c'
out=$(do-release-upgrade -c 2>&1); rc=$?
printf '%s\n' "$out"
printf '==> END check rc=%s %s\n' "$rc" "$(date +%s)"
got=$(printf '%s\n' "$out" | sed -n "s/^New release '\([^']*\)' available.*/\1/p" | head -n 1)
if [ -z "$got" ]; then echo "RESULT=not_offered rc=$rc"; exit 3; fi
case "$got" in "$TARGET"|"$TARGET".*|"$TARGET "*) ;; *) echo "RESULT=target_changed got=$got"; exit 4 ;; esac
ML=/var/log/dist-upgrade/main.log
ml0=$( [ -r "$ML" ] && wc -l < "$ML" || echo 0 )
(
  i=0
  while [ "$i" -lt 900 ]; do
    l=$(tail -n +$((ml0 + 1)) "$ML" 2>/dev/null | grep -m 1 "DEBUG toupgrade:")
    if [ -n "$l" ]; then
      cnt() { tail -n +$((ml0 + 1)) "$ML" 2>/dev/null | grep -m 1 "DEBUG $1:" | grep -o "', '" | wc -l | awk '{print $1 + 1}'; }
      printf 'PLAN upgrade=%s install=%s remove=%s\n' "$(cnt toupgrade)" "$(cnt toinstall)" "$(cnt toremove)"
      break
    fi
    sleep 2; i=$((i + 1))
  done
) &
plan=$!
printf '==> STEP upgrade %s\n' "$(date +%s)"
printf '%s\n' '$ [sudo ]do-release-upgrade -f DistUpgradeViewNonInteractive'
DEBIAN_FRONTEND=noninteractive do-release-upgrade -f DistUpgradeViewNonInteractive < /dev/null
rc=$?
kill "$plan" 2>/dev/null
printf '==> END upgrade rc=%s %s\n' "$rc" "$(date +%s)"
printf '==> STEP verify %s\n' "$(date +%s)"
( . /etc/os-release 2>/dev/null; printf 'VERIFY VERSION_ID=%s\nVERIFY CODENAME=%s\n' "${VERSION_ID:-}" "${VERSION_CODENAME:-}" )
oldsrc=$(cat /etc/apt/sources.list /etc/apt/sources.list.d/*.list /etc/apt/sources.list.d/*.sources 2>/dev/null | grep -v '^[[:space:]]*#' | grep -c -w "$OLDCODE")
printf 'VERIFY OLDSRC=%s\n' "$oldsrc"
printf 'VERIFY AUDIT=%s\n' "$(dpkg --audit 2>/dev/null | grep -c .)"
grep -h "disabled on upgrade to" /etc/apt/sources.list /etc/apt/sources.list.d/*.list 2>/dev/null | grep -o '[a-z+]*://[^ ]*' | head -n 20 | sed 's/^/VERIFY DISABLED=/'
for f in $(find /etc/apt/sources.list.d -name '*.sources' -newer "$1/job.sh" 2>/dev/null); do
  awk 'BEGIN { RS = ""; FS = "\n" } { off = 0; u = ""; for (i = 1; i <= NF; i++) { if ($i ~ /^Enabled:[ \t]*[Nn]o/) off = 1; if ($i ~ /^URIs:/) { u = $i; sub(/^URIs:[ \t]*/, "", u) } } if (off && u != "") print "VERIFY DISABLED=" u }' "$f"
done
find /etc -xdev -name '*.dpkg-dist' -newer "$1/job.sh" 2>/dev/null | head -n 30 | sed 's/^/VERIFY DPKGDIST=/'
printf '==> END verify rc=0 %s\n' "$(date +%s)"
now=$( . /etc/os-release 2>/dev/null; echo "${VERSION_ID:-}" )
audit=$(dpkg --audit 2>/dev/null | grep -c .)
case "$now" in "$TARGET"*) moved=yes ;; *) moved=no ;; esac
if [ "$rc" -eq 0 ] && [ "$moved" = yes ] && [ "$audit" -eq 0 ]; then echo "RESULT=done rc=0"; exit 0; fi
[ "$rc" -eq 0 ] && rc=1
if [ "$moved" = yes ] || [ "$oldsrc" -eq 0 ] || [ "$audit" -gt 0 ]; then echo "RESULT=half rc=$rc"; exit "$rc"; fi
echo "RESULT=refused rc=$rc"
exit "$rc"
```

**Progress**: the steps are check, download, install, cleanup, verify, reboot, with weights 5, 15, 55, 10, 5, 10.
- `==> STEP upgrade` → download running.
- The first `Preparing to unpack|Unpacking|Setting up|Selecting previously unselected|(Reading database` → install running.
- `Purging configuration files for` → cleanup.
- `Setting up` lines count as the "set up" total. The plan total comes from the `PLAN` line.
- `VERIFY KEY=VALUE` lines, `SSHD=`, and `RESULT=(\w+)( rc=N)?( got=X)?`.
- A "stalled" notice appears when there has been no output for 10 min (re-checked every 30 s).
- Log title: "`<user>@<server> · do-release-upgrade`". Footer: "Keep the server powered on. You can close CtrlOps; the upgrade keeps running on the server."

**Result**:
- `done`: the app automatically sends the reboot (§5.5 steps 1–2) and starts a watch with a **10-minute** window, trigger `job`. The result screen lists "Third-party sources switched off" (VERIFY DISABLED) and "New config files saved next to yours (.dpkg-dist)".
- `not_offered` / `target_changed` / `refused` / `lock_busy`: "The upgrade did not start — Nothing on the server changed."
- `half`: "The upgrade stopped half way…", with recovery steps:
  - `sudo dpkg --configure -a`
  - `sudo apt -f install`
  - `sudo do-release-upgrade`
  - Logs in `/var/log/dist-upgrade/`
- `failed`.
- `lost`.

### 5.8 "What this update will fix" (change notes / CVEs)

Every row has a cell:
- Skeleton while loading.
- "Will fix N CVEs" plus a severity pill (rpm only).
- The first fix text.
- "Details".
- "Notes did not load".
- "—" with the tip "No change notes for this update".

Clicking opens a drawer:
- Title "What this update will fix"; pkg `current → next`.
- Chips: type, severity, advisory (+N more), "Published <date>".
- A "Fixes" list (max 30 lines, up to 3 CVEs each, linking to `https://nvd.nist.gov/vuln/detail/<CVE>` via the external opener).
- "Needs a reboot to take effect."
- Collapsible "Full change notes" with copy ("Only the newest lines are shown here." when cut).
- Source line: "Source: Ubuntu changelog", "…read from the package file", " of <kernel pkg>", or "Source: Rocky Linux advisory".
- Failure explanations: network / tls / timeout / too_large / connection / other, each with a cause and fix. The command shown is `apt-get changelog <pkg>=<ver>`. Buttons **Retry** and **Close**.

**rpm (dnf/yum)**: built locally from `ADVISORYINFO`; no extra remote call.
- Blocks are separated by `={10,}` lines. Fields are `Update ID|Name`, Title, Type, Severity, Issued, Updated, Description (continuations are `  : …`).
- The fixes come from description bullets, or `CVE-…:` splits.

**apt**: loaded remotely. Security rows are queued **automatically** once listed; other rows load when opened.
- Kernel packages (`^linux-(?!libc-dev$|firmware$|base$)`) are batched 4 per call; others 1 per call.
- The queue pauses while a check, apply, release run or reboot watch is active. A network failure stops the auto-queue.
- Results are cached in memory (2000 entries) per `connId|name|next`.
- Call: `access: plain`, timeout 150 s, label `os-updates-notes`.

`{{NOTE_ONE_LINES}}` is one line per package: `note_one <name> '<next>' '<current or "">' '<kernelCut or "">'`. Versions must match `^[A-Za-z0-9.+~:-]{1,128}$`. `kernelCut`: `^(\d+\.\d+\.\d+)\.(\d+)\.` becomes `$1-$2.99999999`.

```sh
{{PATH}}
LC_ALL=C; export LC_ALL
W=$(mktemp -d 2>/dev/null) || { echo "---NOTESFAILED---"; echo "mktemp failed"; exit 1; }
trap 'rm -rf "$W"' EXIT

kernel_pkg() {
  q=$1; i=0
  while [ $i -lt 3 ]; do
    deps=$(for p in $q; do apt-cache show "$p" 2>/dev/null | sed -n 's/^Depends: //p' | head -n 1; done | tr ',' '\n' | sed 's/([^)]*)//g; s/|.*//; s/[[:space:]]//g' | grep '^linux-' | grep -v '^linux-firmware' | sort -u | head -n 8)
    [ -z "$deps" ] && break
    for d in $deps; do
      s=$(apt-cache show "$d" 2>/dev/null | sed -n 's/^Source: \([^ ]*\).*/\1/p' | head -n 1)
      [ -n "$s" ] && [ "$s" != "$d" ] || continue
      case "$s" in linux-meta*|linux-signed*|linux-firmware*) ;; linux|linux-*) echo "$d"; return 0 ;; esac
    done
    q=$deps; i=$((i + 1))
  done
  v=${1#*=}
  apt-cache show "linux-libc-dev=$v" >/dev/null 2>&1 && echo "linux-libc-dev=$v"
}
from_package() {
  sz=$(apt-cache show "$1" 2>/dev/null | sed -n 's/^Size: //p' | head -n 1)
  [ "${sz:-0}" -le 41943040 ] || { echo "too_large size=$sz" >>"$W/err"; return 1; }
  ( cd "$W" && timeout 120 apt-get -q download "$1" >/dev/null 2>>"$W/err" ) || return 1
  f=$(ls "$W"/*.deb 2>/dev/null | head -n 1); [ -n "$f" ] || return 1
  p=$(dpkg-deb --fsys-tarfile "$f" 2>>"$W/err" | tar -t 2>/dev/null | grep -m 1 '^\./usr/share/doc/[^/]*/changelog\.Debian\.gz$')
  [ -n "$p" ] || { echo "no changelog.Debian.gz in the package" >>"$W/err"; rm -f "$f"; return 1; }
  dpkg-deb --fsys-tarfile "$f" | tar -xO "$p" | gzip -dc >"$2" 2>>"$W/err"; r=$?
  rm -f "$f"; [ $r -eq 0 ] && [ -s "$2" ]
}
note_one() {
  n=$1; v=$2; cut=$3
  echo "---NOTE---"
  echo "---META---"
  printf 'name=%s\nversion=%s\n' "$n" "$v"
  t="$n=$v"
  src=$(apt-cache show "$t" 2>/dev/null | sed -n 's/^Source: \([^ ]*\).*/\1/p' | head -n 1)
  printf 'source=%s\n' "${src:-$n}"
  case "$src" in linux-meta*|linux-signed*)
    k=$(kernel_pkg "$t"); [ -n "$k" ] && { t=$k; cut=$4; printf 'kernel=%s\n' "$k"; } ;;
  esac
  info=$(apt-cache show "$t" 2>/dev/null | sed -n '1,/^$/p')
  ts=$(printf '%s\n' "$info" | sed -n 's/^Source: \([^ ]*\).*/\1/p' | head -n 1)
  tv=$(printf '%s\n' "$info" | sed -n 's/^Version: //p' | head -n 1)
  key=$(printf '%s_%s' "${ts:-${t%%=*}}" "${tv:-${t#*=}}" | tr -c 'A-Za-z0-9.+~_-' '_')
  : >"$W/err"; s0=$(date +%s); via=changelog
  if [ -s "$W/c_$key" ]; then rc=0; via=$(cat "$W/v_$key" 2>/dev/null)
  else
    timeout 90 apt-get -q changelog "$t" >"$W/c_$key" 2>"$W/err"; rc=$?
    if [ $rc -ne 0 ] && grep -q '404 *Not Found' "$W/err"; then
      from_package "$t" "$W/c_$key" && { rc=0; via=package; }
    fi
    if [ $rc -eq 0 ]; then echo "$via" >"$W/v_$key"; else rm -f "$W/c_$key"; fi
  fi
  printf 'rc=%s\nvia=%s\nsecs=%s\ncut=%s\n' "$rc" "$via" "$(( $(date +%s) - s0 ))" "$cut"
  echo "---ERR---"
  grep -v '^Ign:' "$W/err" | tail -n 8
  echo "---LOG---"
  [ -s "$W/c_$key" ] && awk -v cut="$cut" -v maxl=1200 '
function newer(v) {
  if (cut == "" || v !~ /^[A-Za-z0-9.+~:-]+$/) return 1
  return system("dpkg --compare-versions \047" v "\047 gt \047" cut "\047") == 0
}
/^[A-Za-z0-9][A-Za-z0-9+.-]* \([^ )]+\)/ { v = $2; gsub(/[()]/, "", v); if (!newer(v)) exit; e++ }
e == 0 { next }
/^ -- / && date == "" { date = $0 }
{
  if (l < maxl) { print; l++ } else cutoff = 1
  s = $0
  while (match(s, /CVE-[0-9][0-9][0-9][0-9]-[0-9][0-9][0-9][0-9]+/)) { c[substr(s, RSTART, RLENGTH)] = 1; s = substr(s, RSTART + RLENGTH) }
}
END { if (cutoff) print "---CUT---"; print "---CVES---"; for (k in c) print k; printf "entries=%d\n", e; if (date != "") print "trailer=" date }' "$W/c_$key"
  return 0
}
{{NOTE_ONE_LINES}}
echo "---END---"
```

**Parsing**: split the output on `^---NOTE---$`. In each part, read the sections META, ERR, LOG, CUT and CVES.

**rc ≠ 0**:
- `too_large` → failed.
- `changelog:/` or `Changelog unavailable` with no host → empty (`unpublished`).
- `404 Not Found` → empty.
- rc 124 → `timeout`.
- Certificate errors → `tls`.
- DNS or connect errors → `network`.
- Otherwise `other`.

**rc = 0**: parse the Debian changelog.
- Entry header: `^([A-Za-z0-9][A-Za-z0-9+.-]*) \(([^ )]+)\)\s*(.*)$`.
- Items: `  * …`, with sub-bullets `    - …`.
- Dates: ` -- … <…>  Day, D Mon YYYY`.
- Keep entries newer than the installed version (Debian version compare). None → empty (`no_newer`).
- Fixes are the items or sub-items containing CVE ids. The text is cleaned:
  - Strip the `SECURITY UPDATE:` prefix.
  - Strip `(LP: #…)` and CVE parentheses.
  - Truncate to 220 characters.
- For non-kernel packages, also add the non-CVE items except "Non-maintainer upload / Team upload / No-change rebuild / Rebuild against / Upload to".
- The CVE union also includes the awk `CVES` list.

### 5.9 Polling, timers and timeouts (summary)

| What | When / interval | Timeout |
|---|---|---|
| Detect + check | Once per connection id when the tab is active and connected; then on demand (Check, Retry, after an apply finishes, when the reboot watch reports back) | detect 30 s, check 240 s |
| Relative-time refresh | every 30 s while the tab is active | – |
| Job follow (apply / release) | 1 s visible, 5 s hidden, 0 s after a full 64 KiB chunk | 30 s per call |
| Find runs from elsewhere | on connect when no local job exists | 30 s |
| Sidebar "running" check | every 15 s while a stored job is unfinished and no tab follows it | 20 s |
| Auto-updates change follow | every 1 s, up to 15 min | 30 s per call |
| Auto state read | when the drawer opens; after a save (×3, 1 s apart) | 20 s |
| Cancel scheduled reboot | on click; re-read ×3, 1 s apart | 20 s |
| Release pre-check | when the dialog opens / Check again | 180 s |
| Release "stalled" ticker | every 30 s (notice after 10 min with no output) | – |
| Reboot watch | first try 10 s after send, then every 10 s; window 5 min (10 min after a major upgrade) | read 10 s (+2 s), send 30 s |
| Change notes (apt) | auto for security rows, 1 package per call (kernel 4) | 150 s |
| On-server lock wait (inside jobs) | `pkg_busy` polled every 2 s, gives up after 120 s → exit 75 | – |
| apt-get update lock retry (inside jobs) | 3 s, up to 40 retries | – |
| Job folder cleanup (on server) | at each launch: removes finished or dead job dirs older than 1440 min | – |

### 5.10 Error classifier (shared)

Test, in order, against the relevant output (the first match wins; anything else is `other`):

1. `no_sudo`: `is not in the sudoers file|not allowed to execute|may not run sudo|afraid I can'?t do that|is not allowed to run sudo` (i)
2. `sudo_password_wrong`: `incorrect password attempt|incorrect authentication attempt|Sorry, try again|Authentication failed` (i)
3. `sudo_password_needed`: `a password is required|interactive authentication is required|authentication is required|no tty present and no askpass|a terminal is required` (i)
4. `lock_busy`: `Could not get lock|Unable to acquire the dpkg frontend lock|is another process using it|Waiting for process with pid|Another app is currently holding the yum lock|waiting for (the )?(dpkg|rpm|yum|dnf)? ?lock` (i)
5. `dpkg_interrupted`: `dpkg was interrupted` (i)
6. `disk_full`: `No space left on device|Disk quota exceeded|You don't have enough free space|not enough free (disk )?space|Disk Requirements` (i)
7. `gpg`: `NO_PUBKEY|GPG check FAILED|EXPKEYSIG|KEYEXPIRED|GPG error|is not signed|signatures? (couldn't be verified|were invalid)|Public key for .* is not installed|The GPG keys listed for the .* repository` (i)
8. `repo_eol`: `does not have a Release file|no longer has a Release file|404\s+Not Found|Status code: 404|Cannot find a valid baseurl|repository .* no longer` (i)
9. `network`: `Could not connect to|Temporary failure resolving|Could not resolve|Failed to fetch|Connection timed out|Curl error|Cannot download repomd\.xml|Failed to download metadata|Network is unreachable|Connection refused|Some index files failed to download` (i)
10. `broken_deps`: `Unable to satisfy dependencies|unmet dependencies|Conflicts:|held broken packages|conflicting requests|Depends:.*but it is not going to be installed|nothing provides|Depsolve Error|^\s*Problem: ` (im)
11. `timeout`: `command timed out|timed out after|\btimeout\b` (i)

**Cause / "What to do" texts**:
- network: "The package mirror did not answer" / "Check the server's internet access and DNS, then try again."
- detect_incomplete: "The server ended the read before it finished" / "Open the terminal on this server and check that a command such as `ssh user@server uname -s` answers at once, then try again."
- shell_startup: "A shell start-up file of this login stopped the command: exit code 142 means it was ended by a timer (SIGALRM)…" / "Look at this login's start-up files (~/.bashrc, ~/.bash_profile, /etc/bashrc, /etc/profile.d/*.sh) for a line that reads input, sets TMOUT or ends the session…"
- repo_eol: "This OS release no longer gets updates from its mirror" / "Move the server to a supported release, or point it at an archive mirror."
- gpg: "A repository's signing key is missing or changed" / "Import the repository's current key, or disable that repository."
- dpkg_interrupted: "A previous install was interrupted and left the package database half-configured" / "Run `sudo dpkg --configure -a` in the terminal, then check again."
- disk_full: "Not enough disk space on the server" / "Free some space (for example `sudo apt-get clean`), then check again."
- broken_deps: "A package conflict needs a manual fix" / "Fix the conflict in the terminal (`sudo apt-get -f install` or `dnf distro-sync`), then check again."
- timeout: "The server did not answer in time" / "The check can take a few minutes on a slow mirror. Try again."
- lock_busy: "Another update is running on this server" / "Wait until the other update ends, then try again."

### 5.11 Tauri invokes used by OS Updates

| invoke | args | purpose |
|---|---|---|
| `ssh_execute_private_command_with_stdin` | `{ sessionId: "instance-<tab>_updates", command, stdin, timeoutMs }` | every remote script (§5.0.1) |
| `get_session_sudo_password` | `{ sessionId }` | the last fallback for the sudo password |
| `probe_host_reachable` | `{ host: ipAddress, port: port \|\| 22 }` | reboot watch, when not connected and no proxyCommand |
| `open_external_link` | `{ url }` | guide, release-notes and NVD links (via the app's `openExternal`) |

The reboot watch reconnects through the app's normal reconnect flow (`reconnect({ask, quiet: true, trigger: "reboot", attempt})`), which belongs to the connection/session spec. Analytics calls (`OS Updates Action Performed`) are omitted.

## 6. Server header bar

This is the top bar of a server tab. It's a drag region in the window chrome, laid out left to right:

* **Left side:**
  1. Back button (tooltip "Back to servers").
  2. A divider.
  3. The app icon.
  4. Server name: `serverName || ipAddress`, truncated, with the full value as the tooltip.
  5. A second line in mono: `username@ip`, followed by:
     * a copy button (tooltip "Copy user@ip", changing to "Copied" for 1.6 s)
     * the **role badge** (SUDO / STANDARD / RESTRICTED)
     * the **type pill**, showing `connection.type || connection.tag`. When that's an array, only the first value is shown. Colors: production/prod green, staging purple, development/dev gray, anything else sky blue.
* **Right side** (hidden below 1100 px window width, except the status chip):
  * A two-line column: server date/time + timezone; under it the session duration and the latency.
  * A divider, the **status chip**, and a **Reconnect** button.

The values (date, duration, latency) are 11.5 px mono with tabular numbers, white at 50% opacity, each with a small icon: calendar, clock, activity.

### 6.1 Role badge ("SUDO")

The role is detected once per connection, when the status becomes `connected`. It re-runs when the user asks for a retry and resets on disconnect. It runs on the main `sessionId`.

The password used for the probe is the first available of: `connection.sudoPassword`, `connection.password`, `invoke("get_session_sudo_password", {sessionId})`.

* **No password:** `ssh_execute_command` with this command:
```bash
sh -c 'export PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/sbin:/usr/bin:/bin:$PATH"; echo "##ROLEGRP|$(id -nG 2>/dev/null)"; if [ "$(id -u)" -eq 0 ]; then echo "##AUDITELEV|root|uid0"; else __AUDIT_F=/etc/shadow; [ -e "$__AUDIT_F" ] || __AUDIT_F=/etc/master.passwd; [ -e "$__AUDIT_F" ] || __AUDIT_F=/etc/sudoers; if sudo -n head -c1 "$__AUDIT_F" >/dev/null 2>&1; then echo "##AUDITELEV|sudo|nopass"; else echo "##AUDITELEV|none|needpw"; fi; fi'
```
* **With a password:** `ssh_execute_command_with_stdin` with `stdin = "<pw>\n"`:
```bash
sh -c 'export PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/sbin:/usr/bin:/bin:$PATH"; echo "##ROLEGRP|$(id -nG 2>/dev/null)"; if [ "$(id -u)" -eq 0 ]; then echo "##AUDITELEV|root|uid0"; else __AUDIT_F=/etc/shadow; [ -e "$__AUDIT_F" ] || __AUDIT_F=/etc/master.passwd; [ -e "$__AUDIT_F" ] || __AUDIT_F=/etc/sudoers; IFS= read -r __AUDIT_PW; if sudo -n head -c1 "$__AUDIT_F" >/dev/null 2>&1; then echo "##AUDITELEV|sudo|nopass"; elif [ -n "$__AUDIT_PW" ] && printf '\''%s\n'\'' "$__AUDIT_PW" | sudo -S -p '\'''\'' head -c1 "$__AUDIT_F" >/dev/null 2>&1; then echo "##AUDITELEV|sudo|password"; else echo "##AUDITELEV|none|rejected"; fi; fi'
```

The probe proves real elevation by reading one byte of a root-only file (`/etc/shadow`, falling back to `/etc/master.passwd`, then `/etc/sudoers`) through sudo.

**Parsing.** Use stdout, plus `"\n" + stderr` when stderr exists.

1. Both markers `##AUDITELEV|` and `##ROLEGRP|` must be present. Otherwise the probe failed: status `error`, role null, and no badge is shown.
2. Elevation: match `/##AUDITELEV\|(root|sudo|none)(?:\|([a-z]+))?/`. That gives `elevation` and `reason`: uid0, nopass, password, needpw, or rejected.
3. Groups: match `/##ROLEGRP\|([^\n]*)/` and split on whitespace into a set.
4. Classify the role:
   * elevation `root` or `sudo` → role `sudo`, verified = true
   * else, if the groups include any of `sudo`, `wheel`, `admin` → role `sudo`, verified = false
   * else, if the groups include both `adm` and `systemd-journal` → role `restricted`, verified = true
   * else → role `standard`, verified = true
   * if the groups couldn't be read → role `standard`, verified = false
5. If `reason === "rejected"` and the connection has a saved `sudoPassword`, set the flag `savedSudoRejected` so the app can tell the user the saved sudo password is wrong.

**Badge rendering.** A small pill with a dot. The label is shown uppercase through CSS. Tooltip placement is bottom.

| role | label | color | tooltip (verified / not verified) |
|---|---|---|---|
| sudo | Sudo | `#dc2626` (rgb 220,38,38) | "Admin - this login can run any command with sudo. Proven on connect." / "In a sudo group, but elevation was not proven on this connection. Actions that need it will still ask for a password." |
| standard | Standard | `#35b729` | "A normal login - no admin and no blanket log access. Reaches its own files and whatever is shared with it." / "No admin detected. The group check was inconclusive, so this is the safe assumption - the real limit is still whatever the server allows." |
| restricted | Restricted | `#4b5563` | "Log only - reads logs and whatever has been shared with it. No admin." |

Pill styling: background `rgba(rgb,0.12)`, border `rgba(rgb,0.32)`, font 10.5 px semibold uppercase. Other features read the role too; for example, the Logs viewer allows a sudo retry when the elevation is root or the role is sudo.

### 6.2 Server date/time + timezone

This is fetched **once** each time the connection becomes `connected`, with `ssh_execute_command` on the main `sessionId`:

```bash
tz=$(timedatectl show -p Timezone --value 2>/dev/null); [ -n "$tz" ] || tz=$(date +%Z); printf '%s|%s' "$(date '+%Y-%m-%dT%H:%M:%S')" "$tz"
```

**Parsing.**

1. Trim stdout and split on `|` into `[wall, tz]`.
2. `wallMs = Date.parse(wall + "Z")`. The server's local wall clock is treated as if it were UTC. That's a trick so the next step prints the server's own local time.
3. Store `{wallMs, fetchedAt: now, timezone: tz.trim()}`.

**Display.**

* Value: `new Date(wallMs + (Date.now() - fetchedAt))` formatted with `{timeZone:"UTC", month:"short", day:"numeric", year:"numeric", hour:"2-digit", minute:"2-digit", second:"2-digit", hourCycle:"h23"}` in `en-US`. Example: `Dec 14, 2026, 13:05:09`.
* The timezone (for example `Asia/Kolkata`, or `UTC`) comes after it as a dimmer suffix. Tooltip: "Server date & time (<tz>)".
* The clock ticks locally because the header re-renders every second (see 6.3). There's no re-sync, so any drift since the fetch is not corrected.
* The whole line is hidden while there's no value: before the fetch completes, or if it failed. Failures are silent.

### 6.3 Session duration timer

* `connectedAt` is set the first time the status becomes `connected` (`connectedAtRef ||= Date.now()`). It's reset to `Date.now()` after each successful reconnect, and to null while a reconnect is dialing.
* A 1-second `setInterval` computes `elapsed = Date.now() - connectedAt`.
* Format:
  * under 1 h: `"<m>m <ss>s"`, for example `4m 07s`
  * otherwise: `"<h>h <mm>m"`, for example `2h 05m`
  * `"-"` when elapsed is 0 or there's no connectedAt
* Tooltip: "Session duration".

### 6.4 Latency

* While the status is `connected`: measure immediately, then every **30 s**. Each measurement is `t0 = Date.now(); await invoke("ssh_execute_command", {sessionId, command: "true"}); latency = Date.now() - t0`. Errors are ignored.
* This is the full app-level round trip (IPC + SSH exec channel open + run + close), not an ICMP ping.
* Display `"<n>ms"`, or `"-"` when null. Tooltip: "Round-trip latency".
* Latency is reset to null when a reconnect starts.
* The same hook also counts authorized keys once per connection: `grep -c '^ssh-\|^ecdsa-\|^sk-' ~/.ssh/authorized_keys 2>/dev/null || echo 0` (parse as an int, 0 on failure). That value isn't shown in the header.

### 6.5 Status chip

A pill showing a 7 px dot and a label. The background is the status color at 8% alpha and the border is the same color at 20% alpha. The label is hidden below 1100 px.

Which status applies, in priority order:

1. `notResponding`: the OS-Updates reboot watch failed (the server didn't come back after a reboot; see section 5).
2. `reconnecting`: the auto-reconnect controller is dialing or waiting, or the reboot watch is waiting.
3. Otherwise, the connection status.

| key | label | color | dot |
|---|---|---|---|
| connected | CONNECTED | `#35b729` | glow `0 0 8px <color>aa` |
| connecting | CONNECTING | `#3b82f6` | pulse (1.5 s ease-in-out) |
| disconnected | DISCONNECTED | `#ef4444` | |
| error | ERROR | `#ef4444` | |
| reconnecting | RECONNECTING | `#f59e0b` | pulse |
| notResponding | NOT RESPONDING | `#ef4444` | |
| (other) | UNKNOWN | `#6b7280` | |

* **[Reconnect]** (primary, small) appears only when the status is `disconnected` and neither the auto-reconnect controller nor the reboot watch owns reconnection.
* While the reboot watch is waiting, the header is `inert`.

### 6.6 Health / keepalive (`ssh_session_health`)

This is a singleton monitor (`window._appSessionMonitor`). A session is registered (`start(sessionId)`) when its SSH connection is established, and unregistered on disconnect.

**Probe.**

* Call `invoke("ssh_session_health", { sessionId })`, racing a **15 s** client timeout ("Health check did not return").
* The result is `{ state, errorKind, message, ms }`.
* `state` must be one of: `alive`, `busy`, `dead`, `missing`, `timeout`, `error`. Any other value counts as `error`.
* If the call throws: the client timeout counts as `timeout`; anything else counts as `error`.
* Only one probe per session can be in flight. Concurrent checks share it.

**When checks run.**

| trigger | reason | when |
|---|---|---|
| heartbeat | `heartbeat` | every **45 s** per session |
| visibility | `visible_check` | the document becomes visible; at most once per 10 s across all sessions |
| network back | `online_check` | the `online` window event |
| wake from sleep | `wake_check` | a 10 s ticker sees a gap larger than 10 s + 80 s (the machine slept); all sessions are checked |
| command error | `command_error` | any feature can ask for a check after a command fails |

Checks are skipped while `navigator.onLine === false`.

**Verdict.** Each session keeps strike counters `{timeouts, errors}`.

| state | verdict | strikes |
|---|---|---|
| alive | HEALTHY | reset both counters |
| busy | WAIT | unchanged |
| dead, missing | LOST | — |
| timeout | timeouts+1; at 3 → LOST, otherwise RECHECK (re-probe in **5 s**) | |
| error (or anything else) | errors+1; at 3 → LOST, otherwise WAIT | |

A session is usable when its state is `alive` or `busy`.

**On LOST.**

1. Unregister the session.
2. Emit `sessionLost({sessionId, reason, state, errorKind, error, afterSleep, timestamp})`. `afterSleep` is true if a sleep gap was seen in the last 120 s.
3. The tab's connection status goes to `disconnected` and the auto-reconnect controller starts.

**Auto-reconnect controller.**

* Phases: `idle`, `retrying`, `waitingNetwork`, `needsPassword`, `stopped`, `gaveUp`.
* Policy:
  * gaps between tries: **2 s, 5 s, 10 s, 20 s**, ±20% jitter
  * at most **5 tries**
  * total budget **180 s**
  * if the network is offline, wait for the `online` event before trying
* Each try:
  1. `ssh_disconnect` (waits at most 2 s).
  2. `ssh_connect { sessionId, config: { host: ipAddress, username, privateKey: pemKeyPath||null, keyPassword, password, port: port||22, proxyCommand||null } }` with a **130 s** timeout.
* Retry rules:
  * Auth or keyfile errors (`errorType` in `auth`, `authentication`, `keyfile`) are not retried; the controller goes to `gaveUp`.
  * If the connection needs a password and none is saved, the phase is `needsPassword` and a password prompt opens:
    * password: title "Password required to reconnect", placeholder "SSH password"
    * key password: title "Key password required to reconnect", placeholder "Key password"
* Dials to the same host:port are queued, and the active tab goes first.
* On success: toast "Reconnected" (or "Reconnected successfully" for the legacy path), reset `connectedAt`, re-register health monitoring, and dispatch the window event `ctrlops-session-restored {sessionId}`.

Banner text below the header, by phase:

| phase | text | button |
|---|---|---|
| manual dial | "Reconnecting to <server>…" | |
| waitingNetwork | "Connection to <server> was lost. It reconnects when the network is back." | |
| retrying, dialing | "Connection to <server> was lost. Reconnecting… (try i of 5)" | |
| retrying, waiting | "Connection to <server> was lost. Next try in N s." | [Reconnect now] |
| needsPassword | "Connection to <server> was lost. Enter the password (or key password) to reconnect." | [Reconnect] |
| gaveUp | "Could not reconnect to <server>." | [Reconnect], details |
| stopped | "Not connected to <server>." | [Reconnect] |

### 6.7 Other periodic work while connected (for completeness)

* A usage-analytics heartbeat every 300 s. Rigs doesn't need it.
