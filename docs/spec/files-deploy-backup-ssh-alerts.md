# Rigs spec — Files, Deployments, Backup, SSH Management, Alerts

How CtrlOps implements five per-server sections, written so Rigs can be built from it directly. This came from static analysis of the CtrlOps frontend bundles (minified React, pretty-printed). No server was contacted. Paths and line numbers refer to the pretty-printed bundles (`InstanceDetailsPage-BYSULllB.js`, `index-CdPzdaog.js`, `useBackupTracking-Cid1uwNq.js`, `useServerAlertJobs-BVFMWv_E.js`, `useCronChannels-CJrNHzVe.js`, `cronErrors-Dsr3b3Iq.js`, etc.). AI features, plan limits/upsells and analytics events (`se(te.X, …)`) are left out on purpose.

## Contents

1. File Manager: listing, views, toolbar, status bar, du folder sizes, df disk usage, editor, upload/download with sudo, copy/move jobs, extract, permissions, Team access (ACL sharing), git badge, side terminal.
2. Deployments: the "Add New Application" wizard (GitHub repo, branch, token via device flow), the step plan run in an interactive PTY, PM2, nginx/Apache, domain, certbot.
3. Backup: folder backups to S3-compatible storage through rclone on the server, cron scheduling, restore points, restore.
4. SSH Management: the authorized_keys registry across Linux users, add user/key, edit access, revoke, remove access, delete user, key expiry.
5. Alerts and Alert Channels: server-side cron alert jobs with built-in check scripts, curl delivery to Slack/Telegram/webhook, and the global channels page with `alert_test_send`.

## Cross-cutting conventions (read first)

- **Executor.** Feature logic is shell composed in the frontend and run through generic Tauri commands: `ssh_execute_command {sessionId, command, timeoutMs?}` → `{success, output, stdout?, stderr?, exitCode?, error?}`, `ssh_execute_command_with_stdin {sessionId, command, stdin}`, `ssh_execute_private_command_with_stdin` (same shape, but output is not logged), the interactive shell (`ssh_open_shell`/`ssh_write`/`ssh_resize`/`ssh_close_shell`), and SFTP (`sftp_*`). Rigs needs native equivalents of each.
- **Quoting.** Paths and user values are always single-quoted with `'` → `'\''` (shown as `'<path>'` in the commands below).
- **Markers.** Most multi-part commands print sentinel markers (e.g. `CTRLOPS_GIT_B`/`_E`, `##AUDITELEV|`, `@@CTRLOPS_STAT@@`, `__CTRLOPS_LINK__`, `CMD_END:$?`, `__RESULT__`) so the output can be parsed despite MOTD banners or noise. Keep them byte-for-byte. Strip ANSI escapes before parsing.
- **Sudo.** A password is never put in a command line in the newer code paths. It is sent on stdin and read with `IFS= read -r VAR`. A shell function `sudo() { printf '%s\n' "$VAR" | command sudo -S -p '' "$@"; }` then feeds it to every `sudo` call. If no password is known, the command uses `sudo -n`. Elevation (`root` / `sudo` / `none`) is probed once per session (see §1.1). Older File Manager paths still use `echo '<pw>' | sudo -S bash -c '…'`; Rigs should use the stdin pattern everywhere.
- **Sessions.** Each server tab has a main SSH session, an SFTP channel (`<sessionId>_sftp`) and an auxiliary SSH session for background polling. The sections below say which one each call uses.

## Known gaps / things CtrlOps does not do

- **Deployments:** no framework auto-detection, no deployment list, no redeploy and no full delete. The PM2 tab is the de-facto app list, and deleting from PM2 leaves the cloned folder and the nginx/Apache site on disk. §2.9 covers only PM2 action commands. The PM2 tab UI and `pm2 jlist` parsing are not specified here.
- **Backup:** only folder/file backups (tar.gz) to S3-compatible storage through rclone. There are no database dumps. Docker-volume jobs and the migration of old CtrlOps jobs are summarized only. Local encryption of destination secrets was not traced. No alert-channel notification fires on backup failure. The restore-point "Download" button is not wired up for S3.
- **SSH Management:** no sshd_config editing, fail2ban, live-session list or password management. Key expiry uses the OpenSSH `expiry-time=` key option, not cron. The fleet-wide Access page is out of scope. The return shapes of `generate_ssh_keypair`, `sftp_get_session_auth_info` and `get_session_sudo_password` are inferred from how they are used.
- **Alerts:** there is no local polling. Everything runs as cron jobs in the login user's crontab, and the server itself sends notifications with curl. Channel types are Slack, Telegram and generic webhook (GET/POST). Email and Discord do not exist (use a webhook for Discord). The Cron Jobs tab shares the same engine but is not specified here. CtrlOps' `ai_web_fetch` (used only for Telegram chat detection) is a plain HTTP GET, and Rigs should do it natively.
- **File Manager:** folder download is a backend recursive SFTP download (`sftp_download_folder` with sudo options and a skipped-file count). The JS has no tar step for it. Rigs' backend must implement the recursion, the optional sudo read, and counting of unreadable files.

---

## 1. File Manager

Source: `InstanceDetailsPage-BYSULllB.js` — container `FR` (line ~38321, instance tab key `"1"`), UI `Lj` (~19105), toolbar `Yv` (~12951), views `ok` (~14153), status bar `Lk` (~15938), bulk bar `Dk` (~16050), context menus `Mk`/`Uk` (~16372/16634), editor `l0`/`o0` (~7840-8130), permissions `v0`/`y0` (~8640-8900), Team access `Mv`/`Fv` (~9000-12598), paste engine `Oj` (~18864), downloads `cj` (~17380-17870). Shared helpers in `index-CdPzdaog.js` (~32500-33010, 43979-44270, 50960-51140).

### 1.0 Conventions used everywhere in this section

**Shell quoting** — every path that goes into a command is single-quoted with:
```js
q = (s) => `'${String(s).replace(/'/g, "'\\''")}'`
```
`qDir(p)` = `q(p.endsWith("/") ? p : p + "/")` (used for `ls`).

**Path join** (`Is(base, name)`): `base + "/" + name`, collapse `//`, resolve `.`/`..`, always absolute, `"/"` for empty.

**Session ids.** One SSH connection per server tab has:
- `sessionId` — the main exec/shell session (`ssh_execute_command`).
- SFTP id = `` `${sessionId}_sftp` `` (helper `getActiveSFTPSessionId`; SFTP is opened right after connect with `invoke("sftp_connect", { sessionId, config })`).
- `auxSessionId` — a second plain SSH session opened in the background after connect for background probes (folder sizes, disk usage, paste-job polling): `invoke("ssh_connect_standard", { sessionId: auxSessionId, host, user, port, keyPath: pem ? pemKeyPath : null, password: pem ? null : password })`.

**`ssh_execute_command` result** shape used by the JS: `{ success: bool, output: string, stdout?: string, stderr?: string, exitCode?: number, error?: string|object }`. "OK" = `success && (exitCode === 0 || exitCode === undefined)`. Output normaliser `Ln/Zm(r) = typeof r==="string" ? r : r.output || r.stdout || ""`.

**Session-lost detection** (`tC`): error text (lowercased) contains any of `session not found`, `session lookup failed`, `no active main connection`, (`ssh session` and `not found`), `disconnected`, `connection reset` → treat as connection lost (show reconnect modal, see 1.13).

**Protected paths** (`ote` / `Ys`) — rename, delete, move-from, paste-into, permissions, team-access are refused with toast `Cannot <verb> "<name>" - it's a protected system location, locked by CtrlOps` when the normalised path:
- is `/lost+found` or ends with `/lost+found`;
- equals or is under `/`, `/sys`, `/proc`, `/dev`, `/boot`;
- equals exactly one of: `/etc /bin /sbin /lib /lib64 /usr /usr/bin /usr/sbin /usr/lib /usr/lib64 /usr/local /usr/local/bin /usr/local/lib /usr/share /opt /var /var/log /var/lib /var/run /var/cache /var/spool /run /tmp /home /snap /srv /mnt /media` (children of these are allowed).

**Name validation** (`Ea`, used for new folder/rename): trimmed; empty → `Please enter a name.`; >255 chars → `Name is too long (max 255 characters).`; contains `/` → `Name cannot contain "/".`; control chars `[\x00-\x1f]` → `Name cannot contain control characters.`; `.` or `..` → `"<n>" is a reserved name — please choose a different one.`

**Error → message mapping** (`Nu`/`Es(err, verb, name)`), lowercased error text:
| match | message |
|---|---|
| `permission denied`, `access denied`, `permissiondenied`, `operation not permitted`, `sftp(3)` | `Cannot <verb> "<name>" - Permission denied. You may need root access or check file permissions.` |
| `read-only file system`, `read only`, `readonly` | `Cannot <verb> "<name>" - This location is read-only.` |
| `device or resource busy`, `resource busy`, `device busy` | `Cannot <verb> "<name>" - System directories are protected and cannot be modified.` |
| `already exists`, `file exists`, `directory not empty`, `exists` | `"<name>" already exists. Please choose a different name.` |
| `no such file`, `not found`, `does not exist` | for verbs matching /create\|new folder\|upload\|make/: `Couldn't <verb> "<name>" - this location isn't available. It may have been moved, or your access to it was removed.`; else `"<name>" not found. It may have been moved or deleted.` |
| `is a directory`, `not a directory`, `invalid argument`, `cross-device link` | `Cannot <verb> "<name>" - Invalid operation for this item type.` |
| `connection`, `timeout`, `network`, or session-lost | `Network error while trying to <verb> "<name>". Connection may have been lost.` |
| else | `Failed to <verb> "<name>". <first 100 chars of error>` |

"Login shell broken" detector (`ite`): `/(^|[\s/])(bash|sh|zsh|dash|ksh|fish)\s*:\s*permission denied/i`.

### 1.1 Privilege / sudo model (used by File Manager; same helpers used across the app)

**Elevation probe** (`L3`, run once per tab when connected; retried every 1.5 s up to 8 times until "confirmed"). Command (no stored password variant), sent via `ssh_execute_command`:
```sh
if [ "$(id -u)" -eq 0 ]; then echo "##AUDITELEV|root|uid0"; else __AUDIT_F=/etc/shadow; [ -e "$__AUDIT_F" ] || __AUDIT_F=/etc/master.passwd; [ -e "$__AUDIT_F" ] || __AUDIT_F=/etc/sudoers; if sudo -n head -c1 "$__AUDIT_F" >/dev/null 2>&1; then echo "##AUDITELEV|sudo|nopass"; else echo "##AUDITELEV|none|needpw"; fi; fi
```
With a known sudo password, sent via `invoke("ssh_execute_command_with_stdin", { sessionId, command, stdin: password + "\n" })`:
```sh
if [ "$(id -u)" -eq 0 ]; then echo "##AUDITELEV|root|uid0"
else
__AUDIT_F=/etc/shadow; [ -e "$__AUDIT_F" ] || __AUDIT_F=/etc/master.passwd; [ -e "$__AUDIT_F" ] || __AUDIT_F=/etc/sudoers
IFS= read -r __AUDIT_PW
if sudo -n head -c1 "$__AUDIT_F" >/dev/null 2>&1; then echo "##AUDITELEV|sudo|nopass"
elif [ -n "$__AUDIT_PW" ] && printf '%s\n' "$__AUDIT_PW" | sudo -S -p '' head -c1 "$__AUDIT_F" >/dev/null 2>&1; then echo "##AUDITELEV|sudo|password"
else echo "##AUDITELEV|none|rejected"; fi
fi
```
Parse: regex `/##AUDITELEV\|(root|sudo|none)(?:\|([a-z]+))?/` on stdout+"\n"+stderr → `{ elevation, reason }`; no match → `{ elevation:"none", reason:"unknown" }`. `confirmed = reason !== "unknown"`, `canManage = elevation in {root,sudo}`. `canManage` gates the Permissions/Team-access menu items.

**Sudo password source** (`Qm`): `connection.sudoPassword` → `connection.password` → `invoke("get_session_sudo_password", { sessionId })` → null.

**Privileged exec** (`_s`/`eg({ sessionId, connection, elevation, command })`):
- `elevation === "root"` → `ssh_execute_command { sessionId, command }`.
- no password → `ssh_execute_command { command: "sudo -n sh -c " + q(command) }`.
- password → `ssh_execute_command_with_stdin { sessionId, command: "IFS= read -r __AUDIT_PW\nsudo() { printf '%s\\n' \"$__AUDIT_PW\" | command sudo -S -p '' \"$@\"; }\nsudo sh -c " + q(command), stdin: password + "\n" }`.
- Throws if `exitCode > 0` (message = `error || stderr || "Privileged command failed"`); returns output string.

**Write-elevation helpers.** `t0({direct, privileged})`: run `direct()`; if it throws a permission-denied error AND `elevation ∈ {root,sudo}` AND a `privileged` command exists → run `_s(privileged)`. `aa({error, command})`: same retry, returns true/false. `s0(path, username)` appends `` ` && chown ${username}: ${path}` `` (username must match `/^[a-z_][a-z0-9_-]*\$?$/`).

**Legacy `De(cmd)` (root/sudo bash wrapper used by rename/delete/extract/upload-fallback in `FR`)**:
- `userDetails.isRootUser` → run `cmd` directly.
- else escape `'`→`'\''`; if `userDetails.password` → `` ` echo '<pw-escaped>' | sudo -S bash -c '<cmd>'` `` (stderr containing `incorrect password` → `Incorrect sudo password`);
- else `sudo -n bash -c '<cmd>'`; stderr containing `password is required` → error `Root password required (sudo asks for password)`.

**Connection bootstrap probes** (run when tab becomes connected, `ws()` in FR):
1. Home dir: `pwd` (up to 3 tries, 400 ms apart; accept if `/^\/[^\n]*$/` and not matching `/:\s|permission denied|command not found|no such file|not a directory/i`). Default fallback: `/home/<username>` (or `/root` for root).
2. Identity: `[ "$(id -u)" -eq 0 ] && echo "ROOT" || echo "USER"; whoami` → line1 `ROOT|USER`, line2 username.
3. Sudo capability: `if command -v timeout >/dev/null 2>&1; then timeout 8 sudo -n true 2>/dev/null; else sudo -n true 2>/dev/null; fi && echo "NOPASS" || echo "NEEDPASS"` → `isPasswordRequire = trimmed !== "NOPASS"`.
4. Clock skew (for "x ago" labels): `f="/tmp/.ctrlops_time_test_$$"; touch "$f" 2>/dev/null && (stat -c %Y "$f" 2>/dev/null || stat -f %m "$f" 2>/dev/null || date -r "$f" +%s 2>/dev/null); rm -f "$f"` → `serverTimeOffset = floor(Date.now()/1000) - parseInt(out)`.
5. Open aux session (above). Then initial listing of the home dir.
`userDetails` = `{ isRootUser, isPasswordRequire, username, homeDir, initialUser }`.

**Role gating.** A role of `"restricted"` makes the file manager read-only (`canMutate=false`): no Add Application, New folder, Upload, Paste, Rename, Delete, Extract, Copy/Move; toolbar shows a `🔒 Read-only` chip (tooltip `Your role can browse and download here, but not modify files.`).

### 1.2 Directory listing

`loadFolder(path, userOverride?, force=false)` — sequence-numbered so stale responses are dropped; per-tab in-memory cache `Map("<instanceId>:<path>" → items)` (LRU, max 50) shown instantly, then refreshed (`force` skips cache display; the Refresh button uses force).

1. **Primary:** `invoke("sftp_list", { sessionId: "<sid>_sftp", path })` → `{ success, files: [{ name, isDirectory|isDir, size, modified|modifyTime, isSymlink?, symlinkTarget? }], error? }`. Each item mapped to `{ ...f, isDirectory, type: "folder"|"file", absolutePath: path==="/" ? "/"+name : path+"/"+name, modifyTime: modified||modifyTime||0 }`.
2. **Symlink probe** (if any `isSymlink`), via `ssh_execute_command` on the main session:
   ```sh
   cd '<dir>' 2>/dev/null || exit 0; if [ -e '<name>' ]; then s=OK; else s=BROKEN; fi; if [ -d '<name>' ]; then k=DIR; else k=FILE; fi; t=$(readlink '<name>' 2>/dev/null); printf '%s%s\t%s\t%s\t%s\n' '__CTRLOPS_LINK__' '<name>' "$s" "$t" "$k"; <repeat per link…>
   ```
   Parse lines starting `__CTRLOPS_LINK__`; split rest on TAB → `[name, OK|BROKEN, target, DIR|FILE]` → set `linkBroken`, `symlinkTarget` (if missing), `isDirectory`.
3. **Empty result traverse probe:** `if [ -r '<dir>' ] && [ ! -x '<dir>' ]; then echo CTRLOPS_NO_TRAVERSE; fi` → if output contains `CTRLOPS_NO_TRAVERSE`, show access-error state `no-traverse`.
4. **SFTP failure fallback** when error (lowercased) contains any of: `permission denied`, `channel closed`, `connection reset`, `session not found`, `would block waiting`, `session(-37)`, `session(-9)`, `timed out waiting on socket`, `sftp init failed`, `no identities found` → shell listing. Shell listing runs elevated (`De`) when root, or `isPasswordRequire===false`, or a password is known; otherwise plain exec. Commands, tried in order:
   - `ls -lA --time-style=+%Y-%m-%dT%H:%M:%S '<dir>/'` parsed by `Ate` (below);
   - `ls -F '<dir>/'` — lines minus `total …`/`Password:`/`welcome`; trailing `/`→folder, `@`→link (treated as dir), `*`→file; strip trailing `[/@*|=]`; size/mtime 0;
   - `ls -1A '<dir>/'` — names only, all `type:"file"`, `inaccessible:true`;
   - all fail → `Directory listing failed: <msg>`.
   On final failure with permission denied (not session-lost): clear list and set access error `{ path, reason: "shell" if login-shell-broken regex matches else "denied" }`. Other errors → toast `Root listing failed: <msg>` / `Access Denied: <msg>`.
   Non-fallback SFTP errors → toast via `Es(msg, "load folder", path)`; session-lost → trigger reconnect handling.

**`ls -l` parser (`Ate`)**: strip ANSI (`/\u001b\[[0-9;]*m/g`, `\u001b`, `\r`), split lines, skip empty and `total…`. Try in order:
```
A: /^([dl-])[rwxsStT-]{9}(?:[.+]\s*|\s+)\d+\s+\S+\s+\S+\s+(\d+)\s+(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2})\s+(.+)$/
B: /^([dl-])[rwxsStT-]{9}(?:[.+]\s*|\s+)\d+\s+\S+\s+\S+\s+(\d+)\s+([A-Z][a-z]{2}\s+\d+\s+(?:\d{2}:\d{2}|\d{4}))\s+(.+)$/
C: /^([dl-])[rwxsStT-]{9}(?:[.+]\s*|\s+).*?\s+(\d+)\s+.*?\s+(.*)$/   (no date)
```
`isDirectory = type in {d,l}`, `isSymlink = type==='l'`; for links split name on ` -> ` (`name`, `symlinkTarget`); skip `.`/`..`; `modifyTime = new Date(date).getTime() || 0`.

**Access-error states** (rendered in the file area instead of the list, with `Try again` button that refreshes):
- `denied`: `Access to this folder was lost` / `You no longer have permission to view this folder. It may have been revoked, or its permissions changed.`
- `no-traverse`: `You can see this folder, but not open it` / `This folder has contents, but your account is missing execute (x) permission on it - read alone only shows that it exists. On a shared folder this is u…` (truncated in bundle; meaning: ask the owner to grant x).
- `shell`: `This account can't run its login shell` / `The server refuses to run a shell for this user, so no command works - the folder itself is fine. Fix the account's shell on the server (check that /bi…` (truncated; meaning: check /bin/bash exists and is executable).

**Navigation**: double-click folder / breadcrumb / Up → set current path optimistically, load; if load fails (and it wasn't an access-error), revert to previous path. Leaving the page calls `invoke("ssh_disconnect_all")`.

**Current-path from shell** (used by deploy form): runs on the interactive file-manager shell: `echo "<path>$(pwd)</path>"; echo "CMD_EXIT:$?"` → regex `/<path>(.*)<\/path>/`; completion detected by `/(?:__RESULT__|CMD_EXIT):\s*(\d+)/i` after stripping ANSI.

### 1.3 Layout and toolbar

Row 1:
- **Up one level** (icon button, disabled at `/`) → parent path (`p.replace(/\/+$/,"").split("/").slice(0,-1).join("/") || "/"`).
- **Breadcrumb**: home icon button (title `Root`) → `/`; then segments separated by chevrons; if > 4 segments show `[first, "…", second-to-last, last]`; clicking a non-last segment navigates to that prefix; `…` not clickable. Monospace, 36 px tall pill.
- **Refresh** (icon) → force reload.
- **Add Application** (accent, `+` icon) → opens the Deploy form modal (`Vu`, see Deployments spec) with `currentPath` prefilled; hidden for read-only role (replaced by Read-only chip). After submit, refresh listing.

Row 2 (filter row):
- **Search** box, placeholder `Search this folder…` — client-side, case-insensitive substring on name (deferred value).
- **Sort** popover button: label `Sort` + current option + `↑/↓`; options `Name`, `Modified`, `Size`, `Kind` (checkmark on current). Selecting the current option toggles direction; selecting another sets it with `asc`. Not persisted (defaults name/asc).
- **Show hidden** toggle (eye / eye-off icon; title `Show hidden files`/`Hide hidden files`) — persisted `localStorage["ctrlops_fm_show_hidden"]` = `"true"|"false"` (default false). Hidden = name starts with `.`.
- **View toggle** — segmented control; options `Grid`, `List`, `Compact`, `Columns`, `Gallery` (ids `grid|list|compact|columns|gallery`); persisted `localStorage["ctrlops_fm_layout"]` (default `grid`, invalid → grid).
- **Paste chip** (only if clipboard non-empty and canMutate): green pill (scissors icon for move, clipboard icon for copy) `Paste (N)`; tooltip lists `Move|Copy into this folder (⌘V)`, up to 6 item names, `…and N more`, `from <sourceDir>`, `Right-click to clear`. Click → paste into current dir; right-click → clear clipboard.
- spacer
- **New folder** button (title `Create New Folder (Ctrl+Shift+N)`) → name modal.
- **Upload ▼** primary dropdown: `Files` (multi-file picker) / `Folder` (directory picker).
- **Terminal** toggle (title `Open terminal beside files`/`Close side terminal`) → side terminal split (1.12).

Sorting/filter (`hj`): hidden filter → search filter → sort with **folders always first**; then by name (`localeCompare`), modified (newest first for asc), size (largest first for asc; folders use computed du size), kind (kind string then name). Direction multiplies.

Stats: `dirs`, `fileCount`, `filteredSize` (sum of filtered items; folder sizes only when computed), `totalSize` (all items).

### 1.4 Views

All views: click = toggle selection (unless busy), double-click = open, right-click = item context menu, right-click on blank area = blank context menu. Per-item checkbox (14/18 px, green when checked). Busy items (transferring/extracting) show spinner, 60% opacity, label `<name> (uploading…)` etc. (`Uploading`, `Downloading`, `Processing`, `Transferring`, `Extracting...`).

- **Grid**: cards — top gradient thumb (88 px) tinted by kind with big glyph; extension badge (e.g. `JS`, `CFG` for dotfiles; regex `/\.([a-z0-9]{1,5})(?:\.(?:gz|bz2))?$/i` uppercased); symlink badge; checkbox top-left (visible on hover/selected); `⋯` button top-right (or `Abort Transfer` ✕ when busy); name; footer `size · relative mtime` (symlinks show `→ target`). Hover lifts card.
- **List**: header row `Name | Size | Modified | Actions` (grid columns `32px 1fr 100px 120px 160px`). Row: checkbox, glyph, name, symlink `→ target` (red strikethrough if broken), size, relative modified, hover actions: files `Open` (eye); folders `Open in side terminal`, `Open folder in terminal`; `Download` (disabled for symlinks with tooltip); `Delete` (if canMutate); `⋯` menu. Busy row → `Abort Transfer`.
- **Compact**: dense multi-column grid (`repeat(auto-fill,minmax(240px,1fr))`) of name + size.
- **Columns**: left list (240-320 px) of rows; right **preview pane** for the hovered/focused item: big glyph (64 px), name, `Folder|EXT · size`, then key/value grid `Type` (`Folder` / `<EXT> File` / `Generic File`), `Size`, `Modified`, `Location` (absolute path + `Copy` button).
- **Gallery**: hero preview of the focused item (88 px glyph, name, `FOLDER|EXT | size | mtime`, path + Copy) above a horizontal strip of 86-px thumbnails.
- Loading → skeleton matching the view (grid 12 cards, list 10, compact 18, columns 12, gallery 8).
- Empty → icon + `This folder is empty` / `Drop files here or use Upload to add files.`; with search: `No matches for "<q>"` / `Try a different name or clear the search.`
- Drag & drop from Finder (Tauri webview `onDragDropEvent`): `enter/over` shows overlay `Drop to upload` / `Files & folders will be uploaded to` / `<currentPath>`; `drop` uploads (paths already transferring are skipped with `"<name>" is already being transferred.`).

Size format `ur(n)`: `<1024 → "n B"`, KB/MB with 1 decimal, GB with 2 decimals; null → `-`. Relative time `Fo(t, offset)`: `t` in seconds if < 1e11 (else ms), add server offset; `just now` (<60 s), `Nm ago`, `Nh ago`, `Nd ago` (<30 d), else `Mon D`.

Kind classes (icon/colour): folder; image (png jpg jpeg gif webp svg ico); code (js jsx ts tsx py rb go rs java c cpp sh html css json yml yaml toml xml); archive (zip tar gz rar 7z tgz); video (mp4 mkv avi mov webm); document (pdf/doc… etc); file.

### 1.5 Folder sizes (du)

Hook `Xk` — runs on the **aux session**; disabled at `/`; skips folders under `/proc`, `/sys`, `/dev`. After a 1000 ms debounce, for each batch of **3** folders (150 ms between batches; paused while Permissions/Team dialog is open, polling every 250 ms):
```sh
if command -v timeout >/dev/null 2>&1; then timeout 8 du -sxb "<p1>" "<p2>" "<p3>" 2>/dev/null; else du -sxb "<p1>" "<p2>" "<p3>" 2>/dev/null; fi
```
(paths double-quoted, `"` escaped as `\"`). Parse each line `"<bytes>\t<path>"` → `sizes[path] = { size, calculating:false }`. While pending, `{ size: previous||0, calculating: true }` (UI shows spinner + `calc`). Errors → `calculating:false` keeping previous size. Size 0 renders `-`. Cancelled when files/path change.

### 1.6 Status bar (bottom of file area)

Left: git badge (1.11), `<dirs> folders`, `<files> files`, `<filteredSize>` (+ `/ <totalSize> total` when different), `· N selected`.
Right: disk usage widget, `<n> item(s)` (+ ` (filtered from <total>)` when searching), divider, current path (truncated, full in tooltip).

**Disk usage** (`Zk`, aux session, 400 ms debounce on path change):
```sh
df -h "<currentPath>" 2>/dev/null | tail -n 1
```
Split on whitespace; need ≥5 fields → `{ total: f[1], used: f[2], available: f[3], percent: parseInt(f[4]) }`. Render `Disk: <used> / <total> (<percent>%)` with a thin bar (`width = percent%`), red when `percent > 90`.

### 1.7 Selection, keyboard shortcuts, bulk bar

Selection is a Set of names; cleared on path change (search cleared too). Selected size = files' size + computed folder sizes.

Shortcuts (window keydown, only when this tab is active, focus not in an input/textarea/contentEditable, and no modal/context menu open):
| key | action |
|---|---|
| ⌘/Ctrl+A | select all filtered |
| ⌘/Ctrl+C / ⌘/Ctrl+X (no shift, selection > 0, canMutate) | stash clipboard copy / move |
| ⌘/Ctrl+V (clipboard non-empty, canMutate) | paste into current dir |
| Esc (selection > 0) | clear selection |
| ⌘/Ctrl+T | open current dir in terminal |
| ⌘/Ctrl+Shift+N (canMutate) | New folder modal |
| F2 (exactly 1 selected, not symlink) | rename |
| Delete (selection > 0) | delete (1 → single confirm, many → bulk confirm); refuses with `Some selected files are currently transferring` |
| Enter (1 selected) | open item |

**Bulk action bar** — floating pill at bottom centre when ≥1 selected: `✓ N selected (size)`, then:
- if exactly 1: folder → `Terminal` (⌘T), `Side terminal`; `Rename` (canMutate, disabled for symlinks); `Copy path` (1) / `Copy paths` (many: newline-joined `<cwd>/<name>` list → toast `Copied N paths to clipboard`); archive (zip/tar.gz/tgz) + canMutate → `Extract`.
- canMutate: `Copy`, `Move` (stash to clipboard).
- `Download` (disabled if all selected are symlinks: tooltip `These are shortcuts, not files. Open them and download the originals.`).
- exactly 1 and `canManage`: `Permissions`, `Team access` (disabled for symlinks: `Go to the original file to change permissions` / `Go to the original file to share it`).
- canMutate: `Delete` (danger).
- `✕` Clear Selection.
Plan locks (feature flags `fileManager.bulkActions`, `fileManager.teamAccess`) show a lock badge — Rigs can ignore plan gating.

### 1.8 Context menus

**Item menu** (header = file name; closes on outside click/contextmenu/Esc; clamped to viewport; width 220):
- Folder: `Open`, `Open in side terminal`, `Open in Terminal tab`, `Download` (`Downloading...` when locked; disabled if locked/transferring/symlink), sep, `Rename` (canMutate; disabled when transferring/symlink with tooltip), `Copy`, `Move`, [`Paste into folder` if clipboard], `Copy path`, [canManage: sep, `Permissions`, `Team access`], [canMutate: sep, `Delete` (danger)].
- File: archive → `Extract Archive` (canMutate) else open item: image/pdf → `View`; media (audio/video) → none; other → `Edit` (disabled when size > 5 MiB: tooltip `Too large to edit here (over 5.0 MB) - download it instead`); then `Download`, sep, `Rename`, `Copy`, `Move`, [`Paste here`], `Copy path`, [Permissions, Team access], [sep, Delete].
- Copy/Move/Delete disabled while the item is transferring (`File is currently transferring`).
- Symlink tooltips: rename `Renaming this changes the shortcut, not what it points to. Go to the original to rename it.`; download (broken) `This shortcut's target is gone, so there is nothing to download.`; download `This is a shortcut, not a file. Open it and download the original.`

**Blank-area menu**: [`Open in side terminal` if split available], `Open in Terminal tab`, sep, [`Paste [N items ]here` if clipboard & canMutate], [`New folder` if canMutate], `Refresh`.

**Open item** (`handleOpenItem`): folder → navigate; archive → extract (read-only role: info `"<name>" is an archive - download it to open it, or ask for write access to extract it here.`); media → info `"<name>" is a media file - download it to play it.`; else open in editor/viewer.

**Open in terminal**: mode `side` → open/cd the split terminal; `auto` → if split open, cd there; `tab` (or auto without split) → switch to Terminal tab (key `"2"`) and after 300 ms send `cd "<path>"` (`"` escaped) to that tab's shell.

**Copy path**: absolute path to system clipboard, toast `Path copied: <path>` (error `Failed to copy path`).

### 1.9 File operations

**New folder** — modal `New folder` (folder icon), input (autofocus, max 255, counter), buttons `Cancel` / `Create`. Validation: required (`Folder name is required`), name rules, `Folder '<n>' already exists`, `A file named '<n>' already exists`. Execution (`addFolder`):
- direct: `invoke("sftp_create_directory", { sessionId: "<sid>_sftp", path })`; if error contains `block` or `session(-37)` → fallback `ssh_execute_command`: `mkdir -p '<path>'`.
- on permission-denied with elevation root/sudo → privileged: `mkdir -p '<path>' && chown <username>: '<path>'`.
- Success toast `Folder created` then refresh. `sftp(4)` error → `Could not create "<n>". It may already exist, or this location may not be writable.` Session-lost → queue as pending op (1.13).

**Rename** — modal `Rename item` (edit icon), prefilled, `Cancel` / `Rename`; unchanged name just closes. Before running: health check (`checkConnectionHealth`) — if not alive, queue pending op. Protected path check. Execution:
- root user: `mv -f '<old>' '<new>'` (via `De`).
- else `invoke("sftp_rename", { sessionId: "<sid>_sftp", oldPath, newPath })`; on `block`/`session(-37)` → `mv -f '<old>' '<new>'` via exec (`Failed to rename via fallback`); on permission-denied with elevation → privileged `mv -f '<old>' '<new>'`.
- Toast `Renamed successfully`, refresh.

**Delete** — confirm dialog (danger): title `Delete <name>?`, description `This action cannot be undone.`, button `Delete`. Bulk: `Delete N items?` / `Delete All` (deletes one by one). Refused while transferring (`Cannot delete - file is currently transferring`). Execution:
- root user: `rm -rf --preserve-root '<path>'` via `De`.
- folder: exec `rm -rf --preserve-root '<path>'`.
- file: `invoke("sftp_delete_file", { sessionId: "<sid>_sftp", path })`; on `block`/`session(-37)` → exec `rm -f '<path>'`.
- on permission-denied with elevation → privileged `rm -rf --preserve-root '<path>'`.
- Toast `Item deleted` (2 s), refresh.

**Extract archive** (zip / tar.gz / tgz only). Toasts `Checking dependencies for <name>...` → `Extracting <name>...` → `Extracted <name>`. Command (`Fk`, `D`=archive, `X`=archive name without extension, all single-quoted):
```sh
cd '<cwd>' && L=$(<LIST> 2>/dev/null | sed 's|^\./||' | grep -v '^$' | grep -v '^__MACOSX' | grep -v '^\.DS_Store$'); R=$(printf '%s\n' "$L" | cut -d/ -f1 | sort -u | grep -c .); N=$(printf '%s\n' "$L" | grep -c '/'); if [ "$R" -eq 1 ] && [ "$N" -gt 0 ]; then <EXTRACT_HERE>; else <EXTRACT_INTO_X>; fi
```
- `<LIST>` zip: `if command -v unzip >/dev/null 2>&1; then unzip -Z1 'D'; else python3 -m zipfile -l 'D' 2>/dev/null | awk 'NR>1{print $1}'; fi`; tar.gz: `tar -tzf 'D'`.
- zip unpack into dir `P` (`ZIP(P)`): `if command -v unzip >/dev/null 2>&1; then unzip -o 'D' -d P; elif command -v bsdtar >/dev/null 2>&1; then bsdtar -xf 'D' -C P; elif command -v python3 >/dev/null 2>&1; then python3 -m zipfile -e 'D' P; elif command -v busybox >/dev/null 2>&1; then busybox unzip -o 'D' -d P; else echo CTRLOPS_NO_ZIP_TOOL >&2; exit 1; fi; rm -rf P/__MACOSX P/.DS_Store 2>/dev/null; true`
- `<EXTRACT_HERE>`: zip `ZIP(.)`; tar `tar -xzf 'D'`.
- `<EXTRACT_INTO_X>`: zip `mkdir -p 'X' && ZIP('X')`; tar `mkdir -p 'X' && tar -xzf 'D' -C 'X'`.
- i.e. archives with a single top-level folder are extracted in place; otherwise into a new folder named after the archive.
- Root user → via `De`; else exec, on permission-denied retry privileged. Error containing `CTRLOPS_NO_ZIP_TOOL` → `Can't open <name> - this server has no tool that reads zip files (unzip, bsdtar, python3 or busybox). Ask an admin to install one, e.g. apt install unzip.` Else `Extract failed: <msg>`. Refresh after 500 ms.

### 1.10 Code editor / viewer

Modal (`Cx` full-height). Title: verb + file name + dirty dot; verbs: `Editing` (text & writable), `Viewing` (image/pdf or read-only), `Binary file`. Footer: `Reload` (re-read), `Close`, `Save` (only for text & writable; disabled when not dirty or loading).

Type detection by extension (`ki`):
- image: png jpg jpeg gif svg webp bmp ico → `<img>` with click-to-zoom (Blob URL with MIME: png `image/png`, jpg/jpeg `image/jpeg`, gif, svg `image/svg+xml`, webp, bmp, ico `image/x-icon`).
- pdf → PDF viewer (Blob `application/pdf`).
- media (mp3 m4a wav aac flac ogg oga opus wma aiff mp4 m4v mkv avi mov webm wmv flv) → not openable.
- text with language: js/jsx/mjs/cjs→javascript, ts/tsx→typescript, json, yml/yaml→yaml, md/markdown→markdown, py→python, html/htm→html, css/scss/sass→css, sh/bash/zsh/env/conf→shell, xml→xml; txt log sql csv ini toml rs go java rb php cs cpp h c → plain. Special names (`.env`, `.gitignore`, `.dockerignore`, `dockerfile`, `makefile`, `readme`, `license`, `.bashrc`, `.zshrc`, `.profile`, `.env.*`) → shell.
- else unknown → treated as text unless binary (NUL byte in first 8192 bytes) → "Preview not available" panel: `<EXT> · <size>` / `This file is binary, so it can't be shown here. Download it from the file list to open it locally.` with `Close` and `Open as text anyway`.

Load: if text/unknown and size > 5 MiB → confirm (warning) `Large file` / `<name> is <size>. Opening it in the editor may be slow.` / `Open anyway` (cancel closes editor). Read: `invoke("sftp_read_file", { sessionId: "<sid>_sftp", path })` → bytes (`number[]`/`Uint8Array`); decode UTF-8 (non-fatal). On permission-denied with elevation root/sudo → elevated read via `_s`: `base64 '<path>' | tr -d '\n'` → base64-decode. Read error toast: `Couldn't open <name> - you don't have read access to it.` or `Couldn't open <name>. <err>`.

Save: `invoke("sftp_write_file", { sessionId: "<sid>_sftp", path, data: Array.from(utf8Bytes) })` → toast `File saved`, close, refresh. (No sudo fallback on save.) On permission error, diagnose:
```sh
test -e '<file>' && echo E:1 || echo E:0; test -w '<file>' && echo F:1 || echo F:0; test -w '<dir>' && echo D:1 || echo D:0
```
→ messages: exists & !F & D → `you don't have write access to this file.`; exists & !F & !D → `you don't have write access to this file or its folder.`; !exists & !D → `you don't have write access to <dir>.`; else `it looks writable, so this isn't a permissions problem - the file may be locked, or the connection dropped.` Toast `Couldn't save <name> - <reason>`.

Close with unsaved changes → confirm `Discard unsaved changes?` / `<name> has unsaved changes that will be lost if you close the editor.` / `Discard`. While dirty, the tab registers a "pending operation" so closing the tab warns.

### 1.11 Git badge (status-bar widget)

Probe (`hf`, main session, 400 ms debounce, re-run on listing change):
```sh
cd '<cwd>' 2>/dev/null && if ! command -v git >/dev/null 2>&1; then printf 'CTRLOPS_GIT_B\nnogit\nCTRLOPS_GIT_E\n'; elif t=$(git rev-parse --show-toplevel 2>/dev/null) && [ -n "$t" ]; then printf 'CTRLOPS_GIT_B\nrepo\n%s\n%s\n%s\n%s\n%s\n%s\nCTRLOPS_GIT_E\n' "$t" "$(git branch --show-current 2>/dev/null)" "$(git rev-parse --short HEAD 2>/dev/null)" "$(git status --porcelain 2>/dev/null | awk 'BEGIN{s=0;m=0;u=0} /^\?\?/{u++;next} {if(substr($0,1,1)!=" ")s++; if(substr($0,2,1)!=" ")m++} END{printf "%d %d %d",s,m,u}')" "$(git rev-list --left-right --count @{u}...HEAD 2>/dev/null)" "$(git rev-list --count HEAD --not --remotes 2>/dev/null)"; else printf 'CTRLOPS_GIT_B\nnorepo\n%s\nCTRLOPS_GIT_E\n' "$(git --version 2>/dev/null | awk '{print $3}')"; fi
```
Parse text between markers, lines trimmed: `[ , kind, top, branch, head, "s m u", "behind ahead", localOnlyCount ]` → `{ kind:"repo", top, branch: branch || "@"+head || "detached", detached: !branch, head, staged, modified, untracked, dirty: staged+modified>0, behind, ahead: (upstream? ahead : localOnlyCount), hasUpstream }`; `nogit` → `{kind:"nogit"}`; `norepo` → `{kind:"norepo", gitVersion}`.
Fast provisional path before the probe: read `.git/HEAD` via `sftp_read_file` walking up to 8 parent dirs; `ref: refs/heads/<b>` → branch, 40-hex → `@<7>` detached.

Actions all run `cd '<top>' 2>/dev/null && GIT_TERMINAL_PROMPT=0 GIT_SSH_COMMAND='ssh -o StrictHostKeyChecking=accept-new' git <args> 2>&1 && printf '\nCTRLOPS_GIT_OK\n'` (`timeoutMs` passed to `ssh_execute_command`); success = output contains `CTRLOPS_GIT_OK`; error = last non-empty line (≤200 chars). Args (all user strings single-quoted with `'`→`'\''`):
- `init -b '<branch|main>'` (60 s; run in cwd), `remote add '<name|origin>' '<url>'` (60 s), `clone '<url>' '<dest|cwd>'` (300 s; run in cwd), `fetch --prune` (120 s), `pull --ff-only` (180 s), `push` or `push -u origin '<branch>'` (no upstream) (180 s; refuse if detached: `Checkout a branch before pushing`), `checkout '<b>'`, `checkout -b '<b>'`, `checkout -b '<b>' '<from>'`, `checkout --detach '<ref>'`, commit: `add -A 2>&1 && git commit -m '<msg>'` (newlines → spaces), discard: `reset --hard 2>&1 && git clean -fd`.
- Validation: branch `/^[A-Za-z0-9][A-Za-z0-9._/-]*$/`, remote name `/^[A-Za-z0-9][A-Za-z0-9._-]*$/`, URL `/^(https?:\/\/|git@|ssh:\/\/)[^\s'"`;|&<>(){}\\]+$/`.
- Branch list: `cd '<top>' 2>/dev/null && printf 'CTRLOPS_GBR_B\n' && git for-each-ref refs/heads refs/remotes --sort=-committerdate --format='%(refname)%1F%(refname:short)%1F%(committerdate:relative)%1F%(authorname)%1F%(objectname:short)%1F%(upstream:track)%1F%(contents:subject)' 2>/dev/null && printf 'CTRLOPS_GBR_E\n'` → lines split on `\x1F`; skip `*/HEAD`; `{ name, remote: refname starts refs/remotes/, age, track: "gone" | "<behind>↓ <ahead>↑", commit: "author · sha · subject" }`.
- Repo info: `cd '<top>' 2>/dev/null && printf 'CTRLOPS_GNF_B\n%s\n%s\n%s\nCTRLOPS_GNF_E\n' "$(git config --get remote.origin.url 2>/dev/null)" "$(git config user.name 2>/dev/null)" "$(git config user.email 2>/dev/null)"` → `{remoteUrl, userName, userEmail}`; "Open in browser" derives `owner/repo` from URL via `/[:/]([^/:]+\/[^/:]+)$/` (after stripping `.git`).
- UI: badge (green dot repo / amber dot norepo) with branch, ahead/behind counts, dirty count; popovers: branch picker (`Select a branch or tag to checkout`, `Create new branch`, `Create new branch from...`, `Checkout detached...`, `No branches found`), info panel (`Repository path`, `Branch`, `Upstream`, `Working tree`, `Commit identity`, `Remote URL` + `Open in browser`, `Last fetch`, `Add remote...`), `Fetch`, pull/push buttons with tooltips (`No incoming commits on origin. Click to pull.`, `No local commits waiting to push.`, `This branch is not on origin yet. Click to push and set upstream.`), commit box (`Commit message`, `Commit`), discard; "Set up version control" panel for norepo (`Initialize repository` with `Initial branch` showing `git init -b <b>`, or `Clone repository` with `Remote URL` (`SSH or HTTPS clone URL`) and `Destination folder`); nogit panel `Git is not installed` / `No git binary was found on this server, so version control is unavailable for <cwd>.` + `sudo apt install -y git` + `Copy install command`. Mutating git actions disabled for read-only role (`Your role does not allow this`) and while a transfer is active.

### 1.12 Side terminal (right panel)

The "Terminal" toggle splits the file manager horizontally: files left, a docked terminal (same tab's terminal component) right. Split ratio draggable, clamped 0.25-0.75, persisted `localStorage["ctrlops_fm_split_ratio"]` (default 0.5). Open state persisted per tab in the tab store (`splitTerminal`). Opening (or `Open in side terminal`) sends `cd "<path>"` to that terminal after 300 ms.

### 1.13 Uploads

Entry points: Upload ▼ Files / Folder (native dialog, titles `Select files to upload` / `Select folder to upload`), drag-and-drop.

1. Health check; if dead → queue pending op `upload`.
2. Writability probe: `[ -w '<cwd>' ] && printf CTRLOPS_WOK || printf CTRLOPS_WNO` (stdout+stderr). If not writable and not root, test sudo by running `true` via `De`; if that fails → toast `You don't have permission to upload to this folder.`
3. Loading toast `Uploading N item(s)...`. Concurrency = estimated by extension average (≤1 MB → 10, ≤50 MB → 5, else 3) then capped at **3**.
4. Per item (local path → `remote = cwd/basename`, `transferId = "upload-" + uuid`):
   - writable: `invoke("sftp_upload", { sessionId: "<sid>_sftp", localPath, remotePath, transferId })` (folders uploaded recursively by the backend). Errors containing `cancelled`/`abort`/`user` → counted as cancelled. Other errors → fallback below.
   - fallback / not writable: upload to `$HOME/<basename>` (`echo $HOME`, default `/home/<user>`) then `mv -f '<home>/<name>' '<dest>'` via `De` (sudo). On failure: `rm -f '<tmp>'`, emit local event `sftp:transfer-error { transferId, operation:"upload", error:"Couldn't place the file at the destination (permission denied).", force:true }`.
   - For >20 items update toast every 5: `Uploading... i/N (pct%)`.
5. Result toast: all ok `N item(s) uploaded successfully`; mixed `X uploaded, Y failed` (⚠️); none `Upload failed`. Always refresh.

Transfer progress comes from backend events (global transfer panel): `sftp:transfer-start {transferId, sessionId, operation, filename, remotePath}`, `sftp:transfer-progress {transferId, sessionId, filename, currentFile, totalFiles, bytesTransferred, totalBytes, percentage}`, `sftp:transfer-complete {transferId, totalFiles, totalBytes, operation, skippedCount, skipped[], elevated}`, `sftp:transfer-error {transferId, error, force?, operation?}`, `sftp:transfer-cancelled`. Speed is EMA (0.3 old/0.7 new), ETA = remaining/speed. Cancel: `invoke("sftp_cancel_transfer", { transferId })` (✕ "Abort Transfer" on busy items; toasts `Stopping "<name>"…` → `Stopped "<name>"`, or `"<name>" had already finished`).

### 1.14 Downloads (file, folder, bulk) with sudo

Single item (`handleDownloadItem`): refuse if transferring / already downloading / another download dialog open (`A download is already in progress`). Native dialogs: file → Save dialog `Download File` (default name); folder → directory picker `Download folder "<name>" to...`.

- **Folder pre-check** (readability scan), run via exec: `sh -c '<SCRIPT>' sh '<folder>'` where SCRIPT is:
  ```sh
  if find /dev/null -readable >/dev/null 2>&1; then
    if command -v timeout >/dev/null 2>&1; then HIT=$(timeout 8 find "$1" ! -readable -print -quit 2>/dev/null); else HIT=$(find "$1" ! -readable -print -quit 2>/dev/null); fi
    RC=$?
    if [ "$RC" = 124 ]; then echo CTRLOPS_READ:UNKNOWN
    elif [ -n "$HIT" ]; then echo "CTRLOPS_READ:DENIED:$HIT"
    elif [ "$RC" != 0 ]; then echo "CTRLOPS_READ:DENIED:$1"
    else echo CTRLOPS_READ:OK; fi
  else echo CTRLOPS_READ:UNKNOWN; fi
  ```
  Parse first line starting `CTRLOPS_READ:` → `OK` / `DENIED:<sample>` / `UNKNOWN`. If DENIED → dialog **"Some files can only be read with sudo"**: `<name> holds files this login cannot read, for example <sample>. Without sudo they are left out of the download.` Buttons: `Download all with sudo` (→ sudo options), `Download what I can read` (→ no sudo), Cancel.
- **File**: options start as `{ ...sudoOpts, quietDenied: true }`; toast `Downloading "<name>"...`.
- **Sudo options** object passed through to the backend: elevation `sudo` (or a typed password) → `{ sudoFallback: true, sudoPassword }`; explicit elevate → `{ elevate: true, sudoPassword }`. Password = typed (this tab only, not saved) or held session password.
- Invoke: file `invoke("sftp_download", { sessionId: "<sid>_sftp", remotePath, localPath, transferId, ...sudo })`; folder `invoke("sftp_download_folder", { sessionId: "<sid>_sftp", remotePath, localFolder, transferId, ...sudo })`. Result `{ elevated?: bool, skippedCount?: number }`. (Folder download is done by the Rust backend recursively over SFTP; there is no tar step in the JS for the File Manager — the Rust side must implement recursive download, optional sudo read and "skipped unreadable files" accounting.)
- On failure classify: cancelled → ignore; `permission_denied` / `sudo_password_required` → ask sudo password; `sudo_password_wrong` → ask again with "rejected" text; else explain error toast. **Sudo password dialog** `Download with sudo`: `<login|This login> cannot read <name>. If this login can use sudo, enter its password to download with sudo.`; rejected text `sudo did not accept that password. Enter it again.`; scope note `Used for downloads in this tab until it is closed. It is not saved.`; button `Download with sudo` (disabled when empty). Retry loop.
- Success toasts: `Downloaded "<name>"[ with sudo]`; with skipped files `Downloaded "<name>". <N files were left out…>` (⚠️, 8 s).
- **Bulk**: directory picker `Download N items to…`; for selected folders run the read pre-check (one dialog for all, name `The selected folders` if >1); run with concurrency 3, `transferId = "download-" + uuid`, file target `<dest>/<name>`, folder target `<dest>`. Summary toast: `Downloaded N item(s) to <destBasename>.` / `X downloaded, Y skipped/failed.` / `Download failed`.

### 1.15 Copy / Move (clipboard + background paste)

- **Clipboard** is in-memory per session id (not persisted): `{ mode: "copy"|"move", sourceDir, items: [{name, absolutePath, isDirectory, isSymlink, size}], at }`. Stash toast: `"<name>" copied — open the destination folder and paste` / `… ready to move — open the destination folder and paste` (`N items` for many).
- **Paste request** (`requestPaste(destDir)`): refuse protected dest; move into same dir → info `Those items are already in this folder`; moving a protected source; pasting a folder into itself/descendant → `Cannot paste "<n>" inside itself`; item transferring → `"<n>" is currently transferring`. Then pre-check:
  ```sh
  [ -w '<dest>' ] && echo W=1 || echo W=0; [ -e '<src1>' ] || printf 'G=%s\n' '<name1>'; [ -e '<dest>/<name1>' ] && printf 'E=%s\n' '<name1>'; …; true
  ```
  Parse lines: `W=1` writable; `E=<name>` conflicts; `G=<name>` missing (gone). `needsSudo = !writable && elevation∈{root,sudo}`; `blocked = !writable && !elevated`.
- **Confirm dialog** (warning tone): title `Copy|Move "<name>"?` or `… N items?`; description `Runs on the server in the background — safe to close the app while it works.`; sections `From` (list of paths with tags `already exists` / `no longer exists`) and `To` (`<dest>/`); notes: `Checking the destination…`; blocked `You do not have write access to this folder, and this login cannot use sudo.`; sudo `This folder is not writable by your login — the copy|move will run with sudo.`; conflicts (different folder) `"<n>" already exists here` / `N names already exist here. Replace overwrites; Keep both adds "copy" to the new name.`; same folder `Pasting into the same folder — the new items will be named "… copy".`; missing `… will be skipped.` Buttons: `Checking…` (disabled) / conflicts in other folder: primary **Replace** (danger) + secondary **Keep both**; same folder conflicts: `Keep both`; else `Copy here`/`Move here`.
- **Plan**: per non-missing item: no conflict → same name; Replace (and not same path) → `replace:true`; else unique name `"<base> copy<ext>"`, then `"<base> copy 2<ext>"`… (ext split by `/^(.+?)((?:\.[A-Za-z0-9]{1,8})+)$/` for files only). Renamed targets are re-checked with the same pre-check (conflict → error `"<n>" already exists - rename it and try again`).
- **Launch** (job id = base36 time + 6 random chars; files `/tmp/.ctrlops-fm-paste-<id>.log` and `.done`):
  ```sh
  s=$(command -v setsid 2>/dev/null || true); nohup $s sh -c '<INNER>' >'/tmp/.ctrlops-fm-paste-<id>.log' 2>&1 </dev/null & echo launched
  ```
  INNER (then `'`-escaped): `rc=0; [rm -rf -- '<dest>/<target>'; ]<cp -a --|mv -f --> '<src>' '<dest>/<target>'[ && chown -R <user>: '<dest>/<target>'] || rc=$?; …; echo $rc >'/tmp/.ctrlops-fm-paste-<id>.done'`. `chown` only for copy + elevated + valid username. Run via privileged exec when `needsSudo`, else plain. Output must contain `launched` else error = last line.
- Persist job in `localStorage["ctrlops_fm_paste_jobs:<connectionId>"]` = JSON array of `{ id, mode, destDir, connectionId, names[], sourcePaths[] }`; shown in global transfer panel as indeterminate `Copying|Moving <name|N items> → <destBasename>` stage `Copying on the server…`, not cancellable.
- **Poll** (aux session) after 1.2 s, then every 1.5 s (5 s after 30 s): `if [ -f '<done>' ]; then printf 'DONE=%s\n' "$(cat '<done>')"; tail -n 4 '<log>' 2>/dev/null; fi` → `DONE=<rc>`; error = last non-DONE line. Finish: remove job from storage, cleanup `rm -f '<log>' '<done>'`, toast `Copied|Moved item|N items` (refresh) or `Copy|Move failed: <err>` (6 s). Session lost → transfer fails with `Connection lost — the job continues on the server; reopen this server to check it`. On reconnect, stored jobs for the connection are resumed (polling).

### 1.16 Permissions dialog

Opened from context menu/bulk bar (requires `canManage`; refused for protected paths and symlinks). Title `Permissions`, description `Choose who can read, write, or run it.`

- **Read**: `echo "@@CTRLOPS""_STAT@@"; stat -Lc '%a|%U|%G' '<path>' 2>/dev/null; echo "@@CTRLOPS""_ACL@@"; getfacl -LcpE '<path>' 2>/dev/null || true` (plain exec; if no mode parsed → spinner "escalating" and re-run privileged). Parse: section after last `@@CTRLOPS_STAT@@` → first line matching `/^[0-7]{1,4}\|/` → `mode|owner|group` (pad mode to 3). ACL section: `group::rwx`, `mask::rwx`, entries `/^(user|group):([^:]+):([rwx-]{3})$/` → `{type, name, perms, effective: perms AND mask, blocked}`. If ACL mask present, group digit of mode = effective(groupPerms ∧ mask). Returns `{ mode (3 digits), owner, group, aclEntries, sharedEntries (with r or w), hasAcl, groupPerms, mask, specialBits (4th digit) }`. Errors: `The server returned nothing for this path - it may have been moved or deleted.`; sudo refused → `Reading this path needs root, and this login's sudo was refused. Set a sudo password for this server (or connect as root) and try again.`
- **UI** `Who can do what`: presets — `Owner only` (`Nobody else can read it`, 600), `Group read` (`Group can read, others cannot`, 640), `Executable` (`Everyone can read and run it`, 755), `For all` (`Everyone can change it. Rarely correct.`, 777, danger). For directories presets get `x` added wherever `r` is set (600→700, 640→750). Triad rows `owner`, `group`, `every other` with `Read`/`Write`/`Execute` toggles; live octal. If ACL shares exist: note with `manage in Team access` link. Folder only: switch **Apply recursively to everything inside** (info: `Off (default), this changes only this folder. On, every file inside gets your chosen permissions, and sub-folders keep the extra bit they need to stay open…`). Warnings (danger first): owner lock-out (`The owner (<o>) will be locked out of this folder - without owner execute they can't open it.` / `won't be able to list this folder.` / `won't be able to read this file.`), world-writable (with service-group variant for www-data/nginx/apache/http/caddy), `Others get more than the group…`, dir `<group/everyone else> can list this folder but not open it…`, ACL mask clamp (`This is shared with <names>. The group row here is the ACL mask…`), `Write without read (…) — almost always a mistake.`, setgid/setuid warnings. Buttons `Cancel`, `Apply` (enabled when changed or recursive).
- **Apply** (always via privileged exec `_s`), `M` = mode:
  - no ACL, single: `chmod 0<M> '<path>'`
  - no ACL, recursive: `find '<path>/' -type f -exec chmod 0<fileMode> {} + && find '<path>/' -type d -exec chmod 0<dirMode> {} +` where dirMode = M with x added where r (e.g. 644→755) and fileMode = matching preset's file mode (e.g. 755 dir → 755 file only if preset is Executable; 700→600, 750→640) else M.
  - with ACL: prefix `chmod u-s,g-s,-t '<path>' && ` then `setfacl -m u::rwx,g::r-x,o::r-x '<path>'` (single) or `find '<path>/' -type f -exec setfacl -m u::…,g::…,o::… {} + && find '<path>/' -type d -exec setfacl -m … {} +` (recursive).
  - Re-read; compare → toast `Permissions set to <M>` / `Applied <M> to everything inside`, or warning `Applied, but it now reads <mode>.` Errors: `Couldn't change permissions - only <owner> or a sudo connection can, and you're connected as <user>.` / `Couldn't change permissions - the server refused it. The filesystem may be read-only.` / `Couldn't change permissions. <msg>`.

### 1.17 Team access dialog (POSIX ACL sharing)

Title `Share access to <name>`, description `Grant teammates SSH access with a scoped permission role.`, info `How sharing works`. Blocked for symlinks (`This shortcut can't be shared`), `lost+found`, `/proc /sys /dev /run` (`This location can't be shared` — virtual FS), protected paths.

- **Probe ACL support** (on open): `command -v setfacl >/dev/null 2>&1 && echo "SETFACL:yes" || echo "SETFACL:no"; __t=$(mktemp -p '<parentDir>' 2>/dev/null || mktemp 2>/dev/null) && { setfacl -m u:root:r-- "$__t" >/dev/null 2>&1 && echo "FSACL:yes" || echo "FSACL:no"; rm -f "$__t"; } || echo "FSACL:unknown"; for pm in apt-get dnf yum apk zypper; do command -v "$pm" >/dev/null 2>&1 && { echo "PM:$pm"; break; }; done` → `{ setfacl, fsAcl, pkgManager, ready: setfacl && fsAcl===true }`. Phases: `ready`, `fs-unsupported` (setfacl present, FS no ACL), `needs-install` (has PM), `no-installer`, `error`. Install (privileged): apt-get `DEBIAN_FRONTEND=noninteractive apt-get install -y acl`, dnf `dnf install -y acl`, yum `yum install -y acl`, apk `apk add acl`, zypper `zypper -n in acl`; then re-probe (toasts `ACL support installed.` / `Installed, but this path's filesystem doesn't accept ACLs.` / `The acl package didn't install - check the server's package manager and try again.`).
- **Members**: `getfacl -cpe '<path>' 2>/dev/null || true` (plain; if output lacks `^user::` and elevated, retry privileged). Valid = has `/^user::/m`. Members = lines `/^user:([^:]+):([rwx-]{3})(?:\s+#effective:([rwx-]{3}))?$/` with r or w → `{ user, perms: effective, granted, role: perms[1]==='w' ? "rw" : "read", blocked }`. Parent dir defaults (`^default:user:<u>:<perms>`) → "inherited" users; parent writers.
- **Accounts list** (for picker):
  ```sh
  GRP=$(getent group 2>/dev/null)
  inG() { printf '%s\n' "$GRP" | awk -F: -v g="$1" '$1==g{print $4}' | tr ',' '\n' | grep -qx "$2"; }
  getent passwd | awk -F: '($3==0||$3>=1000) && $3!=65534 && $7!~/(nologin|false|sync|halt|shutdown)$/ {print $1"|"$6"|"$3}' | while IFS='|' read -r u h uid; do
    r=0; s=0
    if inG adm "$u" && inG systemd-journal "$u" && ! inG sudo "$u" && ! inG wheel "$u" && ! inG admin "$u"; then r=1; fi
    if [ "$uid" = "0" ]; then s=1; fi
    echo "$u|$h|$r|$s"
  done
  ```
  → `{ user, home, restricted, isSuper }`; picker excludes restricted, uid 0 and the current login.
- **Staging input** accepts: a username (`/^[a-z_][a-z0-9_-]{0,31}$/`), an email (uses local part as username), or a pasted SSH public key (types `ssh-ed25519 ssh-rsa ecdsa-sha2-nistp256/384/521 sk-ssh-ed25519@openssh.com sk-ecdsa-sha2-nistp256@openssh.com`, base64 ≥40 chars) → opens the "Add user" dialog (shared with SSH Management) to create the account, then stages it. Roles: `Read` (recommended; file `r--`, dir `r-x`) and `Read / Write` (file `rw-`, dir `rwx`). Nothing is applied until **Grant access**.
- **User lookup**: `__h=$(getent passwd <user> 2>/dev/null | cut -d: -f6); if [ -n "$__h" ]; then echo "CTRLOPS_USER_OK:<user>:$__h"; else echo "CTRLOPS_USER_MISSING:<user>"; fi` (missing → `No account for "<label>" on this server - create it in SSH Management first.`).
- **Grant** (privileged, commands joined with ` && `):
  1. For each ancestor dir with depth ≥2 (or `/root`): `getfacl -c '<dir>' 2>/dev/null | grep -q "^user:<u>:" || setfacl -m u:<u>:--x '<dir>'` (traverse).
  2. File: `setfacl -m u:<u>:<perm> '<path>'`; folder: `find '<path>/' -type d -exec setfacl -m u:<u>:<dirPerm> {} + && find '<path>/' -type f -exec setfacl -m u:<u>:<dirPerm minus x> {} + && setfacl -dR -m u:<u>:<dirPerm> '<path>'`.
  3. Home shortcut: `if [ -L '<home>/<basename>' ] || [ ! -e '<home>/<basename>' ]; then ln -sfn '<path>' '<home>/<basename>'; fi`.
  Verify by re-reading members; if user absent → explain (no account / acl tools missing / FS without ACL / needs root or sudo / error). Then check key: `[ -s '<home>/.ssh/authorized_keys' ] && echo CTRLOPS_HASKEY || echo CTRLOPS_NOKEY` → "no key" note in the granted banner. Banner shows granted users, host and path.
- **Change role**: same as grant for that user. **Revoke**: file `setfacl -x u:<u> '<path>'`; folder `setfacl -R -x u:<u> '<path>' && setfacl -dR -x u:<u> '<path>'`; plus `[ -L '<home>/<basename>' ] && [ "$(readlink '<home>/<basename>')" = '<path>' ] && rm -f '<home>/<basename>' || true` (joined with `; `). Verify; if still listed → `Couldn't remove <u> - the change didn't take (permission or filesystem).`; if still in defaults → message suggesting `setfacl -dR -x u:<u> '<path>'`.

### 1.18 Connection-lost handling and pending operations

If create/rename/delete/upload hits a dead session, the op is stored `{ type: create|rename|delete|upload, params, timestamp }` and a modal **Connection Lost** opens: `Your session timed out due to inactivity or a network change. Reconnect to resume your work.` + `PENDING OPERATION:` (`Create folder "<n>"`, `Rename "<a>" to "<b>"`, `Delete "<n>"`, `Upload N item(s)`). Buttons `Cancel` (drops op) and `Reconnect Now` (calls the tab reconnect; spinner). When status returns to connected and the op is < 120 s old, toast `Resuming <type>...` and re-run it once.

### 1.19 Persisted locally (File Manager)

| key | value |
|---|---|
| `ctrlops_fm_layout` | `grid|list|compact|columns|gallery` |
| `ctrlops_fm_show_hidden` | `"true"|"false"` |
| `ctrlops_fm_split_ratio` | number string 0.25-0.75 |
| `ctrlops_fm_paste_jobs:<connectionId>` | JSON `[{id, mode, destDir, connectionId, names[], sourcePaths[]}]` |
| tab store `splitTerminal` | bool per tab |
Everything else (listing cache, clipboard, typed sudo password for downloads, dir sizes) is memory-only.

### 1.20 Tauri commands used by the File Manager

`sftp_connect {sessionId, config}`, `sftp_list {sessionId, path}`, `sftp_create_directory {sessionId, path}`, `sftp_rename {sessionId, oldPath, newPath}`, `sftp_delete_file {sessionId, path}`, `sftp_read_file {sessionId, path}` → bytes, `sftp_write_file {sessionId, path, data:number[]}`, `sftp_upload {sessionId, localPath, remotePath, transferId}`, `sftp_download {sessionId, remotePath, localPath, transferId, elevate?, sudoFallback?, sudoPassword?, quietDenied?, announce?}` → `{elevated, skippedCount}`, `sftp_download_folder {sessionId, remotePath, localFolder, transferId, …same sudo opts}` → `{elevated, skippedCount}`, `sftp_cancel_transfer {transferId}`, `ssh_execute_command {sessionId, command, timeoutMs?}`, `ssh_execute_command_with_stdin {sessionId, command, stdin}`, `ssh_connect_standard {sessionId, host, user, port, keyPath, password}`, `get_session_sudo_password {sessionId}`, `ssh_disconnect_all`. Native dialogs: open (files/dir) and save. Events: `sftp:transfer-start|progress|complete|error|cancelled`, webview drag-drop.


---

## 2. Deployments

Source (CtrlOps bundle `InstanceDetailsPage-BYSULllB.js`, unless noted): Deployments panel `OS` (~L21502, instance tab key `"4"`), the deploy form `Vu` (~L7190), the run modal `Zb`/`Ab` (~L4000–5060), the step catalogue `kb` and plan builder `yl` (~L1855–3300), GitHub helpers in `useBackupTracking-Cid1uwNq.js` (~L32580–32660), and the nginx/apache templates in `index-CdPzdaog.js` (~L50895).

### 2.0 What CtrlOps does (and does not do)

- The feature is a **one-shot "deploy a Node app from a Git repo" wizard**. It clones the repo into a folder on the server, writes `.env`, installs Node through **nvm**, runs install and build, starts the app under **PM2** (`pm2 start … --name <env>-<slug>`), runs `pm2 save` and `pm2 startup`, and can also write an **nginx or Apache reverse-proxy vhost** and issue a **Let's Encrypt certificate with certbot**.
- **Framework detection does not exist.** No `package.json` is read. The user picks the "Application Type": `nodejs` | `react` | `nextjs` | `buildFolder`. That choice fills in default commands (see 2.3).
- **There is no deployment list, redeploy, or delete-deployment feature, and nothing about deployments is stored locally.** After a run, the deployment exists only on the server: the cloned folder, the PM2 process (saved with `pm2 save`), and the vhost file in `/etc/nginx/conf.d/ctrlops_*.conf` or the Apache equivalent. The **PM2 tab** (`s$`, tab key `"3"`) is the de-facto list of deployed apps, with Restart/Stop/Reload/Delete/Scale/Logs. Only the parts deployments rely on are summarized in 2.9.
- The form has an "Edit Application" / "Update" mode (`initialValues`), but every call site passes `initialValues: null`, so that mode is dead code.
- The Deployments tab and the File Manager's **"Add Application"** button (shown only when `canMutate`, i.e. role ≠ `"restricted"`) open the same form component.
- Plan gating (`deployments.oneClick` quota, upsell) and telemetry (`se(te.DEPLOYMENT.*)`, `se(te.GITHUB.*)`) are left out because Rigs does not need them.

### 2.1 Deployments tab UI (`OS`)

- **Header (`RS`):** icon, h1 "Deployments", a pill reading "One-click", and the subtitle "Turn any GitHub repo into a live app on this server. CtrlOps clones, builds, and runs it — Node, React, Next.js or static — then wires up the domain and SSL. No shell required." On the right is a green **"Deploy new app"** button, plus a quota line that Rigs drops.
- **Body (`IS`, the hero/empty state, always shown):**
  - 64px icon and h2 "Deploy an app in one click".
  - Paragraph: "Paste a GitHub repo and CtrlOps handles the rest — clone, install, build, run, and expose it on a domain with SSL. No SSH, no manual PM2, no nginx editing."
  - A 3-card grid:
    1. "Connect repo": "Paste a public or token-authed GitHub URL and pick a branch."
    2. "Configure build": "Choose the framework — install & start commands are auto-filled."
    3. "Deploy": "CtrlOps builds, runs, and exposes it on your domain with SSL."
  - A large "Deploy new app" button.
- Both buttons open the **Add New Application** modal (`Vu`), passing `currentPath` = the File Manager's current directory. After a successful deploy the modal calls `onDeployed()`, which refreshes the File Manager listing.

### 2.2 Execution model: an interactive PTY shell, not `ssh_execute_command`

Every deploy step is **typed into a persistent interactive shell** (the File Manager's shell), and its output is streamed back. `ssh_execute_command` is not used for the steps.

- **Shell session id:** `${sessionId}::file-manager` (`cw.FILE_MANAGER = "file-manager"`). The File Manager opens it with `openKeyShell({sessionKey})`.
- **Tauri invokes behind the shell abstraction** (the socket-like bridge in `index-CdPzdaog.js` ~L50356):
  - open: `invoke("ssh_open_shell", { sessionId: "<sid>::file-manager", cols, rows, onData: Channel })`. Each Channel message is emitted as `{ output: s, raw: s, sessionKey }` on `<key>-shell-output`.
  - write a command: `invoke("ssh_write", { sessionId: "<sid>::file-manager", data: "<command>\n" })`. Writes are serialized per session through a promise chain. If the write error matches `/not found|disconnected/i`, the shell is treated as closed.
  - reopen (used by "Reconnect & Retry"): the active marker is dropped, then the shell is reopened with `ssh_open_shell`.
  - resize: `invoke("ssh_resize", { sessionId, cols, rows })`, deduplicated.
  - close: `invoke("ssh_close_shell", { sessionId })`.
  - keystrokes typed into the embedded xterm are sent as `invoke("ssh_write", { sessionId, data })`. This is how the user types a sudo password when a prompt appears.
- **`runRowCommand({command, rowOutput})`:** writes `command` (a trailing `\n` is added if missing). Every output chunk goes to `rowOutput(chunk)` until another `runRowCommand` replaces the listener. If the shell is not ready yet, the command is buffered and the shell is opened.
- **`sendRaw(text)`:** writes raw text with no newline added.
- **Marker-splitting trick, used throughout:** sentinels are written as `"CMD_""END"`, `'GIT_NOT''_INSTALLED'`, and so on. The shell's echo of the typed command never contains the joined marker; only the real output does. Rigs must keep this trick whenever it streams through a PTY.
- **ANSI/OSC stripping before marker search (`Tu`):**
  ```js
  s.replace(/\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)/g, "")
   .replace(/\x1b\[[0-9;?]*[ -/]*[@-~]/g, "")
   .replace(/\x1b[@-Z\\-_]/g, "");
  // then apply backspaces: for each char, "\b" pops the previous char
  ```

#### 2.2.1 Session preparation ("prime"), run once before step 1 and again on every Reconnect & Retry

The terminal pane first shows `[CtrlOps] Preparing deployment session…` (cyan). With `forceReconnect`, or when the shell is not connected, it also shows `[CtrlOps] Shell was idle — reconnecting before deploying…` and reopens the shell. It then writes these lines into the shell, in order:

1. Disable aliases and prompt artifacts:
   ```sh
   setopt no_aliases 2>/dev/null; shopt -u expand_aliases 2>/dev/null; unsetopt PROMPT_SP 2>/dev/null; PROMPT_EOL_MARK=""; true
   ```
2. Define `ctrlops_sudo`. `${NOTICE_NO_SUDO}` stands for `echo CTRLOPS_NOTICE"="no_sudo`:
   ```sh
   ctrlops_sudo() { if [ "$(id -u)" -eq 0 ]; then sh -lc "$1"; elif [ -n "$CTRLOPS_NO_SUDO" ]; then echo "⚠ Skipped a privileged action — this login has no sudo (proxy / system packages need a sudo account); the app still runs on its port."; echo CTRLOPS_NOTICE"="no_sudo; return 0; elif [ -n "$CTRLOPS_SUDO_PW" ] && printf '%s\n' "$CTRLOPS_SUDO_PW" | sudo -S -v -p '' 2>/dev/null; then printf '%s\n' "$CTRLOPS_SUDO_PW" | sudo -S -p '' sh -lc "$1"; elif sudo -n true 2>/dev/null; then sudo -n sh -lc "$1"; elif command -v sudo >/dev/null 2>&1; then sudo -p '[sudo] password for %u (type here, press Enter): ' sh -lc "$1"; else sh -lc "$1"; fi; }
   ```
3. Define `ctrlops_fix_xz` (works around a broken `xz` that would stop nvm from unpacking `.tar.xz`):
   ```sh
   ctrlops_fix_xz() { command -v xz >/dev/null 2>&1 || return 0; xz --version >/dev/null 2>&1 && return 0; echo "NOTE: this system's 'xz' is installed but cannot run; looking for a working one."; for _cx in /usr/bin/xz /bin/xz /usr/local/bin/xz; do if [ -x "$_cx" ] && "$_cx" --version >/dev/null 2>&1; then PATH="${_cx%/*}:$PATH"; export PATH; echo "Using working xz: $_cx"; return 0; fi; done; echo 'ERROR: xz is installed but broken, and no working xz was found on this system.'; echo '       Node.js is published as .tar.xz, so it cannot be unpacked here.'; echo '       Fix: reinstall xz (Debian/Ubuntu: sudo apt-get install --reinstall xz-utils,'; echo '       RHEL/Alma/Rocky: sudo dnf reinstall xz), or remove the broken xz from PATH so'; echo '       nvm downloads the .tar.gz build instead. Underlying error:'; xz --version 2>&1 | head -2; return 1; }
   ```
4. **Sudo password priming** happens only when the saved connection has a `password` and the shell supports `sendRaw`:
   - It writes the line below, waits **350 ms**, then calls `sendRaw(password + "\n")` so the password goes to `read` and never appears on screen. It waits for `CTRLOPS_PW_PRIMED` in the raw output, with a **4 s** timeout; on timeout it logs and carries on.
     ```sh
     __st=$(stty -g 2>/dev/null); stty -echo 2>/dev/null; IFS= read -r CTRLOPS_SUDO_PW; export CTRLOPS_SUDO_PW; stty "$__st" 2>/dev/null; echo; echo CTRLOPS_PW""_PRIMED
     ```
   - Without a saved password it writes `echo CTRLOPS_PREP""_ALIVE` and waits for `CTRLOPS_PREP_ALIVE` (15 s timeout).
5. **Sudo capability probe.** This sets or unsets `CTRLOPS_NO_SUDO`. The step completes when `CTRLOPS_PROBE_DONE` appears, with a 15 s timeout:
   ```sh
   _cto() { if command -v timeout >/dev/null 2>&1; then timeout 8 "$@"; else "$@"; fi; }; if [ "$(id -u)" -eq 0 ] || _cto sudo -n true 2>/dev/null || { [ -n "$CTRLOPS_SUDO_PW" ] && printf '%s\n' "$CTRLOPS_SUDO_PW" | _cto sudo -S -v -p '' 2>/dev/null; }; then unset CTRLOPS_NO_SUDO 2>/dev/null; elif LC_ALL=C _cto sudo -n -l 2>&1 | grep -qi 'password is required'; then unset CTRLOPS_NO_SUDO 2>/dev/null; else export CTRLOPS_NO_SUDO=1; fi; echo CTRLOPS_PROBE""_DONE
   ```

When the run finishes (success, failure, or abort), `cd ~ 2>/dev/null` is written once to reset the shell's working directory.

**Sudo handling summary.** Privileged actions always go through `ctrlops_sudo` (or `run_as_root` inside package-install scripts), and are tried in this order:
1. root runs directly;
2. with `CTRLOPS_NO_SUDO` set, the action is skipped and a `no_sudo` notice is emitted;
3. the primed password, through `sudo -S`;
4. passwordless `sudo -n`;
5. an interactive sudo prompt, `[sudo] password for %u (type here, press Enter):`, which the user answers by typing in the embedded terminal.

While output contains `[sudo] password for`, the hang watchdog is paused (`waitingForSudoRef`). The next output chunk releases the pause.

#### 2.2.2 Running one step

For the step with id `R`:
- Mark it `processing`.
- Build `cmd = "( " + step.command + " ); " + 'echo "CMD_""END:"$?;' + "\n"` and run `runRowCommand({ command: cmd, rowOutput })`.

On each output chunk:
- Append `chunk.output` (with the echoed command text removed) to `outBuf`, and append `chunk.raw` to `rawBuf`. Write `chunk.raw` to the xterm.
- `clean = Tu(rawBuf)`. If `clean` contains `CMD_END`, match `/CMD_END:(\d+)/`; if there is no digit yet, wait for more output. Otherwise reset `rawBuf` and read `exitCode`.
- **exitCode == 0:**
  1. **Port remap.** If `outBuf` matches `/CTRLOPS_PORT_REMAP:(\d+):(\d+)/`:
     - set `resolvedPort = $2`;
     - write `\r\n\x1B[33m[CtrlOps] Port ${wanted} is in use - deploying on free port ${chosen} instead.\x1B[0m\r\n` to the terminal;
     - rebuild the whole plan with `yl({...appData, port: chosen}, target, env)` and **replan from the current step id**.
     - Replan carry-over: steps before the resume index keep `finished`/`warning`/`skip` status (and their notices) only if their `command` string is unchanged. Everything at or after the resume index is re-run.
  2. **Skip check.** If the step has `skipCheck(outBuf)`, it returns a list of step ids to mark `skip`. If it throws, the step becomes `error`, `lastError = err.message`, and the message is printed in red.
  3. **Notices.** Collect notices with `/CTRLOPS_NOTICE=([a-z_]+)/g` over `Tu(outBuf)`, keeping only `ssl_not_issued`, `no_sudo`, and `boot_start_skipped`. Any notices make the step `warning` with `notices`; otherwise it is `finished`.
  4. After **1 s**, start the next `pending` step. If none is left, set `deploymentComplete = true` and `deploymentSuccess = true`.
- **exitCode ≠ 0:** the step becomes `error`, `deploymentComplete = true`, `deploymentSuccess = false`. If `outBuf` contains `Permission denied (publickey)` or `fatal: Could not read from remote repository`, set `lastError = "SSH_PERMISSION_DENIED"` and automatically fetch the server public key (2.6).

**Hang watchdog.** Every 10 s, while deploying and not waiting for sudo, check the `processing` step. If there has been no output for longer than `step.timeout ?? 120000` ms:
- mark the step `error` and set `lastError = "DEPLOYMENT_HANG_TIMEOUT"`;
- print `\r\n\x1B[31m[CtrlOps Watchdog] ❌ Deployment step timed out after ${secs} seconds of silence.\x1B[0m\r\n`, followed by either `the server sent nothing back - the SSH session dropped while idle (a fresh reconnect fixes this).` (0 bytes received) or `${n} bytes came back but the step never reported done - please copy this terminal.`.

**Self-heal.** On the first `DEPLOYMENT_HANG_TIMEOUT` it prints `[CtrlOps] The deploy session went quiet - reconnecting and retrying automatically…` and runs Reconnect & Retry once.

**Reconnect & Retry** (footer button, auto-heal, or the SSH guide's "Retry"):
- The target is the first `error` step, or else the first `pending` step.
- Print `[CtrlOps] Reconnecting the deployment shell…`, set the target step back to `pending`, clear the error flags, and **re-prime** with `forceReconnect: true` (reopen the shell and redo all of 2.2.1).
- Then dispatch from the target step. Steps that already finished keep their status.

### 2.3 "Add New Application" form (`Vu`, antd modal, width 700, `maskClosable: false`)

Title: "Add New Application". Footer: [Cancel] [**Create**]. Create is disabled while the target folder already exists, with the tooltip "That folder already exists on the server - choose a different application name or environment."

Initial values:
```js
{ appType: "nodejs", webServer: "nginx", installCommand: "npm install",
  buildCommand: "", startCommand: "npm start", envVars: [], domains: [] }
```
On open, the form resets, the environment is set to `development`, and the Node.js versions start loading.

#### Card "Basic Information"

- **Application Name** (`name`, autofocus, `maxLength` 80 (`Xn`) with a visible character count). Rules:
  - required;
  - not whitespace-only;
  - min 2 characters: "Use at least 2 characters.";
  - max 80;
  - pattern `/^[a-zA-Z0-9 ._-]+$/`: "Use only letters, numbers, spaces, dots, hyphens and underscores."
  - Picking a repo auto-fills the name with the repo name until the user types a name themselves.
  - `extra`: "Checking the folder…" while the existence check runs. If the folder exists, in red: "This folder already exists on the server. Choose a different application name or environment."
- **Environment** (`environment`, select): Development | Staging | Production. Default `development`.
- **Deploy-to preview:** `Will deploy to: <code>{targetPath}</code>`, or "resolving folder…" while the base is being probed.
- **Repository block.** Its contents depend on the GitHub connection state:
  - **Not connected (`oy`):**
    - label "Manual Repository URL", with an HTTPS | SSH segmented control on the right (`gitProtocol`, default `https`);
    - text input `gitUrl` with placeholder `https://github.com/username/repository` or `git@github.com:username/repository.git`. Rules: required ("Please input the repository URL!"), not whitespace-only ("Repository URL cannot be only spaces!"), and a URL validator ("Enter a valid repository URL, e.g. https://github.com/owner/repo");
    - green **"Connect GitHub"** button (device flow, 2.4);
    - note: "Note: the server has to be able to reach this repo." For HTTPS it adds "Use a public repo, or put a token in the URL: `https://<token>@github.com/user/repo`". For SSH it adds "Add the server's SSH public key to GitHub as a **Deploy Key** (or under **SSH and GPG keys**)."
  - **Connected (`py`):**
    - title "Repository", with "✓ Connected as {login}" and a red link **Disconnect**;
    - **Select Repository** autocomplete. It lists up to 50 of the user's repos (`full_name`, filtered by substring) and also accepts any pasted URL. When a valid URL is typed the dropdown closes. If nothing matches it shows "No matching repo. Paste a full URL to use any other repository." Placeholder: "Search your repos, or paste any repository URL…";
    - **Branch:**
      - while probing: a disabled input reading "Looking up branches…";
      - if branches are known: a searchable select (`gitBranch`), placeholder "Search branches…";
      - otherwise: a free-text input, placeholder `main`, with the extra text "Leave empty to clone the default branch.";
    - repo hint (`wy`):
      - SSH: "Make sure the server's SSH public key is added to {host} as a Deploy Key (or under SSH keys on the account)."
      - URL already contains credentials: "Using the token in your URL for the clone. It goes to your server with the clone command, and is not your connected GitHub login."
      - GitHub with `access: "denied"`: a red box titled "GitHub can’t see this repository under your account", with the body text plus a copyable `https://<token>@host/owner/name.git` and "Create one at github.com → Settings → Developer settings → Personal access tokens (repo scope)."
      - GitHub, private: "Private repository — your GitHub token will be used for the clone, and is never saved with the application."
      - GitHub, public: "Public repository — it clones with no credentials, so no token is sent to your server."
      - Non-GitHub host: "{host} repository. If it is private, the server needs its own credentials — use SSH with a deploy key, or embed a token in the URL.", plus the copyable token-URL template.

**Repo URL parser (`Ns`).** Trim the URL and strip trailing `/`. Patterns are tried in order (`gs = "[\\w.~-]+"`):
```
^git@([\w.-]+):\/?(gs)\/(gs?)(?:\.git)?$                       -> ssh
^ssh:\/\/git@([\w.-]+)(?::\d+)?\/(gs)\/(gs?)(?:\.git)?$         -> ssh
^https?:\/\/(?:[^@/\s]+@)?([\w.-]+)\/(gs)\/(gs?)(?:\.git)?$     -> https   (credentials captured by ^https?:\/\/([^@/\s]+)@)
^([\w-]+\.[\w.-]+)\/(gs)\/(gs?)(?:\.git)?$                       -> https   (e.g. github.com/o/r)
```
The result is:
```js
{ host /*lowercased, www. stripped*/, owner, name /*.git stripped*/, fullName: "owner/name",
  protocol, isGithub: host === "github.com",
  httpsUrl: "https://host/owner/name.git", sshUrl: "git@host:owner/name.git",
  cloneUrl /*ssh or https form by protocol*/, credentials }
```
`name` of `.` or `..` is rejected. The hidden `gitUrl` form field is set to the ssh URL, or the https URL (with the credentials kept when present), according to the selected protocol.

**When a repo is selected:**
- **From the list:** `access: "ok"`, `isPrivate` from the repo, branch defaults to `default_branch || "main"`, then the branches are fetched.
- **From a pasted URL:** non-GitHub hosts get `access: "n/a"`. For GitHub, after a **400 ms debounce**, it fetches `GET /repos/{o}/{r}`:
  - 404 or other non-OK → `access: "denied"`;
  - success → `access: "ok"`, `isPrivate`, `defaultBranch`, and the branches are fetched;
  - network error → `access: "unknown"`.

  The branch then defaults to `defaultBranch` unless `keepBranch` is set.
- **`needsToken`** = GitHub && `access === "ok"` && `isPrivate === true`.

**Target folder resolution:**
- `folderSlug = "${environment}-${name.trim().toLowerCase().replace(/\s+/g,"-")}"`.
- `deployBase` is probed when the form opens (15 s timeout). If the File Manager's current path is inside a git work tree, the base becomes the **parent of the repo top-level**:
  ```sh
  printf 'CTRLOPS_TOP<<%s>>\n' "$(cd '<currentPath>' 2>/dev/null && git rev-parse --show-toplevel 2>/dev/null)"; echo "CTRLOPS_BASE_PROBE""_END:"$?
  ```
  Parse: collect the last `/CTRLOPS_TOP<<([^>]*)>>/g` match that starts with `/`, and take its parent directory. If nothing matches, use `currentPath`; if that is empty too, use `/root`.
- `target = normalize(base + "/" + slug)`: collapse `//`, strip the trailing `/`.
- **Safety check:** an absolute target must not match `/[`$"'\\;|&<>(){}\n\r\t*?[\]!~#]/`. Otherwise show "The current folder path contains characters that aren't safe to deploy into. Open the File Manager in a normal folder and try again."
- **Folder-exists check.** This one uses the non-interactive exec session, debounced 400 ms. `qe` is single-quote shell quoting, `'…'` with `'` → `'\''`:
  `invoke("ssh_execute_command", { sessionId, command: "if [ -e <qe(target)> ]; then echo CTRLOPS_TARGET_YES; else echo CTRLOPS_TARGET_NO; fi" })`.
  The folder exists if `/CTRLOPS_TARGET_YES/` matches `output` (or `stdout`, or the raw string).

#### Card "Build Configuration"

- **Node.js Version** (`nodeVersion`, required, select). Options read `v22.11.0 (Jod)`, plus ` 🛡️` when it is a security release.
  - Tooltip: "Already installed on server" or "Will be installed during deployment".
  - Right side: "Default" with a green check for the current version, a check for installed versions, or a download icon otherwise.
  - Versions load from the app (not the server) via `fetch("https://nodejs.org/dist/index.json")`. Keep `lts` entries, sort descending by numeric version, and map each to `{version, lts: (string lts or "LTS"), date, npm, security}`.
  - Fallback list if empty:
    ```js
    [ {version:"v20.12.0",lts:"Iron"}, {version:"v22.0.0",lts:"Jod"}, {version:"v24.0.0",lts:"Latest"} ]
    ```
  - Then a server probe through the PTY (5 s loading timeout):
    ```sh
    export PAGER=cat; export NVM_DIR="$HOME/.nvm"; [ -s "$NVM_DIR/nvm.sh" ] && . "$NVM_DIR/nvm.sh"; if command -v nvm >/dev/null 2>&1; then nvm ls --no-colors || true; fi; if command -v node >/dev/null 2>&1; then echo "Node_Version: $(node -v)"; fi; echo "CMD_END:0";
    ```
    This uses a plain `CMD_END:0` marker, without the split.
  - Parse (`Ote`):
    - strip ANSI, `\x1b`, and `\r`; put `Node_Version` on its own line; split on lines;
    - skip lines containing `N/A` or `NVM_NOT_INSTALLED`;
    - `/Node_Version:\s*(v\d+\.\d+\.\d+)/` gives the **active** version;
    - `/(?:->\s*|^\s*)(v\d+\.\d+\.\d+)/` on lines without `lts/` gives installed versions;
    - `/(lts\/\w+)\s*->\s*(v\d+\.\d+\.\d+)/` gives the lts aliases.
  - Mark list entries `isInstalled` and `current` (active), then sort current first, installed next, the rest last. Installed versions not in the LTS list are **not** added.
  - For `buildFolder`, if no version is chosen, auto-select current, then the first installed, then `list[0]`.
- **Application Type** (`appType`, required): Node.js `nodejs` | React `react` | Next.js `nextjs` | Build Folder `buildFolder`.
  - On change: `buildFolder` sets startCommand to `serve -s build -l ${port || "<port>"}`; every other type sets `npm start`.
  - `react` and `nextjs` set buildCommand to `npm run build`; every other type sets `""`.
  - For `buildFolder`, if startCommand matches `/-l\s+(\d{2,5})(?:\s|$)/`, the **port** field is synced to that value.
- **Install Command** (hidden for `buildFolder`, required, placeholder `npm install`).
- **Build Command** (shown only for `react` and `nextjs`, required, placeholder `npm run build`).
- **Start Command** (required, placeholder `npm start`). For `buildFolder` and `react` it shows the hint "Recommended: serve -s build -l <port>". `<port>` in the start command is replaced with the internal port (default 3000) when the plan is built.
- **Local Redis Server Needed** (`redis`, switch, only for `nodejs`).

#### Card "Environment Variables"

- `envVars`: a list of rows, each `{key, value}` plus a trash icon. Max **100** rows.
  - Key: `maxLength` 128; required "Missing environment variable key"; not whitespace-only "Key cannot be only spaces"; pattern `/^[A-Za-z_][A-Za-z0-9_]*$/` "Use letters, numbers and underscores; can't start with a number."
  - Value: `maxLength` 4096; required "Missing environment variable value"; not whitespace-only "Value cannot be only spaces"; validator rejects CR, LF, or control characters with "Cannot contain line breaks or control characters."
- Buttons:
  - "+ Add Variable" (disabled at 100);
  - "Bulk Paste": a confirm modal titled "Paste Environment Variables" (width 720) with a 12-row textarea (max 20000 chars, placeholder `DATABASE_URL=postgresql://user:password@localhost:5432/mydb\nNODE_ENV=production\nPORT=3000`).
    - Parsing: skip blank lines and lines starting with `#`. Split each line at the first `=`; the key is trimmed and must match the key regex; the value is the rest with CR/LF removed.
    - Toasts: warning "Only the first 100 variables were added." and success "Added N environment variables".
- Footnote: `Note: All special characters including quotes (", ') are now supported in environment variable values.`

#### Card "Web Server & Domains"

- **Web Server Selection** (`webServer`, segmented): Nginx `nginx` | Apache `apache`. It is forced back to `nginx` whenever there are no domains and no IP proxy.
- **Internal App Port** (`port`, required, number 1–65535; error "Port must be a whole number between 1 and 65535."; placeholder 3000).
- **Proxy without Domain (Direct IP Proxy)** (`proxyWithoutDomain`, switch). Turning it on forces `useSSL = false`.
- When the IP proxy is off:
  - **"Setup SSL certificates for domains (using Certbot)"** (`useSSL`, switch);
  - **domains** list: rows of `{domain}`. Rules: required "Missing domain"; pattern `/^[a-zA-Z0-9][a-zA-Z0-9.-]*[a-zA-Z0-9]\.[a-zA-Z]{2,}$/` "Please enter a valid domain!"; `maxLength` 253. Max **20** rows; the button reads "Add Domain", or "Domain limit reached (20)" when full;
  - if SSL is on, a note: "Note: For root domains (like xyz.com), we automatically configure www.xyz.com. Please ensure both domains point to this server. Subdomains do not get a www prefix."
- When the IP proxy is on:
  - **Public Proxy Port** (`publicPort`, default 80, 1–65535);
  - if `port === publicPort`, an amber note: "Note: {nginx|Apache} will take port **P** as the public entry point, so your app can't also bind it. It will be auto-moved to the next free internal port (e.g. **P+1**) behind the proxy — you'll still reach it on **P**. Want the app directly on **port** with no proxy hop? Turn off "Proxy without Domain"."

#### Submit ("Create")

1. Run `validateFields`. On failure show `Please fix validation errors in: <field names>`.
2. Normalize: trim every string; `webServer` defaults to `nginx`; `gitProtocol` defaults to `https`; trim env var keys and values; drop empty domains (shape `{domain}`).
3. Resolve the target folder and run the safety check (above).
4. **Token injection (`jy`).** If a GitHub token is stored, `needsToken` is true, and the URL matches `^https://(www\.)?github\.com/` without an `@`, rewrite it as `https://x-access-token:<token>@github.com/…`. The token therefore reaches the server **only** inside the clone command, and only for private GitHub repos.
5. Build the step plan `yl(appData, target, environment)` and keep `rebuild = (overrides) => yl({...appData, ...overrides}, target, env)` for port remaps.
6. Hide the form and open the **Deployment Progress** modal.

### 2.4 GitHub connection (OAuth device flow)

- **Tauri invoke** (the HTTP POST is proxied by the backend): `invoke("github_oauth_post", { url, body })`.
  - Start: `url = "https://github.com/login/device/code"`, `body = { client_id: "Ov23lifKh7A4ig4gfWrH", scope: "repo" }`. This is CtrlOps's OAuth app; **Rigs needs its own client id**. The response has `device_code, user_code, verification_uri, interval, expires_in`.
  - Poll: `url = "https://github.com/login/oauth/access_token"`, `body = { client_id, device_code, grant_type: "urn:ietf:params:oauth:grant-type:device_code" }`. The response has `access_token` or `error` (+ `error_description`, `interval`).
- **Flow:**
  - Copy `user_code` to the clipboard. Toast: "Copied to clipboard! Just press Cmd+V / Ctrl+V in the browser."
  - Open `verification_uri` in the external browser.
  - Show the modal (`ey`, 400px, not mask-closable):
    - "We opened a browser window for you.";
    - "We've copied your code to the clipboard. Just press **Cmd+V** or **Ctrl+V** to paste it.";
    - a large monospace `user_code` with a [Copy] button;
    - a spinner reading "Waiting for authorization...";
    - a link "Browser didn't open? Click here" that reopens the URI.

    Closing the modal cancels polling.
  - Poll every `interval` seconds (default 5) until `expires_in` runs out (default 900 s):
    - `authorization_pending`: continue;
    - `slow_down`: `interval = min(resp.interval || interval+5, 60)`;
    - `expired_token`: "GitHub device code expired. Please try again.";
    - `access_denied`: "GitHub authorization was denied. Please try again.";
    - any other error: `GitHub authorization failed: ${error_description || error}`;
    - local expiry: "GitHub code expired before authorization. Please try again.";
    - 3 consecutive network exceptions: "Lost connection while waiting for GitHub. Please try again.";
    - start failure: "Failed to initiate GitHub connection".
  - On success, save the token and load the profile and repos. Toast "Successfully connected to GitHub!". If the vault is unavailable when saving, show the vault-unavailable error.
- **GitHub REST calls.** These are made directly from the frontend with `fetch` and headers `Authorization: Bearer <token>`, `Accept: application/vnd.github.v3+json`:
  - `GET https://api.github.com/user` (profile; `login` shown). A 401 throws `UNAUTHORIZED`, which removes the stored token and disconnects.
  - `GET /user/repos?per_page=100&page=N&sort=updated&affiliation=owner,collaborator,organization_member`, for N = 1…10, stopping when a page has fewer than 100 items.
  - `GET /repos/{owner}/{repo}`: non-OK returns `null`, which means access denied; 401 means `UNAUTHORIZED`.
  - `GET /repos/{owner}/{repo}/branches?per_page=100`: on error, toast "Failed to fetch branches".
- **Disconnect:** delete the stored token and clear the profile, repos, and branches.
- The token is shared across open forms through an in-memory listener bus.

### 2.5 The step plan (`yl`) and step catalogue (verbatim)

**Derived values in `yl(e, target, env)`:**
```js
pm2Name = jb(e.name, env)  // slug(name) = name.trim().toLowerCase().replace(/\s+/g,"-").replace(/[^a-z0-9._-]/g,"").replace(/^-+|-+$/g,"").slice(0,80); result = `${env}-${slug}` (or slug, or basename(target))
installCmd = e.installCommand
  ? NVM(`nvm use ${nodeVersion} && (${ic} --legacy-peer-deps) || (echo 'NPM error detected, attempting clean install...' && npm cache clean --force && ${ic} --no-audit --no-optional)`)
  : null           // without nodeVersion: " " + the same parenthesised expression
buildCmd   = e.buildCommand ? NVM(`nvm use ${nodeVersion} && ${bc}`) : null
envVars    = e.envVars + ({key:"PORT", value:port} if port set and no PORT key present, case-insensitive)
envFileContent = base64(utf8(envVars.map(k=>`${k.key}=${k.value}`).join("\n")))
startScript = e.startCommand ? e.startCommand.replace(/<port>/g, port || 3000)
            : appType==="buildFolder" ? `serve -s build -l ${port||3000}` : appType==="nextjs" ? "npm start" : "node app.js"
startCmd   = NVM(`nvm use ${nodeVersion} && echo "PM2 path: $(which pm2)" && ${port ? `export PORT='${port}' && ` : ""}{ pm2 delete '${pm2Name}' 2>/dev/null || true; } && env -u CTRLOPS_SUDO_PW pm2 start '${startScript}' --name '${pm2Name}'`)
pm2SaveCmd = NVM(`nvm use ${nodeVersion} && ${PM2_SAVE}`)
gitBranchArgs = e.gitBranch ? `--branch '${branch with ' -> '\''}'` : ""
certbotPlugin = webServer==="apache" ? "python3-certbot-apache" : "python3-certbot-nginx"
publicPort = e.publicPort || 80
reservedPort = (proxyWithoutDomain || domains.length) ? String(publicPort) : ""
```

`NVM(x)` (`Yt`) is:
```sh
export NVM_DIR="$HOME/.nvm"
if [ -s "$NVM_DIR/nvm.sh" ]; then . "$NVM_DIR/nvm.sh" || true; fi
command -v nvm >/dev/null 2>&1 && <x>
```

`PM2_SAVE`, verbatim. `${BOOT_SKIPPED}` stands for `echo CTRLOPS_NOTICE"="boot_start_skipped`:
```sh
PM2_PATH=$(which pm2) && $PM2_PATH save && { STARTUP_CMD=$(pm2 startup 2>/dev/null | grep sudo | head -n 1); if [ -n "$STARTUP_CMD" ]; then if [ "$(id -u)" -eq 0 ]; then eval "$STARTUP_CMD" || { echo "WARNING: could not install the PM2 boot-startup script."; ${BOOT_SKIPPED}; }; else CMD_NO_SUDO=$(printf '%s' "$STARTUP_CMD" | sed 's/^[[:space:]]*sudo[[:space:]]*//'); ctrlops_sudo "$CMD_NO_SUDO" || { echo "WARNING: the PM2 boot-startup script needs sudo, which this login lacks — skipped. The app is running now, but won't auto-restart on reboot."; ${BOOT_SKIPPED}; }; fi; else echo "No startup script needed"; fi; true; }
```

**Placeholder substitution (`zn`).** For each key in the values object, `step.command.replaceAll("{key}", value)`. Only `gitUrl` and `targetFolder` are escaped first (`'` → `'\''`), because both appear inside single quotes. The same substitution, without escaping, is applied to `title` and `message`. A step is included only if `checkNeeded(values)` is absent or true.

**Step order:** preflight → git → curl → nvm/node → serve → redis → app-port/clone/env/install/build → PM2 → web server checks → certbot. The vhost config step and the certificate step are appended last.

Each entry below lists `id`, title, timeout (default 120 s), the condition, and the verbatim command.

1. `preflight-permissions`, "Check Deploy Permissions", 30 s:
   ```sh
   ( CTRLOPS_PARENT=$(dirname '{targetFolder}' 2>/dev/null); WERR=""; for d in "$HOME" "$CTRLOPS_PARENT"; do [ -z "$d" ] && continue; if mkdir -p "$d" 2>/dev/null && touch "$d/.ctrlops_wt.$$" 2>/dev/null; then rm -f "$d/.ctrlops_wt.$$" 2>/dev/null; else WERR="$WERR $d"; fi; done; if [ -n "$WERR" ]; then echo "ERROR: This account ($(id -un 2>/dev/null)) has no write permission to:$WERR"; echo "A read-only / restricted user cannot deploy here — use an account that owns a writable directory, or grant this user write access."; exit 1; fi; echo "Write access OK for $(id -un 2>/dev/null)." )
   ```
2. `detect-os`, "Detect Remote OS", 30 s (from `os-CdPB6KHl.js`):
   ```sh
   OS_RELEASE_RAW="$(cat /etc/os-release 2>/dev/null || true)"; if [ -n "$OS_RELEASE_RAW" ]; then OS_ID="$(printf '%s\n' "$OS_RELEASE_RAW" | awk -F= '/^ID=/{gsub(/"/,"",$2); print tolower($2)}' | head -n1)"; OS_ID_LIKE="$(printf '%s\n' "$OS_RELEASE_RAW" | awk -F= '/^ID_LIKE=/{gsub(/"/,"",$2); print tolower($2)}' | head -n1)"; echo "OS_DETECTED: ID=${OS_ID:-unknown} ID_LIKE=${OS_ID_LIKE:-unknown}"; printf '%s\n' "$OS_RELEASE_RAW"; else echo "OS_RELEASE_NOT_FOUND"; echo "UNAME_FALLBACK: $(uname -a 2>/dev/null || true)"; fi
   ```
   The output is informational only.
3. `check-dns`, "Verify DNS Resolution":
   ```sh
   ping -c 1 raw.githubusercontent.com >/dev/null 2>&1 && echo 'DNS_OK' || echo 'DNS_FAILED'
   ```
   Informational only; it never fails.
4. `check-git`, "Check Git Installation":
   ```sh
   command -v git >/dev/null 2>&1 && echo 'Git is installed' || echo 'GIT_NOT''_INSTALLED'
   ```
   skipCheck: if the output lacks `GIT_NOT_INSTALLED`, skip `install-git`.
5. `install-git`, "Install Git", 300 s: `PKG_INSTALL(["git"], post='command -v git >/dev/null 2>&1 && git --version || { echo "ERROR: git validation failed after installation."; exit 1; }', label="git")`.
6. `check-curl`, "Check Curl Installation":
   ```sh
   command -v curl >/dev/null 2>&1 && echo 'CURL_''INSTALLED' || echo 'CURL_NOT''_INSTALLED'
   ```
   skipCheck: if the output lacks `CURL_NOT_INSTALLED`, skip `install-curl`.
7. `install-curl`, 300 s: `PKG_INSTALL(["curl"], 'command -v curl >/dev/null 2>&1 || { echo "ERROR: curl validation failed after installation."; exit 1; }', "curl")`.
8. `check-nvm`, "Check NVM Installation": `NVM("echo 'NVM is installed'") || echo 'NVM_NOT''_INSTALLED'`. skipCheck: if the output lacks `NVM_NOT_INSTALLED`, skip `install-nvm`.
9. `install-nvm`, "NVM Installation", 300 s:
   ```sh
   export NVM_DIR="$HOME/.nvm"
   mkdir -p "$NVM_DIR"
   NVM_TAG="$(GIT_TERMINAL_PROMPT=0 git ls-remote --tags --refs https://github.com/nvm-sh/nvm 2>/dev/null | sed 's#.*refs/tags/##' | sed -n '/^v[0-9][0-9]*[.][0-9][0-9]*[.][0-9][0-9]*$/p' | sort -V | tail -n1)"
   [ -n "$NVM_TAG" ] || NVM_TAG="v0.40.6"
   echo "Installing nvm $NVM_TAG"
   curl -fsSL "https://raw.githubusercontent.com/nvm-sh/nvm/$NVM_TAG/install.sh" | bash
   [ -s "$NVM_DIR/nvm.sh" ] || { echo "ERROR: $NVM_DIR/nvm.sh not found after install."; exit 1; }
   . "$NVM_DIR/nvm.sh"
   command -v nvm >/dev/null 2>&1 || { echo "ERROR: nvm command unavailable after install."; exit 1; }
   echo "NVM $NVM_TAG was installed successfully."
   ```
10. `check-node-version`, "Check Node.js {nodeVersion}", 30 s:
    ```sh
    export NVM_DIR="$HOME/.nvm"; NV="{nodeVersion}"; case "$NV" in v*) ;; *) NV="v$NV";; esac; { [ -x "$NVM_DIR/versions/node/$NV/bin/node" ] || [ -x "$NVM_DIR/$NV/bin/node" ]; } && echo 'Version exists' || echo 'NODE_VERSION_IS_NOT''_INSTALLED'
    ```
    skipCheck: if the output contains `NODE_VERSION_IS_NOT_INSTALLED`, skip nothing; else if it contains `Version exists`, skip `setup-node-version`.
11. `setup-node-version`, "Setup Node.js {nodeVersion}", 600 s:
    ```sh
    command -v ctrlops_fix_xz >/dev/null 2>&1 && { ctrlops_fix_xz || exit 1; }
    <NVM("nvm install {nodeVersion}")>
    ```
12. `check-node-libs`, "Check Node.js Libraries", 30 s:
    ```sh
    export NVM_DIR="$HOME/.nvm"; NV="{nodeVersion}"; case "$NV" in v*) ;; *) NV="v$NV";; esac
    N="$NVM_DIR/versions/node/$NV/bin/node"; [ -x "$N" ] || N="$NVM_DIR/$NV/bin/node"
    LIB="$("$N" -v 2>&1 | sed -n 's/.*error while loading shared libraries: \([^:]*\):.*/\1/p' | head -n 1)"
    if [ -n "$LIB" ]; then echo "NODE_LIB_""MISSING: $LIB"; else echo 'Node.js can start on this server.'; fi
    ```
    skipCheck: if the output lacks `NODE_LIB_MISSING`, skip `install-node-libs`.
13. `install-node-libs`, "Install Node.js Libraries", 300 s:
    ```sh
    export NVM_DIR="$HOME/.nvm"; NV="{nodeVersion}"; case "$NV" in v*) ;; *) NV="v$NV";; esac
    N="$NVM_DIR/versions/node/$NV/bin/node"; [ -x "$N" ] || N="$NVM_DIR/$NV/bin/node"
    LAST=""
    while :; do
      LIB="$("$N" -v 2>&1 | sed -n 's/.*error while loading shared libraries: \([^:]*\):.*/\1/p' | head -n 1)"
      if [ -z "$LIB" ]; then echo "Node.js $NV can start now."; exit 0; fi
      case "$LIB" in
        libatomic.so.1) DEB=libatomic1; RPM=libatomic;;
        libstdc++.so.6) DEB=libstdc++6; RPM=libstdc++;;
        libgcc_s.so.1) DEB=libgcc-s1; RPM=libgcc;;
        *) DEB="${LIB%%.so*}"; RPM="$DEB";;
      esac
      if command -v apt-get >/dev/null 2>&1; then PKG="$DEB"; RUN="DEBIAN_FRONTEND=noninteractive NEEDRESTART_MODE=a NEEDRESTART_SUSPEND=1 apt-get update && DEBIAN_FRONTEND=noninteractive NEEDRESTART_MODE=a NEEDRESTART_SUSPEND=1 apt-get install -y $PKG"
      elif command -v dnf >/dev/null 2>&1; then PKG="$RPM"; RUN="dnf install -y $PKG"
      elif command -v yum >/dev/null 2>&1; then PKG="$RPM"; RUN="yum install -y $PKG"
      else echo "ERROR: Node.js cannot start because $LIB is missing, and this server has no apt-get, dnf or yum to install it."; exit 1; fi
      if [ "$LIB" = "$LAST" ]; then
        echo "ERROR: Node.js cannot start because $LIB is still missing."
        echo "       Ask an admin of this server to run: sudo $RUN"
        exit 1
      fi
      LAST="$LIB"
      echo "Node.js needs $LIB. Installing $PKG..."
      ctrlops_sudo "$RUN"
    done
    ```
14. `select-node-version`, "Select Node.js {nodeVersion}": `NVM("nvm use {nodeVersion} && node -v && npm -v && nvm alias default {nodeVersion}")`.
15. `check-serve-version`, only if `startCommand` contains `"serve"`:
    ```sh
    <NVM('nvm use {nodeVersion} && command -v serve >/dev/null 2>&1 && echo "Serve Installed"')> || echo "SERVE_NOT""_INSTALLED"
    ```
    skipCheck: if the output lacks `SERVE_NOT_INSTALLED`, skip `install-serve`.
16. `install-serve`, 300 s, same condition: `<NVM("nvm use {nodeVersion} && npm install -g serve")> || npm install -g serve`.
17. `check-redis`, only if `redis`:
    ```sh
    { command -v redis-server >/dev/null 2>&1 || command -v valkey-server >/dev/null 2>&1; } && echo 'Redis is installed' || echo 'REDIS_NOT''_INSTALLED'
    ```
    skipCheck: if the output lacks `REDIS_NOT_INSTALLED`, skip `install-redis`.
18. `install-redis`, 300 s, only if `redis`:
    ```sh
    <PKG_INSTALL(["redis-server","redis","redis6","valkey"], "", "redis", {debian:"redis-server", rhel:"redis", amzn:"redis6"})> && (ctrlops_sudo "systemctl start redis-server" 2>/dev/null || ctrlops_sudo "systemctl start redis" 2>/dev/null || ctrlops_sudo "systemctl start redis6" 2>/dev/null || ctrlops_sudo "systemctl start valkey" 2>/dev/null || echo "Note: Redis installed but no matching service auto-started — start it manually if your app needs it.") && (ctrlops_sudo "systemctl enable redis-server" 2>/dev/null || ctrlops_sudo "systemctl enable redis" 2>/dev/null || ctrlops_sudo "systemctl enable redis6" 2>/dev/null || ctrlops_sudo "systemctl enable valkey" 2>/dev/null || true)
    ```
19. `check-app-port`, "Check Application Port {port}", 30 s, only if `port`:
    ```sh
    P={port}; RES="{reservedPort}"; LIMIT=$(( {port} + 100 )); [ "$LIMIT" -gt 65535 ] && LIMIT=65535; while [ "$P" -le "$LIMIT" ]; do if [ -n "$RES" ] && [ "$P" = "$RES" ]; then P=$((P+1)); continue; fi; U=""; if command -v ss >/dev/null 2>&1; then U=$(ss -ltn 2>/dev/null | awk -v p="$P" '{n=$4; sub(/.*[:.]/,"",n); if(n==p){print n; exit}}'); elif command -v netstat >/dev/null 2>&1; then U=$(netstat -ltn 2>/dev/null | awk -v p="$P" '{n=$4; sub(/.*[:.]/,"",n); if(n==p){print n; exit}}'); fi; [ -z "$U" ] && break; P=$((P+1)); done; if [ "$P" -gt "$LIMIT" ]; then echo "CTRLOPS_PORT_NONE"; echo "No free port found near {port}."; exit 1; fi; if [ "$P" = "{port}" ]; then echo "Port {port} is free."; else echo "CTRLOPS_PORT_REMAP:{port}:$P"; echo "Port {port} unavailable (in use or reserved for the proxy); using free port $P."; fi
    ```
    On `CTRLOPS_PORT_REMAP:<wanted>:<chosen>`, rebuild the plan with `port = chosen` and resume from this step (2.2.2). The remapped port is used in `PORT`, `.env`, the vhost, and the reachable URL.
20. `clone`, "Clone Repository", 300 s:
    ```sh
    cd ~ && (if [ -d "{targetFolder}" ]; then if [ -f "{targetFolder}/.git/config" ]; then echo "Existing repo found, cleaning for fresh clone..."; rm -rf "{targetFolder}" 2>/dev/null || ctrlops_sudo "rm -rf '{targetFolder}'"; else echo "Warning: Target folder exists and is NOT a git repo. Aborting to prevent data loss."; exit 1; fi; fi) && GIT_SSH_COMMAND='ssh -o StrictHostKeyChecking=accept-new' git clone --progress {gitBranchArgs} '{gitUrl}' '{targetFolder}' 2>&1
    ```
21. `check-target-folder`: `cd ~ && cd '{targetFolder}'`.
22. `env`, "Configure Environment", only if `envVars` is non-empty, which is always the case when a port is set because PORT is auto-added:
    ```sh
    cd ~ && cd '{targetFolder}' && echo "{envFileContent}" | base64 -d > ./.env
    ```
23. `install`, "Install Dependencies", 600 s, only if `installCmd`: `cd ~ && cd '{targetFolder}' && {installCmd} `.
24. `build`, "Build Application", 600 s, only if `buildCommand`: `cd ~ && cd '{targetFolder}' && {buildCmd}`.
25. `check-PM2`, "Configure PM2":
    ```sh
    <NVM('nvm use {nodeVersion} && pm2 -v >/dev/null 2>&1 && echo "PM2 is installed"')> || echo "PM2_NOT""_INSTALLED"
    ```
    skipCheck: if the output lacks `PM2_NOT_INSTALLED`, skip `install-PM2`.
26. `install-PM2`, 300 s: `<NVM("nvm use {nodeVersion} && npm install -g pm2")> || npm install -g pm2`.
27. `pm2-start`, "Start Application": `cd ~ && cd '{targetFolder}' && {startCmd}`.
28. `pm2-save`, "Save Application": `cd ~ && cd '{targetFolder}' && {pm2SaveCmd}`.
29. `check-port-conflict`, "Check Port {publicPort} Conflicts", only if IP proxy or domains:
    ```sh
    OCCUPANT=$(ss -tlnp 2>/dev/null | grep ':{publicPort} ' | awk '{print $NF}' | grep -oP 'name="\K[^"]+' | head -1); if [ -n "$OCCUPANT" ]; then if [ "{webServer}" = "apache" ] && echo "$OCCUPANT" | grep -qi "nginx"; then echo "PORT_""CONFLICT: nginx"; elif [ "{webServer}" != "apache" ] && echo "$OCCUPANT" | grep -qiE "apache|httpd"; then echo "PORT_""CONFLICT: $OCCUPANT"; else echo "PORT_OK"; fi; else echo "PORT_OK"; fi
    ```
    skipCheck **throws** on `PORT_CONFLICT`, which fails the run with: `Port ${publicPort||80} is already in use by ${who}. Either stop ${who} first or choose it as your web server.` CtrlOps calls skipCheck with only the output, so the message always says 80; Rigs should pass the real port.
30. `check-nginx`, only if (IP proxy or domains) and `webServer !== "apache"`:
    ```sh
    if systemctl is-active nginx > /dev/null 2>&1; then echo 'NGINX_''RUNNING'; elif command -v nginx >/dev/null 2>&1 && nginx -v >/dev/null 2>&1; then echo 'NGINX_''INSTALLED'; else echo 'NGINX_NOT''_INSTALLED'; fi
    ```
    skipCheck: on `NGINX_RUNNING` or `NGINX_INSTALLED`, skip `install-nginx`.
31. `install-nginx`, same condition: `PKG_INSTALL(["nginx"], "", "nginx")`.
32. `check-apache`, only if (IP proxy or domains) and `webServer === "apache"`:
    ```sh
    if systemctl is-active apache2 > /dev/null 2>&1 || systemctl is-active httpd > /dev/null 2>&1; then echo 'APACHE_''RUNNING'; elif command -v apache2 >/dev/null 2>&1 || command -v httpd >/dev/null 2>&1; then echo 'APACHE_''INSTALLED'; else echo 'APACHE_NOT''_INSTALLED'; fi
    ```
    skipCheck: on `APACHE_RUNNING` or `APACHE_INSTALLED`, skip `install-apache`.
33. `install-apache`, 300 s: `PKG_INSTALL(["apache2","httpd"], "", "apache")`.
34. `check-certbot`, only if `useSSL && !proxyWithoutDomain && domains.length`:
    ```sh
    command -v certbot && certbot --version || echo 'CERTBOT_NOT''_INSTALLED'
    ```
    skipCheck: if the output lacks `CERTBOT_NOT_INSTALLED`, skip `install-certbot`.
35. `install-certbot`, same condition: `PKG_INSTALL(["certbot {certbotPlugin}"], "", "certbot")`. The package string becomes `certbot python3-certbot-nginx` or `certbot python3-certbot-apache`.

**Then, if there are domains or an IP proxy, append one vhost step and, when SSL applies, one certificate step.**

`domainsCollected` (`Lu`) is built from each `domain`:
- strip `http(s)://`, the path, and the query; trim; strip a leading `www.`; push the result;
- if it is an apex domain, also push `www.<domain>` unless the user's original list already has exactly `www.<domain>`. Apex means 2 labels, or 3 labels whose second-to-last label is one of `co,com,org,net,edu,gov,ac,mil`.

**Nginx vhost step** (`id: nginx-config-<key>`, title `Nginx Configuration for <domains|IP Proxy>`, timeout 120 s):
- `serverName = proxyWithoutDomain ? "_" : domainsCollected.join(" ")`.
- `key`: for the IP proxy, `pm2Name` sanitized to `[a-zA-Z0-9_-]`, falling back to `ip_proxy_<publicPort>`; for domains, the first domain sanitized.
- File: `/etc/nginx/conf.d/ctrlops_<key>.conf`.
- Command. The IP-proxy branch includes `<IPCLEAN>` = `{ rm -f /etc/nginx/sites-enabled/default 2>/dev/null; grep -qsE 'listen[[:space:]]+<publicPort>([[:space:]]|;|$)' /etc/nginx/conf.d/ctrlops_ip_proxy.conf 2>/dev/null && rm -f /etc/nginx/conf.d/ctrlops_ip_proxy.conf 2>/dev/null; true; } && `; the domain branch leaves it empty:
  ```sh
  CTRLOPS_NGINX_TMP=$(mktemp) && cat > "$CTRLOPS_NGINX_TMP" << 'EOL'
  <NGINX_TEMPLATE>
  EOL
  ctrlops_sudo "test -s '$CTRLOPS_NGINX_TMP' && mkdir -p /etc/nginx/conf.d && mv '$CTRLOPS_NGINX_TMP' '/etc/nginx/conf.d/ctrlops_<key>.conf' && <IPCLEAN>nginx -t && { systemctl enable nginx 2>/dev/null || true; systemctl reload nginx 2>/dev/null || systemctl restart nginx; }"
  ```
- `<NGINX_TEMPLATE>` (`$te(serverName, appPort||3000, publicPort, isIpProxy)`):
  ```nginx
  # Nginx configuration for ${serverName}
  server {
      server_name ${serverName};

      location / {
          proxy_pass http://localhost:${appPort};
          proxy_http_version 1.1;
          proxy_set_header Upgrade $http_upgrade;
          proxy_set_header Connection 'upgrade';
          proxy_set_header Host $host;
          proxy_cache_bypass $http_upgrade;
      }

      listen ${publicPort}${isIpProxy ? " default_server" : ""};
  }
  ```

**Apache vhost step** (`id: apache-config-<key>`, title `Apache Configuration for <domains|IP Proxy>`, 120 s):
- `serverName = proxyWithoutDomain ? "localhost" : domains.join(" ")`. The key is computed the same way as for nginx.
- `<APCLEAN>`, IP proxy only:
  ```sh
  if grep -qsE '<VirtualHost[^>]*:<P>>' /etc/apache2/sites-available/ctrlops_ip_proxy.conf 2>/dev/null; then a2dissite ctrlops_ip_proxy.conf >/dev/null 2>&1; rm -f /etc/apache2/sites-available/ctrlops_ip_proxy.conf 2>/dev/null; fi; if grep -qsE '<VirtualHost[^>]*:<P>>' /etc/httpd/conf.d/ctrlops_ip_proxy.conf 2>/dev/null; then rm -f /etc/httpd/conf.d/ctrlops_ip_proxy.conf 2>/dev/null; fi; 
  ```
- `<DEBLISTEN>`:
  ```sh
  if [ <P> != 80 ] && [ <P> != 443 ]; then grep -qsE '^[[:space:]]*Listen[[:space:]]+<P>([[:space:]]|$)' /etc/apache2/ports.conf || echo 'Listen <P>' >> /etc/apache2/ports.conf; fi
  ```
- `<RHLISTEN>`:
  ```sh
  if [ <P> != 80 ] && [ <P> != 443 ]; then grep -qsrE '^[[:space:]]*Listen[[:space:]]+<P>([[:space:]]|$)' /etc/httpd/conf/httpd.conf /etc/httpd/conf.d/ || echo 'Listen <P>' > /etc/httpd/conf.d/ctrlops_listen_<P>.conf; fi
  ```
- Command:
  ```sh
  CTRLOPS_AP_TMP=$(mktemp) && cat > "$CTRLOPS_AP_TMP" << 'EOL'
  <APACHE_TEMPLATE>
  EOL
  ctrlops_sudo "<APCLEAN>if command -v a2ensite >/dev/null 2>&1; then mkdir -p /etc/apache2/sites-available && mv '$CTRLOPS_AP_TMP' '/etc/apache2/sites-available/ctrlops_<key>.conf' && a2enmod proxy proxy_http proxy_wstunnel headers rewrite ssl >/dev/null 2>&1; a2ensite ctrlops_<key>.conf >/dev/null 2>&1; <DEBLISTEN> && { apache2ctl configtest 2>/dev/null || apachectl configtest; } && { systemctl enable apache2 2>/dev/null || true; systemctl reload apache2 2>/dev/null || systemctl restart apache2; }; else mkdir -p /etc/httpd/conf.d && mv '$CTRLOPS_AP_TMP' '/etc/httpd/conf.d/ctrlops_<key>.conf' && <RHLISTEN> && { httpd -t 2>/dev/null || apachectl configtest; } && { systemctl enable httpd 2>/dev/null || true; systemctl reload httpd 2>/dev/null || systemctl restart httpd; }; fi"
  ```
- `<APACHE_TEMPLATE>` (`Tte(serverName, appPort||3000, publicPort)`). Split the name on spaces: the first word is ServerName, the rest are aliases:
  ```apache
  <VirtualHost *:${publicPort}>
      ServerName ${first || "localhost"}
      ServerAlias ${rest.join(" ")}            # line present only if rest is non-empty
      ProxyPreserveHost On
      ProxyRequests Off
      ProxyPass /socket.io/ ws://localhost:${appPort}/socket.io/
      ProxyPassReverse /socket.io/ ws://localhost:${appPort}/socket.io/
      ProxyPass / http://localhost:${appPort}/
      ProxyPassReverse / http://localhost:${appPort}/
  </VirtualHost>
  ```

**Certificate step**, only if `useSSL && !proxyWithoutDomain && domainsCollected.length`:
- id `issue-certificate-<firstDomainSanitized>` for nginx, or `issue-certificate-apache-<…>` for Apache;
- title `Issue SSL Certificate for <d1, d2…>`;
- `<DARGS>` = `-d d1 -d d2 …`;
- `<PLUGIN>` = `--nginx` | `--apache`.
```sh
ctrlops_sudo "certbot <PLUGIN> --non-interactive --agree-tos --register-unsafely-without-email --keep-until-expiring --redirect <DARGS>" || { echo "WARNING: SSL certificate could not be issued or re-applied (is DNS pointed at this server, and are ports 80/443 open?). The app is served over HTTP for now."; echo CTRLOPS_NOTICE"="ssl_not_issued; }
```
Certbot failure never fails the run; it produces a warning notice instead.

**`PKG_INSTALL(pkgs, post, label, preferred?)` (`Rn`).** This produces `printf '%b' '<ESCAPED>' | sh`, where `<ESCAPED>` is the script below after `.trim()`, then `\` → `\\`, `'` → `'\''`, newline → the literal `\n`. `<DEBENV>` = `DEBIAN_FRONTEND=noninteractive NEEDRESTART_MODE=a NEEDRESTART_SUSPEND=1`. `<FALLBACK>` = `yum install -y <pkg0> || (<DEBENV> apt update && <DEBENV> apt install -y <pkg0>)`. `<PKGLIST>` = the packages, each single-quoted and space-joined.
```sh
detect_remote_os() {
  OS_ID=""
  OS_ID_LIKE=""
  OS_RELEASE_RAW="$(cat /etc/os-release 2>/dev/null || true)"
  if [ -n "$OS_RELEASE_RAW" ]; then
    OS_ID="$(printf '%s\n' "$OS_RELEASE_RAW" | awk -F= '/^ID=/{gsub(/"/,"",$2); print tolower($2)}' | head -n1)"
    OS_ID_LIKE="$(printf '%s\n' "$OS_RELEASE_RAW" | awk -F= '/^ID_LIKE=/{gsub(/"/,"",$2); print tolower($2)}' | head -n1)"
    echo "Detected OS: ID=${OS_ID:-unknown} ID_LIKE=${OS_ID_LIKE:-unknown}"
  else
    echo "Could not read /etc/os-release, using uname fallback."
    echo "UNAME: $(uname -a 2>/dev/null || true)"
  fi
}

getInstallCommand() {
  _pkg="$1"
  _id="$2"
  _id_like="$3"
  case "$_id" in
    ubuntu|debian)
      echo "<DEBENV> apt update && <DEBENV> apt install -y $_pkg"
      return 0
      ;;
    fedora)
      echo "dnf install -y $_pkg"
      return 0
      ;;
    amzn|amazon)
      if command -v amazon-linux-extras >/dev/null 2>&1; then
        case "$_pkg" in
          redis6) echo "amazon-linux-extras install -y redis6" ;;
          nginx) echo "amazon-linux-extras install -y nginx1 || yum install -y nginx" ;;
          *) echo "yum install -y $_pkg" ;;
        esac
      elif command -v dnf >/dev/null 2>&1; then
        echo "dnf install -y $_pkg"
      else
        echo "yum install -y $_pkg"
      fi
      return 0
      ;;
    centos|rhel)
      if command -v yum >/dev/null 2>&1; then
        echo "yum install -y $_pkg"
      else
        echo "dnf install -y $_pkg"
      fi
      return 0
      ;;
  esac

  case "$_id_like" in
    *debian*)
      echo "<DEBENV> apt update && <DEBENV> apt install -y $_pkg"
      return 0
      ;;
    *rhel*|*centos*|*fedora*)
      if command -v yum >/dev/null 2>&1; then
        echo "yum install -y $_pkg"
      else
        echo "dnf install -y $_pkg"
      fi
      return 0
      ;;
  esac

  echo '<FALLBACK>'
}

run_as_root() {
  _cmd="$1"
  if [ "$(id -u)" -eq 0 ]; then
    sh -lc "$_cmd"
  elif [ -n "$CTRLOPS_NO_SUDO" ]; then
    echo "⚠ Skipped a privileged action — this login has no sudo."
    echo CTRLOPS_NOTICE"="no_sudo
    return 0
  elif [ -n "$CTRLOPS_SUDO_PW" ] && printf '%s\n' "$CTRLOPS_SUDO_PW" | sudo -S -v -p '' 2>/dev/null; then
    printf '%s\n' "$CTRLOPS_SUDO_PW" | sudo -S -p '' sh -lc "$_cmd"
  elif sudo -n true 2>/dev/null; then
    sudo -n sh -lc "$_cmd"
  elif command -v sudo >/dev/null 2>&1; then
    sudo -p '[sudo] password for %u (type here, press Enter): ' sh -lc "$_cmd"
  else
    sh -lc "$_cmd"
  fi
}

install_candidate() {
  _pkg="$1"
  detect_remote_os
  INSTALL_CMD="$(getInstallCommand "$_pkg" "$OS_ID" "$OS_ID_LIKE")"
  if [ -z "$INSTALL_CMD" ]; then
    echo "No install command could be generated for $_pkg"
    return 1
  fi

  echo "Installing $_pkg with: $INSTALL_CMD"
  if run_as_root "$INSTALL_CMD"; then
    return 0
  fi

  echo "Primary install command failed for $_pkg. Trying fallback managers (yum -> apt)..."
  if command -v yum >/dev/null 2>&1; then
    run_as_root "yum install -y $_pkg" && return 0
  fi

  if command -v apt >/dev/null 2>&1; then
    run_as_root "<DEBENV> apt update && <DEBENV> apt install -y $_pkg" && return 0
  fi

  return 1
}

<PREFERRED_BLOCK>
INSTALL_OK=0
if [ -n "$PREFERRED" ]; then
  install_candidate "$PREFERRED" && INSTALL_OK=1
fi
if [ "$INSTALL_OK" -ne 1 ]; then
  for PACKAGE_NAME in <PKGLIST>; do
    if install_candidate "$PACKAGE_NAME"; then
      INSTALL_OK=1
      break
    fi
  done
fi

if [ "$INSTALL_OK" -ne 1 ]; then
  echo "ERROR: Failed to install <label> on this system."
  exit 1
fi

<post>
```
`<PREFERRED_BLOCK>` is `PREFERRED=""`, except when `preferred` is given (redis only):
```sh
detect_remote_os
PREFERRED=""
case "$OS_ID" in
  ubuntu|debian) PREFERRED='redis-server' ;;
  amzn|amazon) PREFERRED='redis6' ;;
  fedora|rhel|centos|rocky|almalinux|ol) PREFERRED='redis' ;;
  *)
    case "$OS_ID_LIKE" in
      *debian*) PREFERRED='redis-server' ;;
      *fedora*|*rhel*|*centos*) PREFERRED='redis' ;;
    esac ;;
esac
```
Note the escaping: `sh` (dash) `printf %b` expands the `\n`. Rigs may simply upload the script, or send it through a heredoc instead; only the behavior has to match.

### 2.6 Deployment Progress modal (`Zb`)

The modal is 1200px wide (max 95vw), 88vh tall, and not closable by mask or Esc. Its title is a pulsing green dot plus "DEPLOYMENT PROGRESS". After a 700 ms "popup ready" delay it primes the session (2.2.1) and starts the first step.

- **Left column (7/24), card "EXECUTION PLAN":**
  - an antd vertical Steps list, one entry per step (`id="step-<id>"`, auto-scrolled to the running step);
  - icon by status: spinner for processing, red X for `error`, green check for `finished`, yellow for `warning`, grey for `skip`, otherwise the step icon;
  - status text: "Running..." | "Failed" | "Completed" | notice label ("HTTPS not set up" / "Skipped: no sudo" / "Boot start skipped", else "Warning") | "Skipped" | "Pending";
  - while steps are still being prepared it shows the tip "Preparing deployment steps...".
  - When finished, a result box appears below the steps:
    - **failure:** "Deployment Failed", with "Fix the cause, then press Reconnect & Retry. It carries on from the failed step."
    - **success:** "Deployment Completed Successfully", or "Deployed with warnings" when any notices exist. Warning lines (`Mb`):
      - sslNotIssued: "HTTPS was not set up. Point the domain's DNS at this server and open ports 80 and 443, then deploy again. The app is on HTTP for now."
      - webServerSkipped: "This login has no sudo, so the web server was not set up. The app answers directly on port {port}." (or "…on its own port." when no port)
      - bootStartSkipped: "The app will not start again by itself after a server reboot (this needs sudo)."
      - packagesSkipped: "Some system packages were skipped because this login has no sudo."

      Then "REACHABLE AT" with a clickable URL that opens in the external browser, and an amber firewall hint: "If it times out, the app is running but a **cloud firewall is blocking port(s) X and Y**. Open inbound `TCP X and Y` in your provider's Security Group (AWS / GCP / Azure) - CtrlOps can't change that from the server."
  - **Notice summary (`Eu`)** over the steps that have notices:
    - `ssl_not_issued` → sslNotIssued; `boot_start_skipped` → bootStartSkipped;
    - `no_sudo` on a step whose id matches `^(install-nginx|install-apache|nginx-config-|apache-config-)` → webServerSkipped;
    - `no_sudo` on `^issue-certificate-` → sslNotIssued;
    - `no_sudo` on `pm2-save` → bootStartSkipped;
    - any other `no_sudo` → packagesSkipped;
    - webServerSkipped suppresses the sslNotIssued line.
  - **Reachable URL (`Fu`).** `host = connection.host || ipAddress || serverName`; `port` = the effective (possibly remapped) port.
    - No domains and no IP proxy, or webServerSkipped: `http://host[:port]`; open ports `[port]`.
    - IP proxy: `http://host[:publicPort unless 80]`; open ports `[publicPort]`.
    - SSL on and not sslNotIssued: `https://<domainsCollected[0]>`; open ports `[publicPort, 443]`.
    - Otherwise: `http://<domain0>[:publicPort unless 80]`.
- **Right column (17/24), card "REAL-TIME STREAMS":** an embedded xterm attached to the `::file-manager` shell. It shows all raw output, and its keystrokes go to `ssh_write`.
- **Footer:**
  - while not complete: **"Abort Mission"** (danger) while running, otherwise "Cancel". During a run it opens a confirm dialog:
    - title "Abort Deployment?";
    - body "The application setup is currently in progress. Terminating now may leave your server in an inconsistent state or orphaned processes.";
    - buttons [Keep Running] [**Stop Execution**] (danger).

    On OK, CtrlOps sets aborted, writes an empty line to the shell (`runRowCommand({command:""})`; it does **not** send Ctrl-C), marks the operation failed ("Deployment aborted by user"), resets the cwd, and closes. Rigs should send `\x03` first.
  - when complete:
    - on failure, **"Reconnect & Retry"**;
    - if `lastError === "SSH_PERMISSION_DENIED"`, **"Fix SSH Permissions"** (amber; fetches the key and opens the guide);
    - primary: **"Finalize & Close"** (green) on success, or **"Close & Troubleshoot"** (danger) on failure.
  - Closing (✕) after success means "Finalize"; otherwise it goes through the abort/cancel logic.
- **Transfers tray:** the run also registers an operation `deployment-<startTs>` (type "process") in the global transfers/operations list, and completes or fails it at the end.

**SSH Permissions Guide** (`Qb`), opened on `SSH_PERMISSION_DENIED`:
- Fetching the server public key goes through the PTY. Parse: accumulate output until `KEY_END`; match `/(ssh-(?:rsa|ed25519|ecdsa|dss)\s+[A-Za-z0-9+/=]+(?:[^\s\n\r]+)?)/`. If the output contains `NO_KEY_FOUND`, the key is "". Otherwise take the text between the last `START_KEY` and `KEY_END`.
  ```sh
  echo "START_KEY"; (cat ~/.ssh/id_ed25519.pub || cat ~/.ssh/id_rsa.pub || cat ~/.ssh/id_ecdsa.pub || echo "NO_KEY_FOUND") && echo "KEY_END:"$?;
  ```
- UI:
  - title "SSH Permissions Guide";
  - a banner: "SSH Authentication Required" / "Your server needs a valid SSH key to clone this repository. Follow these steps to fix it.";
  - "💡 Pro Tip": if this is a **public** repo, use the **HTTPS** URL instead;
  - three steps:
    1. "Copy your server's Public Key": shows the key and a "📋 Copy Full Key" button (toast "Public Key copied to clipboard!");
    2. "Add the key to GitHub", with two options:
       - "Option A - Deploy Key" (Recommended): repository → Settings → Deploy keys → "Add deploy key", title e.g. `my-server` → "Add key";
       - "Option B - Global SSH Key" (All Repos): GitHub.com → profile photo → Settings → SSH and GPG keys → "New SSH key". "This grants access to all your repositories from this server.";
    3. "Retry the deploy": "After adding the key in GitHub, press Retry. The deploy carries on from the clone step. Steps that already finished are not run again.";
  - buttons [Retry] (which runs Reconnect & Retry) and [Close].
- CtrlOps never **generates** a server key. If none exists, the guide shows an empty key. Rigs could offer `ssh-keygen -t ed25519 -N "" -f ~/.ssh/id_ed25519` here.

### 2.7 Error/edge states summary

| Situation | Behavior |
|---|---|
| Shell not connected at start | prime reopens the shell (2.2.1) |
| Step non-zero exit | Step `error`, run stops, footer shows Reconnect & Retry |
| git clone auth failure | `SSH_PERMISSION_DENIED`: auto-fetch key, "Fix SSH Permissions" |
| No output past the step timeout | `DEPLOYMENT_HANG_TIMEOUT`, one automatic reconnect+retry |
| Port busy | Automatic remap to the next free port within +100, skipping the public proxy port |
| No free port | Step fails: `No free port found near {port}.` |
| Port 80/publicPort held by the other web server | Run fails with the conflict message |
| No sudo | Privileged parts are skipped, the step becomes `warning`, and the app still runs on its port |
| Certbot fails | Warning `ssl_not_issued`, served over HTTP |
| Target folder exists | Create button disabled (form-level). The clone step would also wipe an existing git folder |

### 2.8 Tauri invokes used by Deployments

- `ssh_open_shell { sessionId: "<sid>::file-manager", cols, rows, onData: Channel<string> }`
- `ssh_write { sessionId, data }`: every step command, the primed password, and user keystrokes
- `ssh_resize { sessionId, cols, rows }`, `ssh_close_shell { sessionId }`
- `ssh_execute_command { sessionId, command }`: only for the target-folder existence check, on the main exec session
- `github_oauth_post { url, body }`: device-code start and token poll
- Outside Tauri: `fetch("https://nodejs.org/dist/index.json")` and the GitHub REST calls (2.4); opening external URLs (`verification_uri`, the reachable URL)

### 2.9 Managing deployed apps (PM2 tab, cross-reference only)

The deployment's lasting identity is the PM2 process named `<env>-<slug>`, listed in the PM2 tab. The commands it uses go through `ssh_execute_command` and are built by `Mte`/`Ld`:
```sh
PATH='<nodeBinDir>':"$PATH" NODE_OPTIONS='<opts>' '<pm2Path>' <args> </dev/null; echo "__PM2_EXIT__$?"
```
(the `PATH=` prefix appears only when the node dir is known). Parse with `/__PM2_EXIT__(\d+)\s*$/`: the text before the match is the output, and the number is the exit code. A missing number means "no exit status".

| Action | `args` | Confirm dialog |
|---|---|---|
| List | `jlist` (JSON array) | — |
| Restart | `restart '<name>'` | "Restart {name}?" / "The process will restart. Traffic drops briefly." [Restart] |
| Reload | `reload '<name>'` | "Reload {name}?" / "A fork process restarts on reload — traffic drops briefly." (cluster: "All N instances reload one at a time — no downtime.") |
| Stop | `stop '<name>'` | "Stop {name}?" / "The process stops serving traffic until started again." [Stop, danger] |
| Start | `start '<name>'` | — |
| Delete | `delete '<name>'` | "Delete {name}?" / "This removes the process from PM2." [Delete, danger] |
| Scale | `scale '<name>' <n>` | "Scale to 0" confirmation when n = 0 |
| Restart all | `restart all` | "Restart all processes?" |
| Save | `save` (UI), `save --force` (silent) | — |
| Resurrect | `resurrect` | — |

**Deleting from PM2 does not remove the cloned folder, `.env`, or the `/etc/nginx/conf.d/ctrlops_<key>.conf` (or Apache) vhost.** CtrlOps has no full "delete deployment" cleanup and no "redeploy" action. Re-running the wizard with the same name and environment is blocked by the folder-exists check, so the user must delete the folder in the File Manager first. Suggested Rigs additions, which are not CtrlOps behavior:
- **Redeploy:** in the folder, `git pull` + install + build + `pm2 restart`.
- **Delete deployment:** `pm2 delete` + `pm2 save`, remove the vhost and reload nginx, and remove the folder after confirmation.

### 2.10 Local persistence

- **GitHub token:** IndexedDB database `DevOpsFlow` (version 21), object store `github_integration` (keyPath `id`), record `{ id: "primary", token: "<gho_…>" }`. The record is encrypted with the app's credential-vault master key. If the vault cannot encrypt, the save fails with "CtrlOps cannot encrypt data on this device…". **Rigs: store this in the Keychain.**
- **Deployments: nothing is persisted.** The form values, step plan, and run log live only in memory for the duration of the modal. They are not saved per server, and there is no history.
- The server's saved SSH password (`connection.password`, from the connections store) is read to prime `CTRLOPS_SUDO_PW` in the shell.


---

## 3. Backup

Source of truth (CtrlOps bundles): `InstanceDetailsPage-BYSULllB.js` lines ~28200-33530 (UI, hooks `$T`, `b2`, `y2`, `k2`, `E2`, `P2`, `A2`, `G2`, `H2`, `W2`, `J2`, view builders `lT`/`dT`/`pT`…); `index-CdPzdaog.js` lines ~34300-39500 (remote job runner, backup engine shell, parsers, destination store `G7`, badge poller `J7`); `useBackupTracking-Cid1uwNq.js` lines ~250-1000 (restore points, browse, precheck, restore body, rclone install) and ~35100-35640 (run/attach/follow/cancel engine `T$`).

### 3.1 What it does (scope)

* **What is backed up:** a single **folder (or file) on the server**, archived with `tar -czf` (gzip tarball). The Backup tab only creates jobs of kind `files`. (The same engine also supports Docker **volumes** and **bind folders** (`kind: "volume"`), but those jobs are created from the Docker tab; in the Backup tab they show as read-only rows with an "Open in Docker" action, and only when the user is sudo-capable. **No database dumps** exist — databases are only covered by backing up their data folder.) Rigs: implement `files` jobs; treat docker rows as out of scope or read-only.
* **Where to:** **S3-compatible object storage via `rclone`** installed on the server (providers: AWS S3, MinIO, Wasabi, Backblaze B2, Hetzner, DigitalOcean Spaces, Cloudflare R2, Other S3-compatible). The engine also has a `local` destination type (archives kept on the server under `$ROOT/archives/<folder>`), but the Backup-tab form hard-codes `destinationType: "s3"` (the "Destination Type" select is disabled with the single option "S3-Compatible Storage").
* **Data never transits the desktop app.** The server streams `tar | tee(sha256sum, wc -c) | rclone rcat` directly to S3. The app only writes job definitions and an rclone config onto the server and reads status back.
* **Scheduling:** via the **login user's crontab** on the server (one line per job, tagged `# job_<id>`), plus one `@reboot` recovery line. Manual ("Manual") jobs have no crontab line. Runs are executed by a generated `run.sh` stored on the server.
* **Retention:** "Keep last N backups" (1-1000, default 7) — after each successful upload the run prunes older archives of that job in the destination.
* **Integrity:** every archive gets a JSON **manifest** (`<archive>.json`) with byte count + SHA-256; upload size is verified with `rclone lsjson --stat`; restore verifies SHA-256 before extracting.
* **Restore:** to a **new folder** (default `<source>-restored-YYYYMMDD-HHMM`) or **over the source folder** (typed confirmation). Also "Restore from a destination…" which browses any saved destination → server folder → backed-up folder → restore point (works for backups made by other servers/devices).
* **Tracking UI:** stats cards, job list with health dot (ok / failed / late / never / off), next run in server time, last run, expandable details (runs history, restore points), run log viewer, live progress for runs/restores (runs survive app restarts — they are detached on the server and re-attached).
* **Not present:** encryption of archives (only S3 server-side encryption flags), notifications to alert channels on backup failure (none found — only in-app toasts and a sidebar badge "N backups failed or are late"), incremental backups, AI.

### 3.2 Architecture overview

1. **SSH session.** All backup traffic uses a dedicated session id `instance-<tabId>_backup` (or `main-connection_backup`) — `backupSessionId` — separate from the main/terminal/sftp sessions. Rigs: a separate SSH channel/connection for long-running backup calls is recommended so they don't block other features.
2. **Remote script execution wrapper** (`Go` in index-CdPzdaog.js). Every backup script is executed through Tauri `invoke("ssh_execute_private_command_with_stdin", { sessionId, command, stdin, timeoutMs, outputFilter? })`. The script body is **sent on stdin** (never on the command line), together with optional *secrets* (rclone config) and optional sudo password. Returns `{ output|stdout, stderr, exitCode, timing? }`. See §3.4.
3. **Access mode** (`access`): `plain` (run as login user), `sudoNoPassword` (`sudo -n`), `sudoPassword` (password piped to `sudo -S`). **The Backup tab runs everything as `plain`** (login user) — jobs are `runAs: "login"`. Only *Install rclone* (and *Install cron* / *Start cron*) need root.
4. **Server-side root folder** `$ROOT`:
   * login user (uid ≠ 0): `$HOME/.local/share/ctrlops/backups`
   * root (uid 0): `/var/lib/ctrlops/backups`
   Rigs should use its own name, e.g. `$HOME/.local/share/rigs/backups` and `/var/lib/rigs/backups`, and change every marker accordingly (see §3.18 "Renaming").
5. **Detached job runner** (generic, used for "Run backup now" and "Restore"): a launcher script creates `~/.cache/ctrlops/jobs/<32hex>/` with `job.sh` + `run.sh`, starts it with `setsid`/`nohup`, and returns immediately with `JOB=started jobId=…`. The app then **polls** the job log (`FOLLOW` script) every 2 s, reading new bytes by offset. This is what makes runs survive app restarts / dropped SSH.
6. **Local state** (desktop): S3 destinations (with secrets) in an encrypted local store; in-flight detached runs in `localStorage` for re-attach; nothing else — **job definitions live on the server** (`$ROOT/jobs/<id>/job.json`), which is the source of truth.

### 3.3 Server file layout (created by the scripts)

```
$ROOT/                         0700 (or 2750 group / 0750 acl when root with SUDO_USER)
  .read                        "user" | "root" | "group" | "acl" (how non-root can read)
  server-id                    random 32 hex, only if no /etc/machine-id
  recover.sh                   @reboot recovery script (rendered below)
  recover.log                  recovery log (last 200 lines kept)
  jobs/<jobId16hex>/
      job.json                 job definition (JSON, see §3.5)
      run.sh                   generated per-job run script (rewritten on every Save)
      current                  present only while a run is alive: "runId=… pid=… startedAt=… step=… boot=…"
      cancel                   flag file written by Cancel
  runs/<jobId>/<RUN>.json      one run record per run (RUN = YYYYMMDDTHHMMSSZ-xxxx); keep 50 (+20 skipped)
  runs/<jobId>/<RUN>.log       run log; keep 30
  status/<jobId>.last.json     last run record + lastSuccessAt/lastSuccessFile/lastRealStatus
  state/<jobId>.stopped        docker containers stopped by a run (volume jobs only)
  destinations/<destId16hex>.conf   rclone config (0600), first line "# ctrlops-rev:<8hex>"
  archives/<folder>/           local destination archives (unused by Backup tab)
  pre-restore/<folder>/        safety copies before in-place volume restore (docker only)
  tmp/                         temp files (0700)
  locks/                       flock files / mkdir locks (0700)
```

Detached job runner area (separate): `~/.cache/ctrlops/{jobs,locks}` when plain; `/var/lib/ctrlops/jobs` + `/run/ctrlops/locks` when running as root.

Remote object layout in the bucket:
```
<bucket>/<path>/<serverFolder>/<folder>/<prefix><archiveBase>-<YYYYMMDDTHHMMSSZ>-<4hex>.tar.gz
<bucket>/<path>/<serverFolder>/<folder>/<prefix><archiveBase>-<YYYYMMDDTHHMMSSZ>-<4hex>.tar.gz.json   (manifest)
```
* `serverFolder` = `<hostname -s, sanitized [A-Za-z0-9._-], ≤40>-<first 8 hex of /etc/machine-id | /var/lib/dbus/machine-id | $ROOT/server-id>` e.g. `web1-a1b2c3d4`. Computed on the server by `server_folder` at first Save and baked into job.json/run.sh (the placeholder `__CTRLOPS_SERVER_FOLDER__` is sed-replaced on the server).
* `folder` (files job) = `_files/<slug>-<first 8 chars of jobId>`; slug = `archiveBase`.
* `archiveBase` (files job) = slug of job name (fallback: leaf of the path): lowercase, `[^a-z0-9._-]+` → `-`, trim leading/trailing `-`/`.`, max 40 chars, fallback `files`.
* volume job: `folder` = volume name; bind job: `folder` = `bind-<first 8 hex of sha256(path)>`.
* RDIR (rclone remote dir) = `[bucket, path, serverFolder, folder]` each stripped of leading/trailing `/`, empty parts dropped, joined with `/`.
* Restore-point name parsing regex: `-(\d{8}T\d{6}Z-[0-9a-f]{4})\.tar\.gz$`; the part before it must end with `archiveBase`; what precedes is the `prefix` (≤32 chars, `[A-Za-z0-9._-]*`). Per-job prune/delete pattern: `^<escaped prefix><escaped base>-[0-9]{8}T[0-9]{6}Z-[0-9a-f]{4}\.tar\.gz$`.

### 3.4 Remote execution wrapper (exact)

Used for every backup call. Inputs: `script` (text), `access` (`plain` | `sudoNoPassword` | `sudoPassword`), `password` (sudo), `secrets` (array of strings; the Backup tab only ever passes 0 or 1 secret = the rclone config text), `timeoutMs`, `label` (log only).

**command** = `sh -c '<L>'` where `<L>` is (single-quote-escaped):

```
[sudoPassword only:] IFS= read -r p; 
t=$(mktemp 2>/dev/null) || exit 125; trap 'rm -f "$t"' EXIT; trap 'exit 129' HUP; trap 'exit 130' INT; trap 'exit 143' TERM; 
[if N secrets:] sec=; n=0; while [ $n -lt N ] && IFS= read -r l; do sec="$sec $l"; [ "$l" = . ] && n=$((n + 1)); done; 
head -c <BYTES> > "$t"; <RUN>; r=$?; rm -f "$t"; exit $r
```
`<BYTES>` = UTF-8 byte length of the *script part* of stdin (see below). `<RUN>`:

| access | no secrets | with secrets |
|---|---|---|
| plain | `sh "$t"` | `printf '%s\n' $sec \| sh "$t"` |
| sudoNoPassword | `sudo -n sh "$t"` | `printf '%s\n' $sec \| sudo -n sh "$t"` |
| sudoPassword | `printf '%s\n' "$p" \| sudo -k -S -p '' sh "$t"` | `printf '%s\n' "$p" \| sudo -k -S -p '' -v \|\| exit; { printf '%s\n' "$p"; printf '%s\n' $sec; } \| sudo -k -S -p '' sh "$t"` |

Rendered examples:
```
sh -c 't=$(mktemp 2>/dev/null) || exit 125; trap '\''rm -f "$t"'\'' EXIT; trap '\''exit 129'\'' HUP; trap '\''exit 130'\'' INT; trap '\''exit 143'\'' TERM; head -c 24 > "$t"; sh "$t"; r=$?; rm -f "$t"; exit $r'
sh -c 't=$(mktemp 2>/dev/null) || exit 125; trap '\''rm -f "$t"'\'' EXIT; trap '\''exit 129'\'' HUP; trap '\''exit 130'\'' INT; trap '\''exit 143'\'' TERM; sec=; n=0; while [ $n -lt 1 ] && IFS= read -r l; do sec="$sec $l"; [ "$l" = . ] && n=$((n + 1)); done; head -c 92 > "$t"; printf '\''%s\n'\'' $sec | sh "$t"; r=$?; rm -f "$t"; exit $r'
sh -c 'IFS= read -r p; t=$(mktemp 2>/dev/null) || exit 125; trap '\''rm -f "$t"'\'' EXIT; trap '\''exit 129'\'' HUP; trap '\''exit 130'\'' INT; trap '\''exit 143'\'' TERM; head -c 24 > "$t"; printf '\''%s\n'\'' "$p" | sudo -k -S -p '\'''\'' sh "$t"; r=$?; rm -f "$t"; exit $r'
sh -c 'IFS= read -r p; t=$(mktemp 2>/dev/null) || exit 125; trap '\''rm -f "$t"'\'' EXIT; trap '\''exit 129'\'' HUP; trap '\''exit 130'\'' INT; trap '\''exit 143'\'' TERM; sec=; n=0; while [ $n -lt 1 ] && IFS= read -r l; do sec="$sec $l"; [ "$l" = . ] && n=$((n + 1)); done; head -c 92 > "$t"; printf '\''%s\n'\'' "$p" | sudo -k -S -p '\'''\'' -v || exit; { printf '\''%s\n'\'' "$p"; printf '\''%s\n'\'' $sec; } | sudo -k -S -p '\'''\'' sh "$t"; r=$?; rm -f "$t"; exit $r'
```

**stdin** = `[password + "\n" if sudoPassword]` + `[for each secret: base64(UTF-8 secret) split into 76-char lines, each + "\n", then a line "."]` + *script part*.
*Script part* = `[for i in 1..N: S<i>=; while IFS= read -r l && [ "$l" != . ]; do S<i>="$S<i>$l"; done; l=\n]` + `exec </dev/null\n` + script (+ "\n" if not ending in newline).

So inside a script, `$S1` holds the **base64** of secret #1 and scripts decode it with `printf '%s' "$S1" | base64 -d > file`. Example stdin for one secret `CONF` and script `echo hi`:
```
Q09ORg==
.
S1=; while IFS= read -r l && [ "$l" != . ]; do S1="$S1$l"; done; l=
exec </dev/null
echo hi
```

After the call: output is redacted (secret values replaced) before logging. If `access != plain` and `exitCode != 0`, the stderr/stdout is classified into a sudo failure:
* `notSudoer` if `/is not in the sudoers file|not allowed to execute|may not run sudo|afraid I can'?t do that|is not allowed to run sudo/i`
* `rejected` if `/incorrect password attempt|incorrect authentication attempt|Sorry, try again|Authentication failed/i`
* `needsPassword` if `/a password is required|interactive authentication is required|authentication is required|no tty present and no askpass|a terminal is required/i`
Mapped to error kinds `sudo_not_sudoer`, `sudo_rejected`, `sudo_needs_password`.

### 3.5 Data models

**Job (job.json on server; also the in-app job object).** Built by `GQ` from the form draft:
```json
{"schema":1,"id":"0123456789abcdef","rev":"89abcdef","kind":"files","runAs":"login","name":"My site","source":{"type":"files","name":null,"path":"/var/www/site"},"folder":"_files/my-site-01234567","archiveBase":"my-site","serverFolder":"__CTRLOPS_SERVER_FOLDER__","volLock":null,"destination":{"id":"fedcba9876543210","name":"offsite","type":"s3","provider":"aws","bucket":"my-bucket","path":"backups","region":"eu-central-1","endpoint":null,"canDelete":true,"iam":false,"bwlimit":null},"schedule":{"preset":"day","cron":"0 3 * * *"},"lateAfter":90000,"prefix":"","keepLast":7,"stopContainers":false,"enabled":true,"timeoutSec":43200,"surface":"backup_tab","createdAt":"2026-01-01T00:00:00Z","updatedAt":"2026-01-01T00:00:00Z","appVersion":"1.2.3"}
```
Field rules:
* `id`: 16 random lowercase hex (`crypto.getRandomValues`); `rev`: 8 random hex, **new rev on every save** (optimistic concurrency: save sends `BASEREV` = rev the UI loaded; server refuses with `fail=rev` if job.json has another rev).
* `kind`: `"files"` (Backup tab) | `"volume"` (Docker tab). `runAs`: `"login"` for files (`"root"` default for volume).
* `name`: trimmed, 1-80 chars, unique (case-insensitive) among files jobs of this server.
* `source`: `{type:"files", name:null, path:"/abs/path"}`; path trimmed, trailing `/` removed (except `/`).
* `destination`: snapshot of destination without secrets: `{id,name,type:"s3",provider,bucket,path,region|null,endpoint|null,canDelete,iam,bwlimit|null}` (`bwlimit` from `--bwlimit` flag) — or `{type:"local", …nulls, canDelete:true}`.
* `schedule`: `{preset, cron}`; presets `minute:"* * * * *"`, `hour:"0 * * * *"`, `day:"0 3 * * *"`, `week:"0 3 * * 0"`, `month:"0 3 1 * *"`, `year:"0 3 1 1 *"`, `custom`. The cron must match `/^[0-9*/, -]+$/` with exactly 5 fields.
* `enabled`: false ⇒ manual only (no crontab line). Form "Manual" maps to `{schedule:{preset:"day",cron:"0 3 * * *"}, enabled:false}`.
* `lateAfter` (seconds or null): computed from the cron in the **server timezone**: simulate the next fire times (up to 2 years, up to 5000 occurrences, stopping early after 4 weeks once ≥2 found, or ≥13 when sparse), take the **max gap** between consecutive runs, `round(gap/1000)+3600`. Null if <2 occurrences. Used for the "late" health state.
* `prefix` (≤32, `[A-Za-z0-9._-]*`, Backup tab always `""`), `keepLast` (1-1000), `stopContainers` (volume only), `timeoutSec` 43200 (12 h), `surface` (`"backup_tab"`), `createdAt`/`updatedAt` ISO without ms (`2026-01-01T00:00:00Z`), `appVersion`.
* `volLock`: volume jobs only, `vol-<fnv16(volume or path)>` (see FNV below).
* `serverFolder`: null in the draft ⇒ replaced with the placeholder `__CTRLOPS_SERVER_FOLDER__` in the uploaded files, substituted on the server.

FNV helper `W6(s)` (used for lock names): two 32-bit FNV-1a passes over the string's code points with seeds `2166136261` and `16777619`, multiplier `16777619`, each rendered as 8 hex → 16 hex chars.

**Destination (local only; stored on the desktop).** IndexedDB store `backupDestinations` (keyPath `id`) inside CtrlOps' encrypted vault (`vaultOff` when no master key → destinations unusable, notice "vault" shown). Record:
```json
{ "id":"<16hex>", "name":"offsite-backups", "provider":"aws|minio|wasabi|b2|hetzner|digitalocean|r2|other",
  "endpoint":"", "region":"eu-central-1", "bucket":"my-bucket", "path":"backups",
  "accessKeyId":"AKIA…", "secretAccessKey":"…", "iam":false, "flags":"--s3-storage-class STANDARD_IA",
  "canDelete":true, "rev":"<8hex>", "usedBy":[{"serverId":"<connection id>","jobId":"<16hex>"}],
  "createdAt":"ISO", "updatedAt":"ISO" }
```
* `rev` changes only when provider/endpoint/region/accessKeyId/secretAccessKey/iam/flags change. When rev changes, every server that uses it gets the new rclone config the next time its Backup tab (or badge poller) reads (config sync, §3.10.9). Toast: "Servers get the new keys when you open them: N."
* `usedBy` tracks which server/job references it; delete is refused while `usedBy` is non-empty ("N backups use this destination.").
* Rigs: store in Keychain (secret) + app DB (non-secret fields).

Providers table (`jE`):

| key | label | rclone provider | endpoint | endpoint template | default region | path style |
|---|---|---|---|---|---|---|
| aws | AWS S3 | AWS | region | `https://s3.{region}.amazonaws.com` | us-east-1 | no |
| minio | MinIO | Minio | required | | us-east-1 | yes |
| wasabi | Wasabi | Wasabi | region | `https://s3.{region}.wasabisys.com` | us-east-1 | no |
| b2 | Backblaze B2 | Other | region | `https://s3.{region}.backblazeb2.com` | us-west-004 | no |
| hetzner | Hetzner Object Storage | Other | region | `https://{region}.your-objectstorage.com` | fsn1 | no |
| digitalocean | DigitalOcean Spaces | DigitalOcean | region | `https://{region}.digitaloceanspaces.com` | nyc3 | no |
| r2 | Cloudflare R2 | Cloudflare | required | | auto | no |
| other | Other S3-compatible | Other | required | | us-east-1 | yes |

Effective endpoint: explicit endpoint (prefixed `https://` if no scheme, trailing `/` stripped) else template with region (or default region).

Destination validation (`AF`): name required, ≤40 chars, unique case-insensitive ("A destination with this name exists."); provider required; unless `iam`: accessKeyId and secretAccessKey required and without control chars; bucket required, `^[A-Za-z0-9][A-Za-z0-9._-]{1,62}$`; region required, `^[A-Za-z0-9._:/@-]+$`; endpoint required when provider endpoint=`required`, and must match `^https?://[A-Za-z0-9.-]+(?::\d{1,5})?(?:/[A-Za-z0-9._~/-]*)?$`; path `^[A-Za-z0-9._/-]*$` and no `..` segment; flags must parse (below).

Allowed "Additional flags" (whitespace separated, `--flag=value` or `--flag value`, values must match `^[A-Za-z0-9._:/@-]+$`):

| flag | rclone config key | allowed values |
|---|---|---|
| `--s3-storage-class` (alias `--storage-class`) | storage_class | STANDARD, STANDARD_IA, ONEZONE_IA, INTELLIGENT_TIERING, GLACIER_IR (GLACIER / DEEP_ARCHIVE accepted only for imported legacy jobs → "needs thaw") |
| `--s3-upload-cutoff` | upload_cutoff | any |
| `--s3-acl` | acl | private, bucket-owner-full-control |
| `--s3-server-side-encryption` | server_side_encryption | any |
| `--s3-sse-kms-key-id` | sse_kms_key_id | any |
| `--s3-no-check-bucket` | no_check_bucket | boolean (no value or `=true`) |
| `--s3-disable-checksum` | disable_checksum | boolean |
| `--bwlimit` | (none — passed on the rclone command line) | any |
Errors: unknown flag → "CtrlOps does not accept the flag X."; bad value → "CtrlOps does not accept the value V for X."

**rclone config text (the secret, `RF`).** Written to `$ROOT/destinations/<destId>.conf` (0600). Lines:
```
# ctrlops-rev:<rev>
[dest]
type = s3
provider = <rcloneProvider>
env_auth = true                               (IAM)   | env_auth = false + access_key_id = … + secret_access_key = …
region = <region or provider default>
endpoint = <effective endpoint>               (omitted for aws when the user left endpoint empty)
force_path_style = true                       (minio, other)
<config key> = <value>                        (one per mapped flag)
```
Example:
```
# ctrlops-rev:0a1b2c3d
[dest]
type = s3
provider = AWS
env_auth = false
access_key_id = AKIAEXAMPLE
secret_access_key = SECRETEXAMPLE
region = eu-central-1
storage_class = STANDARD_IA
```

**Run record** (`$ROOT/runs/<jobId>/<RUN>.json`, written by `write_rec`, one line):
```json
{"runId":"20260101T030000Z-1a2b","jobId":"…","trigger":"cron|manual","status":"running|success|partial|failed|skipped|interrupted|cancelled","step":"lock|recover|precheck|stop|archive|start|verify|upload|manifest|prune|done","errorKind":null|"…","reason":null|"…","exitCode":null|0,"file":null|"name.tar.gz","bytes":null|123,"sha256":null|"…","startedAt":"ISO","finishedAt":null|"ISO","durationSec":null|12,"pid":123,"bootId":"…","stopped":0,"started":0,"notStarted":0,"pruned":0,"pruneError":false,"needBytes":null,"freeBytes":null,"warnings":["files_changed","prune_failed","restart_failed","future_archives","cannot_delete"]}
```
`$ROOT/status/<jobId>.last.json` = the last record with 3 extra fields appended: `"lastSuccessAt"` (finishedAt of last success/partial), `"lastSuccessFile"`, `"lastRealStatus"` (last status that was not `skipped`).

**Manifest** (`<archive>.json`, uploaded next to the archive, one line):
```json
{"schema":1,"kind":"files","source":{"type":"files","name":null,"path":"/var/www/site"},"folder":"_files/my-site-01234567","serverFolder":"web1-a1b2c3d4","jobId":"0123456789abcdef","runId":"20260101T030000Z-1a2b","bytes":123456,"sha256":"<64hex>","createdAt":"2026-01-01T03:00:12Z","volume":null,"appVersion":"1.2.3"}
```
(`volume` = `{"driver":…,"options":…,"labels":…}` for volume jobs.)

### 3.6 Shared shell fragments (verbatim)

Every script below is a concatenation of these fragments plus a specific body. In the script listings, `#@include NAME` means "paste fragment NAME here verbatim". Rendered from the CtrlOps source (constants already substituted: `Dh`=1 GiB → 1048576 KiB, chunk sizing 16-512 MiB, `MINRC` 1.60.0).

#### L_PATH
PATH hardening (`dr`).

```sh
PATH="${PATH:-/usr/bin:/bin}:/usr/local/sbin:/usr/local/bin:/usr/sbin:/sbin:/usr/bin:/bin"; export PATH
```

#### L_ROOT
Pick $ROOT by uid (`oa`).

```sh
if [ "$(id -u)" = 0 ]; then ROOT=/var/lib/ctrlops/backups; else [ -n "${HOME:-}" ] || { echo "BK=error reason=home"; exit 0; }; ROOT="$HOME/.local/share/ctrlops/backups"; fi
```

#### L_BOOT
Boot id for liveness checks (`ws`).

```sh
BOOT=$(cat /proc/sys/kernel/random/boot_id 2>/dev/null) || BOOT=; [ -n "$BOOT" ] || BOOT=none
```

#### L_JSONVAL
JSON value helpers (`sk`).

```sh
jv() { if [ -n "$1" ]; then printf '"%s"' "$1"; else printf null; fi; }
nv() { if [ -n "$1" ]; then printf '%s' "$1"; else printf null; fi; }
now_iso() { date -u +%Y-%m-%dT%H:%M:%SZ; }
```

#### L_ISO
ISO-8601 → epoch in awk (`Eu`).

```sh
ISO_AWK='function ep(s,  a, y, m, d) { if (split(s, a, /[-T:.Z+]/) < 6) return -1; y = a[1] + 0; m = a[2] + 0; d = a[3] + 0; if (m <= 2) { y--; m += 12 } return (365 * y + int(y / 4) - int(y / 100) + int(y / 400) + int((153 * (m - 3) + 2) / 5) + d - 719469) * 86400 + a[4] * 3600 + a[5] * 60 + a[6] }'
iso_epoch() { printf '%s\n' "$1" | awk "$ISO_AWK"' { print ep($0) }'; }
```

#### L_MKD
mkdir with mode; DM from $ROOT/.read (`G8`).

```sh
mkd() { [ -d "$1" ] && return 0; mkdir -p "$1" && chmod "$2" "$1"; }
case "$(cat "$ROOT/.read" 2>/dev/null)" in group) DM=2750 ;; acl) DM=0750 ;; *) DM=0700 ;; esac
```

#### L_LOCKS
flock (fd 8 / fd 7) with mkdir fallback (`aa`).

```sh
HELD=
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
lock_7() { if command -v flock >/dev/null 2>&1; then exec 7>>"$ROOT/locks/$1" && flock -n 7; return; fi; mk_lock "$1"; }
```

#### L_KILLTREE
Kill all descendants of $$ (`q8`).

```sh
kill_tree() {
  kt=$(ps -e -o pid= -o ppid= 2>/dev/null | awk -v root=$$ '{ par[$1] = $2 } END { for (p in par) { q = p; n = 0; while ((q in par) && q != root && n < 64) { q = par[q]; n++ } if (q == root && p != root) printf "%s ", p } }')
  [ -n "$kt" ] && kill -TERM $kt 2>/dev/null; return 0
}
```

#### L_RECORDS
Run-record helpers: mark interrupted, write last.json, prune records (`ik`).

```sh
rec_field() { sed -n "s/.*\"$2\":\"\\([^\"]*\\)\".*/\\1/p" "$1" 2>/dev/null | head -n 1; }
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
}
```

#### L_LEFTOVERS
Restart docker containers a previous run stopped (`ku`; docker only).

```sh
leftover_ok() {
  lo_i=$(docker inspect -f '{{.State.Running}} {{.State.FinishedAt}}' "$1" 2>/dev/null) || { docker info >/dev/null 2>&1 || return 5; return 2; }
  [ "${lo_i%% *}" = false ] || return 3
  lo_e=$(iso_epoch "${lo_i#* }")
  [ -n "$lo_e" ] && [ "$lo_e" -ge $(( $2 - 5 )) ] && [ "$lo_e" -le $(( $2 + 300 )) ] && return 0
  return 4
}
start_leftovers() {
  sl_f=$1; LEFT=0; LEFTFAIL=0; LEFTDOWN=0; [ -f "$sl_f" ] || return 0
  : > "$sl_f.keep"
  while read -r sl_c sl_e; do
    case "$sl_c" in ''|*[!0-9a-f]*) continue ;; esac
    case "$sl_e" in ''|*[!0-9]*) continue ;; esac
    leftover_ok "$sl_c" "$sl_e"; sl_r=$?
    if [ "$sl_r" = 0 ]; then
      if docker start "$sl_c" >/dev/null 2>&1; then LEFT=$((LEFT + 1)); say "Started $sl_c again: an earlier run stopped it."
      else LEFTFAIL=$((LEFTFAIL + 1)); printf '%s %s\n' "$sl_c" "$sl_e" >> "$sl_f.keep"; say "Could not start $sl_c."; fi
    elif [ "$sl_r" = 5 ]; then LEFTDOWN=$((LEFTDOWN + 1)); printf '%s %s\n' "$sl_c" "$sl_e" >> "$sl_f.keep"; say "Docker does not answer. $sl_c stays on the list for the next run."
    else say "Left $sl_c as it is (rule $sl_r)."; fi
  done < "$sl_f"
  if [ -s "$sl_f.keep" ]; then chmod 0600 "$sl_f.keep"; mv -f "$sl_f.keep" "$sl_f"; else rm -f "$sl_f" "$sl_f.keep"; fi
  return 0
}
```

#### L_REFUSED
Refused / risky path checks (`aF`).

```sh
refused_path() {
  rp_p=$(printf '%s' "$1" | sed -e 's#//*#/#g' -e 's#\(.\)/$#\1#' -e 's#^/var/run$#/run#' -e 's#^/var/run/#/run/#')
  case "$rp_p" in /|/proc|/proc/*|/sys|/sys/*|/dev|/dev/*|/run|/run/*|/boot|/boot/*|/var/lib/docker|/var/lib/docker/*|/run/docker.sock|/run/docker.sock/*|/var/lib/ctrlops/backups|/var/lib/ctrlops/backups/*) return 0 ;; "$ROOT"|"$ROOT"/*|"${ROOTP:-$ROOT}"|"${ROOTP:-$ROOT}"/*) return 0 ;; */.local/share/ctrlops/backups|*/.local/share/ctrlops/backups/*) return 0 ;; esac
  return 1
}
risky_path() {
  refused_path "$1" && return 0
  case "$rp_p" in /etc|/etc/*|/root|/root/*) return 0 ;; esac
  return 1
}
```

#### L_SIZING
Disk/RAM/chunk sizing helpers (`JF`).

```sh
need_temp_kb() { echo $(( $1 + ($1 + 9) / 10 + 1048576 )); }
need_restore_kb() { echo $(( $1 + $2 + 1048576 )); }
chunk_mib() { c=$(( ($1 + 9215999) / 9216000 )); [ "$c" -lt 16 ] && c=16; [ "$c" -gt 512 ] && c=512; echo "$c"; }
free_kb() { df -Pk "$1" 2>/dev/null | awk 'NR==2 { print $4 }'; }
mem_kb() { awk '/^MemAvailable:/ { print $2 }' /proc/meminfo 2>/dev/null; }
```

#### L_RCLONE_KIND
Classify rclone stderr into an error kind (`ck`).

```sh
rclone_kind() {
  if grep -Eqi 'SignatureDoesNotMatch|InvalidAccessKeyId|InvalidToken|AuthorizationHeaderMalformed|ExpiredToken|InvalidClientTokenId|NoCredentialProviders|no valid credential' "$1"; then echo destination_auth
  elif grep -Eqi 'NoSuchBucket|bucket does not exist|bucket not found' "$1"; then echo bucket_missing
  elif grep -Eqi 'InvalidObjectState|restore is in progress|storage class' "$1"; then echo needs_thaw
  elif grep -Eqi 'AccessDenied|Access Denied|403' "$1"; then echo "${2:-destination_auth}"
  elif grep -Eqi 'no such host|connection refused|i/o timeout|dial tcp|network is unreachable|x509|certificate|TLS handshake|context deadline exceeded|timeout awaiting' "$1"; then echo endpoint_unreachable
  elif grep -Eqi 'object not found|not found|NoSuchKey|404' "$1"; then echo point_missing
  else echo other; fi
}
```

#### L_VER_GE
Version compare (`nk`).

```sh
ver_ge() { [ "$(printf '%s\n%s\n' "$2" "$1" | sort -t. -k1,1n -k2,2n -k3,3n | head -n 1)" = "$2" ]; }
```

#### L_CRON
Crontab read/commit with conflict detection, recover line (`sB`).

```sh
cron_read() {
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
RLINE="@reboot /bin/sh '$ROOT/recover.sh' # job_ctrlops-recover"
cron_drop_job() { grep -v -- "# job_$1\$" "$W/cur" > "$W/next" || :; }
cron_recover_line() {
  if [ "$1" = 1 ]; then grep -Fqx -- "$RLINE" "$W/next" || printf '%s\n' "$RLINE" >> "$W/next"
  else grep -Fvx -- "$RLINE" "$W/next" > "$W/next2" || :; mv -f "$W/next2" "$W/next"; fi
}
other_jobs() { for oj_f in "$ROOT"/jobs/*/job.json; do [ -f "$oj_f" ] || continue; case "$oj_f" in "$ROOT/jobs/$1/job.json") continue ;; esac; return 0; done; return 1; }
cron_fail() { case "$1" in 2) echo "BK=$2 fail=crontab_conflict" ;; *) echo "BK=$2 fail=crontab_install" ;; esac; }
```

#### L_JFIELD
Read a string field from job.json (`iB`).

```sh
jfield() { sed -n "s/.*\"$2\":\"\\([^\"]*\\)\".*/\\1/p" "$1" 2>/dev/null | head -n 1; }
```

#### L_SETUP_ROOT
Create $ROOT tree + permissions (`ak`).

```sh
setup_root() {
  for sr_d in "" /jobs /runs /status /state /destinations /archives /pre-restore /tmp /locks; do mkdir -p "$ROOT$sr_d" || return 1; done
  chmod 0700 "$ROOT/state" "$ROOT/destinations" "$ROOT/archives" "$ROOT/pre-restore" "$ROOT/tmp" "$ROOT/locks"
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
}
```

#### L_SERVER_FOLDER
Compute server folder name `<host>-<8hex>` (`lk`).

```sh
server_folder() {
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
}
```

#### L_JOB_ALIVE
Detached-job liveness (`Ci`).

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

#### L_BACKUP_FUNCS
Backup run functions (`Y8`).

```sh
say() { printf '%s\n' "$*" >> "$LOG"; [ "$TRIGGER" = manual ] && printf '%s\n' "$*"; return 0; }
warn() { case ",$WARN," in *",\"$1\","*) ;; *) WARN="${WARN:+$WARN,}\"$1\"" ;; esac; }
write_current() { printf 'runId=%s pid=%s startedAt=%s step=%s boot=%s\n' "$RUN" "$$" "$T0" "$STEP" "$BOOT" > "$J/current.tmp" && chmod 0640 "$J/current.tmp" && mv -f "$J/current.tmp" "$J/current"; }
step() { STEP=$1; say "==> STEP $1"; [ "$LOCKED" = 1 ] && write_current; return 0; }
write_rec() {
  wr_f=; wr_d=; [ "$1" = running ] || { wr_f=$(now_iso); wr_d=$(( $(date +%s) - T0 )); }
  printf '{"runId":"%s","jobId":"%s","trigger":"%s","status":"%s","step":"%s","errorKind":%s,"reason":%s,"exitCode":%s,"file":%s,"bytes":%s,"sha256":%s,"startedAt":"%s","finishedAt":%s,"durationSec":%s,"pid":%s,"bootId":"%s","stopped":%s,"started":%s,"notStarted":%s,"pruned":%s,"pruneError":%s,"needBytes":%s,"freeBytes":%s,"warnings":[%s]}\n' \
    "$RUN" "$ID" "$TRIGGER" "$1" "$STEP" "$(jv "$EKIND")" "$(jv "$REASON")" "$(nv "$EXITC")" "$(jv "$FILE")" "$(nv "$BYTES")" "$(jv "$SHA")" "$STARTED" "$(jv "$wr_f")" "$(nv "$wr_d")" "$$" "$BOOT" \
    "$STOPPED" "$STARTEDN" "$NOTSTARTED" "$PRUNED" "$PRUNEERR" "$(nv "$NEEDB")" "$(nv "$FREEB")" "$WARN" > "$REC.tmp" && chmod 0640 "$REC.tmp" && mv -f "$REC.tmp" "$REC"
}
fail() { EKIND=$1; REASON=${2:-}; STATUS=failed; say "Failed: $1${2:+ ($2)}"; exit 1; }
waitbg() { "$@" & BG=$!; wait "$BG"; }
helper() { hm=$1; hn=$2; shift 2; docker run --rm --name "ctrlops-bk-$RUN$hn" --network none --cpus 1 -v "$MSRC:/volume:$hm" "$HELPER" "$@"; }
pick_helper() {
  docker image inspect "$IMG" >/dev/null 2>&1 && { HELPER=$IMG; return 0; }
  for hid in $IDS; do docker image inspect "$hid" >/dev/null 2>&1 && { HELPER=$hid; return 0; }; done
  return 1
}
ver_ge() { [ "$(printf '%s\n%s\n' "$2" "$1" | sort -t. -k1,1n -k2,2n -k3,3n | head -n 1)" = "$2" ]; }
find_users() {
  if [ "$STYPE" = volume ]; then fu_l=$(docker ps -q --no-trunc --filter "volume=$SNAME" --filter status=running 2>/dev/null)
  else
    fu_l=
    for fu_c in $(docker ps -q --no-trunc --filter status=running 2>/dev/null); do
      docker inspect -f '{{range .Mounts}}{{println .Source}}{{end}}' "$fu_c" 2>/dev/null | grep -Fqx -- "$REAL" && fu_l="$fu_l $fu_c"
    done
  fi
  for fu_c in $fu_l; do
    fu_s=$(docker inspect -f '{{index .Config.Labels "com.docker.swarm.task.id"}}' "$fu_c" 2>/dev/null)
    case "$fu_s" in ''|'<no value>') printf '%s\n' "$fu_c" ;; esac
  done
}
drop_state() { [ -f "$STATEF" ] || return 0; grep -v "^$1 " "$STATEF" > "$STATEF.tmp"; if [ -s "$STATEF.tmp" ]; then mv -f "$STATEF.tmp" "$STATEF"; else rm -f "$STATEF" "$STATEF.tmp"; fi; }
start_mine() {
  STARTED_DONE=1; sm_ok=
  for sm_c in $MINE; do if docker start "$sm_c" >>"$LOG" 2>&1; then sm_ok="$sm_ok $sm_c"; else NOTSTARTED=$((NOTSTARTED + 1)); say "Could not start $sm_c."; fi; done
  [ -n "$sm_ok" ] && sleep 5
  for sm_c in $sm_ok; do
    if [ "$(docker inspect -f '{{.State.Running}}' "$sm_c" 2>/dev/null)" = true ]; then STARTEDN=$((STARTEDN + 1)); drop_state "$sm_c"
    else NOTSTARTED=$((NOTSTARTED + 1)); say "$sm_c does not run after the start."; fi
  done
  [ "$NOTSTARTED" -gt 0 ] && warn restart_failed
  return 0
}
produce() {
  if [ "$KIND" = files ]; then
    if [ -n "$EXCL" ]; then tar -czf - -C "$PARENT" --exclude="$EXCL" -- "$LEAF"; else tar -czf - -C "$PARENT" -- "$LEAF"; fi
  elif [ -n "$EXCL" ]; then helper ro "" tar -czf - -C /volume "--exclude=./$EXCL" "--exclude=$EXCL" .
  else helper ro "" tar -czf - -C /volume .; fi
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
del_obj() { if [ "$DTYPE" = s3 ]; then rclone deletefile --config "$CONF" "dest:$RDIR/$1" >>"$LOG" 2>&1; else rm -f -- "$LDIR/$1"; fi; }
drop_partial() {
  [ "$CANDEL" = 1 ] || { say "The keys cannot delete files. The part $FILEN stays."; return 0; }
  rclone lsjson --stat --config "$CONF" "dest:$RDIR/$FILEN" >/dev/null 2>&1 || return 0
  rclone lsjson --stat --config "$CONF" "dest:$RDIR/$FILEN.json" >/dev/null 2>&1 && return 0
  rclone deletefile --config "$CONF" "dest:$RDIR/$FILEN" >>"$LOG" 2>&1 && say "Removed the part $FILEN." || say "Could not remove the part $FILEN."
}
list_dir() {
  if [ "$DTYPE" = s3 ]; then
    TZ=UTC rclone lsjson --files-only --no-mimetype --config "$CONF" "dest:$RDIR" > "$WT/ls.json" 2>>"$LOG" || return 1
    sed -n 's/.*"Name":"\([^"]*\)".*"ModTime":"\([^"]*\)".*/\2 \1/p' "$WT/ls.json"
  else
    for ld_f in "$LDIR"/*.tar.gz.json; do [ -f "$ld_f" ] || continue; ld_t=$(rec_field "$ld_f" createdAt); printf '%s %s\n' "${ld_t:-0000-01-01T00:00:00Z}" "${ld_f##*/}"; done
    for ld_f in "$LDIR"/*.tar.gz; do [ -f "$ld_f" ] && printf '%s %s\n' - "${ld_f##*/}"; done
  fi
  return 0
}
prune_set() {
  list_dir > "$WT/all" || { PRUNEERR=true; warn prune_failed; return 0; }
  cut -d' ' -f2 "$WT/all" | grep -E "$PAT" > "$WT/arch"
  awk 'NR == FNR { a[$1] = 1; next } { n = $2; if (substr(n, length(n) - 4) == ".json") { b = substr(n, 1, length(n) - 5); if (b in a) print $1, b } }' "$WT/arch" "$WT/all" > "$WT/set"
  awk -v now="$(date +%s)" "$ISO_AWK"' { t = ep($1); if (t > now + 3600) print "F", $2; else print t, $2 }' "$WT/set" > "$WT/set2"
  grep -q '^F ' "$WT/set2" && { warn future_archives; say "Some backups have a time in the future. CtrlOps does not remove them."; }
  awk -v m="$FILEN" '$1 != "F" && $2 != m' "$WT/set2" | sort -rn | tail -n +"$KEEP" > "$WT/del"
  while read -r ps_t ps_a; do
    if del_obj "$ps_a" && del_obj "$ps_a.json"; then PRUNED=$((PRUNED + 1)); else PRUNEERR=true; fi
  done < "$WT/del"
  [ "$PRUNEERR" = true ] && warn prune_failed
  return 0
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
  [ -n "$HELPER" ] && docker rm -f "ctrlops-bk-$RUN" "ctrlops-bk-$RUN-du" >/dev/null 2>&1
  [ -n "$MINE" ] && [ "$STARTED_DONE" != 1 ] && start_mine
  [ -n "$TMPF" ] && rm -f -- "$TMPF"
  [ -n "$PARTIAL" ] && rm -f -- "$PARTIAL"
  if [ "$MANDONE" != 1 ]; then
    [ -n "$DONEF" ] && rm -f -- "$DONEF" "$DONEF.json.partial"
    [ "$UPLOADING" = 1 ] && drop_partial
  fi
  [ -n "$WT" ] && rm -rf -- "$WT"
  case "$STATUS" in success|partial) EXITC=0 ;; skipped) EXITC=75 ;; cancelled) EXITC=130 ;; interrupted) EXITC=143 ;; *) if [ "$EKIND" = timeout ]; then EXITC=124; else EXITC=1; fi ;; esac
  write_rec "$STATUS"; [ "$STATUS" = skipped ] || write_last_from "$REC" "$ID" force; prune_records "$RUNS"
  if [ "$LOCKED" = 1 ]; then rm -f "$J/current" "$J/cancel"; free_locks; fi
  say "BKRESULT rc=$EXITC status=$STATUS step=$STEP kind=${EKIND:--}"
  [ "$STATUS" = skipped ] && rm -f "$LOG"
  exit "$EXITC"
}
```

#### L_BACKUP_MAIN
Backup run main program (`J8`).

```sh
RUN=$(date -u +%Y%m%dT%H%M%SZ)-$(od -An -N2 -tx1 /dev/urandom 2>/dev/null | tr -d ' \n')
case "$RUN" in [0-9]*Z-[0-9a-f][0-9a-f][0-9a-f][0-9a-f]) ;; *) RUN=$(date -u +%Y%m%dT%H%M%SZ)-0000 ;; esac
RUNS=$ROOT/runs/$ID; STATEF=$ROOT/state/$ID.stopped; LDIR=$ROOT/archives/$FOLDER; FILEN=$PREFIX$BASE-$RUN.tar.gz
mkd "$ROOT/runs" "$DM"; mkd "$RUNS" "$DM"; mkd "$ROOT/status" "$DM"; mkd "$ROOT/state" 0700; mkd "$ROOT/tmp" 0700; mkd "$ROOT/locks" 0700
ROOTP=$(cd "$ROOT" 2>/dev/null && pwd -P) || ROOTP=$ROOT
REC=$RUNS/$RUN.json; LOG=$RUNS/$RUN.log
: > "$LOG" && chmod 0640 "$LOG" || { echo "BKRESULT rc=1 status=failed step=lock kind=permission_denied"; exit 1; }
[ "$TRIGGER" = cron ] && exec >/dev/null
exec 2>>"$LOG"
T0=$(date +%s); STARTED=$(now_iso)
STATUS=; STEP=lock; EKIND=; REASON=; EXITC=; FILE=; BYTES=; SHA=; STOPPED=0; STARTEDN=0; NOTSTARTED=0; PRUNED=0; PRUNEERR=false; NEEDB=; FREEB=; WARN=
LOCKED=0; UPLOADING=0; MANDONE=0; STARTED_DONE=0; MINE=; TMPF=; PARTIAL=; DONEF=; WT=; EXCL=; REAL=; MSRC=; HELPER=; CONF=; USERS=; CH=
trap finish EXIT
trap 'exit 129' HUP; trap 'exit 130' INT; trap 'exit 143' TERM
step lock
if ! lock_8 "bk-$ID"; then STATUS=skipped; EKIND=busy; REASON=job; say "A backup of $BASE runs now."; exit 75; fi
if [ -n "$VOLLOCK" ] && ! lock_7 "$VOLLOCK"; then STATUS=skipped; EKIND=busy; REASON=volume; say "A backup or a restore of $BASE runs now."; exit 75; fi
LOCKED=1
WT=$ROOT/tmp/w-$RUN; mkdir -m 0700 "$WT" || fail permission_denied tmp
rm -f "$J/cancel"
write_rec running; write_current
step recover
for rf in "$RUNS"/*.json; do
  [ -f "$rf" ] && [ "$rf" != "$REC" ] && grep -q '"status":"running"' "$rf" && { mark_interrupted "$rf"; say "A run that did not end is now marked interrupted: ${rf##*/}"; }
done
start_leftovers "$STATEF"
if [ "$DTYPE" = local ]; then
  for pf in "$LDIR/$PREFIX$BASE"-*.tar.gz.partial "$LDIR/$PREFIX$BASE"-*.tar.gz.json.partial; do
    [ -f "$pf" ] && rm -f -- "$pf" && say "Removed the part of a run that did not end: ${pf##*/}"
  done
fi
step precheck
if [ "$KIND" = volume ]; then docker info >/dev/null 2>&1 || fail docker_unavailable; fi
if [ "$STYPE" = volume ]; then
  docker volume inspect "$SNAME" >/dev/null 2>&1 || fail volume_missing
  DEV=$(docker volume inspect -f '{{index .Options "device"}}' "$SNAME" 2>/dev/null)
  case "$DEV" in ''|'<no value>') ;; *) refused_path "$DEV" && fail other refused_path ;; esac
  MSRC=$SNAME
else
  [ -e "$SPATH" ] || fail volume_missing
  [ -r "$SPATH" ] || fail permission_denied
  REAL=$(cd "$SPATH" 2>/dev/null && pwd -P) || REAL=$(readlink -f "$SPATH" 2>/dev/null) || REAL=$SPATH
  refused_path "$REAL" && fail other refused_path
  case "$ROOTP/" in "$REAL"/*) EXCL=${ROOTP#"$REAL"/} ;; esac
  MSRC=$REAL
  if [ "$KIND" = files ]; then PARENT=$(dirname -- "$REAL"); LEAF=$(basename -- "$REAL"); [ -n "$EXCL" ] && EXCL="$LEAF/$EXCL"; fi
fi
if [ "$KIND" = volume ]; then
  pick_helper || { say "CtrlOps gets the image $IMG."; waitbg docker pull "$IMG" >>"$LOG" 2>&1 && pick_helper; } || fail image_pull_failed
fi
if [ "$DTYPE" = s3 ]; then
  command -v rclone >/dev/null 2>&1 || fail rclone_missing
  RV=$(rclone version 2>/dev/null | sed -n '1s/^rclone v\([0-9][0-9.]*\).*/\1/p')
  [ -n "$RV" ] && ver_ge "$RV" "$MINRC" || fail rclone_missing old_version
  CONF=$ROOT/destinations/$DESTID.conf
  [ -r "$CONF" ] || fail other config_missing
else mkd "$ROOT/archives" 0700; mkdir -p "$LDIR" && chmod 0700 "$LDIR" || fail permission_denied archives
fi
if [ "$KIND" = files ]; then SIZEK=$(du -sk -- "$REAL" 2>/dev/null | awk '{ print $1 }')
else SIZEK=$(helper ro -du du -sk /volume 2>>"$LOG" | awk '{ print $1 }'); fi
case "$SIZEK" in ''|*[!0-9]*) SIZEK=0 ;; esac
[ "$STOP" = 1 ] && USERS=$(find_users)
NEEDK=$(need_temp_kb "$SIZEK"); FREEK=; MODE=stream
if [ "$DTYPE" = local ]; then MODE=local; FREEK=$(free_kb "$LDIR")
elif [ -n "$USERS" ]; then MODE=temp; FREEK=$(free_kb "$ROOT/tmp")
else
  CH=$(chunk_mib "$SIZEK"); MEMK=$(mem_kb)
  if [ -n "$MEMK" ] && [ "$MEMK" -lt $(( CH * 3072 )) ]; then MODE=temp; FREEK=$(free_kb "$ROOT/tmp"); say "The RAM is low for the stream. CtrlOps uses a temp file."; fi
fi
if [ "$MODE" != stream ] && [ -n "$FREEK" ] && [ "$FREEK" -lt "$NEEDK" ]; then NEEDB=$((NEEDK * 1024)); FREEB=$((FREEK * 1024)); fail disk_full "need $NEEDK KiB, free $FREEK KiB"; fi
[ -n "$CH" ] || CH=$(chunk_mib "$SIZEK")
UPFLAGS="--s3-chunk-size ${CH}M --s3-upload-concurrency 2${BWLIMIT:+ --bwlimit $BWLIMIT}"
if [ -n "$USERS" ]; then
  step stop
  for sc in $(find_users); do
    printf '%s %s\n' "$sc" "$(date +%s)" >> "$STATEF"; chmod 0600 "$STATEF"
    MINE="$MINE $sc"
    waitbg docker stop "$sc" >>"$LOG" 2>&1 || fail other stop_failed
    STOPPED=$((STOPPED + 1))
  done
fi
step archive
if [ "$MODE" = stream ]; then
  UPLOADING=1
  waitbg stream_job
  check_tar; read_sums
  UPRC=$(cat "$WT/up.rc" 2>/dev/null)
  [ "$UPRC" = 0 ] || { STEP=upload; fail upload_failed "rclone exit ${UPRC:-none}"; }
else
  if [ "$MODE" = local ]; then TGT=$LDIR/$FILEN.partial; PARTIAL=$TGT; else TGT=$ROOT/tmp/$RUN.tar.gz; TMPF=$TGT; fi
  waitbg file_job "$TGT"
  check_tar; read_sums
fi
[ -n "$MINE" ] && { step start; start_mine; }
if [ "$MODE" != stream ]; then
  step verify
  waitbg gzip -t "$TGT" 2>>"$LOG" || fail archive_failed gzip
fi
if [ "$MODE" = temp ]; then
  step upload; UPLOADING=1
  waitbg rclone copyto $UPFLAGS --config "$CONF" "$TGT" "dest:$RDIR/$FILEN" >>"$LOG" 2>&1 || fail upload_failed
  rm -f -- "$TGT"; TMPF=
fi
if [ "$MODE" = local ]; then mv -f -- "$TGT" "$LDIR/$FILEN" || fail archive_failed move; PARTIAL=; DONEF=$LDIR/$FILEN; fi
if [ "$DTYPE" = s3 ]; then
  step verify
  RS=$(rclone lsjson --stat --config "$CONF" "dest:$RDIR/$FILEN" 2>>"$LOG" | sed -n 's/.*"Size":\([0-9][0-9]*\).*/\1/p' | head -n 1)
  [ "$RS" = "$BYTES" ] || { say "The remote file has ${RS:-no} bytes. CtrlOps sent $BYTES."; fail verify_failed; }
fi
step manifest
VJ=null
if [ "$STYPE" = volume ]; then
  VJ=$(docker volume inspect -f '{"driver":{{json .Driver}},"options":{{json .Options}},"labels":{{json .Labels}}}' "$SNAME" 2>/dev/null)
  case "$VJ" in '{"driver":'*) ;; *) VJ=null ;; esac
fi
MAN="$MAN_HEAD\"runId\":\"$RUN\",\"bytes\":$BYTES,\"sha256\":\"$SHA\",\"createdAt\":\"$(now_iso)\",\"volume\":$VJ,\"appVersion\":\"$APPV\"}"
if [ "$DTYPE" = s3 ]; then
  printf '%s\n' "$MAN" | rclone rcat --config "$CONF" "dest:$RDIR/$FILEN.json" >>"$LOG" 2>&1 || fail upload_failed manifest
else
  printf '%s\n' "$MAN" > "$LDIR/$FILEN.json.partial" && chmod 0640 "$LDIR/$FILEN.json.partial" && mv -f "$LDIR/$FILEN.json.partial" "$LDIR/$FILEN.json" || fail archive_failed manifest
fi
MANDONE=1; FILE=$FILEN
if [ "$CANDEL" != 1 ]; then warn cannot_delete; say "Old backups stay: these keys cannot delete files."
else step prune; prune_set; fi
step done
STATUS=success
case ",$WARN," in *'"prune_failed"'*|*'"restart_failed"'*) STATUS=partial ;; esac
exit 0
```

#### L_RESTORE_FUNCS
Restore functions (`See`).

```sh
say() { printf '%s\n' "$*"; }
step() { STEP=$1; say "==> STEP $1"; }
fail() { EKIND=$1; REASON=${2:-}; STATUS=failed; say "Failed: $1${2:+ ($2)}"; exit 1; }
waitbg() { "$@" & BG=$!; wait "$BG"; }
pick_helper() {
  docker image inspect "$IMG" >/dev/null 2>&1 && { HELPER=$IMG; return 0; }
  for hid in $IDS; do docker image inspect "$hid" >/dev/null 2>&1 && { HELPER=$hid; return 0; }; done
  return 1
}
helper() { hm=$1; hn=$2; shift 2; docker run --rm --name "ctrlops-rs-$RUN$hn" --network none --cpus 1 -v "$MSRC:/volume:$hm" "$@"; }
users_of() {
  if [ "$STYPE" = volume ]; then docker ps -q --no-trunc --filter "volume=$TARGET" 2>/dev/null; return 0; fi
  for uo_c in $(docker ps -q --no-trunc 2>/dev/null); do docker inspect -f '{{range .Mounts}}{{println .Source}}{{end}}' "$uo_c" 2>/dev/null | grep -Fqx -- "$TARGET" && printf '%s\n' "$uo_c"; done
}
start_mine() {
  sm_ok=
  for sm_c in $MINE; do if docker start "$sm_c" >/dev/null 2>&1; then sm_ok="$sm_ok $sm_c"; else NOTSTARTED=$((NOTSTARTED + 1)); say "Could not start $sm_c."; fi; done
  [ -n "$sm_ok" ] && sleep 5
  for sm_c in $sm_ok; do
    if [ "$(docker inspect -f '{{.State.Running}}' "$sm_c" 2>/dev/null)" = true ]; then grep -v "^$sm_c " "$STATEF" > "$STATEF.tmp" 2>/dev/null; mv -f "$STATEF.tmp" "$STATEF" 2>/dev/null
    else NOTSTARTED=$((NOTSTARTED + 1)); say "$sm_c does not run after the start."; fi
  done
  [ -s "$STATEF" ] || rm -f "$STATEF"
  MINE=
}
extract_to_volume() { helper rw -x -v "$1:/in.tar.gz:ro" "$HELPER" tar -xzpf /in.tar.gz --numeric-owner -C /volume; }
empty_volume() { helper rw -e "$HELPER" find /volume -mindepth 1 -delete; }
rollback() {
  step rollback
  if waitbg empty_volume && waitbg extract_to_volume "$SAFE"; then ROLLED=1; say "CtrlOps put the current data back."
  else ROLLFAIL=1; EKIND=rollback_failed; say "CtrlOps could not put the current data back. The copy is in $SAFE."; fi
}
drop_temp_conf() {
  [ "$TEMPCONF" = 1 ] && [ -n "$DESTID" ] || return 0
  grep -l "\"destination\":{\"id\":\"$DESTID\"" "$ROOT"/jobs/*/job.json >/dev/null 2>&1 || rm -f -- "$ROOT/destinations/$DESTID.conf"
}
finish() {
  trap '' HUP INT TERM; trap - EXIT
  if [ -z "$STATUS" ]; then if [ "$CANCELABLE" = 1 ]; then STATUS=cancelled; EKIND=cancelled; else STATUS=interrupted; EKIND=interrupted; fi; fi
  kill_tree
  [ -n "$HELPER" ] && docker rm -f "ctrlops-rs-$RUN" "ctrlops-rs-$RUN-s" "ctrlops-rs-$RUN-e" "ctrlops-rs-$RUN-x" >/dev/null 2>&1
  [ "$STATUS" != success ] && [ "$EMPTIED" = 1 ] && [ "$EXTRACTED" != 1 ] && rollback
  if [ "$NEWVOL" = 1 ] && [ "$EXTRACTED" != 1 ]; then docker volume rm "$TARGET" >/dev/null 2>&1 && say "Removed the new volume $TARGET."; fi
  if [ "$NEWDIR" = 1 ] && [ "$EXTRACTED" != 1 ]; then rm -rf -- "$TARGET" && say "Removed the new folder $TARGET."; fi
  if [ -n "$MINE" ]; then if [ "$ROLLFAIL" = 1 ]; then say "The containers stay stopped. Check the data, then start them."; else start_mine; fi; fi
  [ -n "$DL" ] && rm -f -- "$DL"
  drop_temp_conf
  [ "$STATUS" = success ] && [ "$NOTSTARTED" -gt 0 ] && { STATUS=partial; EKIND=restart_failed; }
  [ "$ROLLED" = 1 ] && [ "$STATUS" = failed ] && [ -z "$EKIND" ] && EKIND=other
  case "$STATUS" in success|partial) RC=0 ;; cancelled) RC=130 ;; interrupted) RC=143 ;; *) RC=1 ;; esac
  printf 'BKINFO rolledBack=%s copy=%s notStarted=%s\n' "$ROLLED" "$( [ "$ROLLFAIL" = 1 ] && printf '%s' "$SAFE" | base64 | tr -d '\n')" "$NOTSTARTED"
  say "BKRESULT rc=$RC status=$STATUS step=$STEP kind=${EKIND:--}"
  free_locks
  exit "$RC"
}
```

#### L_RESTORE_MAIN
Restore main program (`Eee`).

```sh
RUN=$(date -u +%Y%m%dT%H%M%SZ)-$(od -An -N2 -tx1 /dev/urandom 2>/dev/null | tr -d ' \n')
STATUS=; STEP=precheck; EKIND=; REASON=; CANCELABLE=1; EMPTIED=0; EXTRACTED=0; NEWVOL=0; NEWDIR=0; ROLLED=0; ROLLFAIL=0; NOTSTARTED=0
MINE=; DL=; SAFE=; HELPER=; MSRC=; STATEF=$ROOT/state/$RSKEY.stopped
trap finish EXIT
trap 'exit 129' HUP; trap 'exit 130' INT; trap 'exit 143' TERM
step precheck
mkdir -p "$ROOT/locks" "$ROOT/tmp" "$ROOT/state" "$ROOT/pre-restore" 2>/dev/null; chmod 0700 "$ROOT/locks" "$ROOT/tmp" "$ROOT/state" "$ROOT/pre-restore" 2>/dev/null
lock_7 "$VOLLOCK" || fail busy
case "$MODE" in
  inPlace|newVolume|gone)
    docker info >/dev/null 2>&1 || fail docker_unavailable
    pick_helper || { waitbg docker pull "$IMG" >/dev/null 2>&1 && pick_helper; } || fail image_pull_failed ;;
esac
if [ "$STYPE" = volume ]; then
  if [ "$MODE" = inPlace ]; then docker volume inspect "$TARGET" >/dev/null 2>&1 || fail volume_missing
  else docker volume inspect "$TARGET" >/dev/null 2>&1 && fail other target_exists; fi
  MSRC=$TARGET
else
  case "$MODE" in inPlace|sourceFolder) [ -d "$TARGET" ] || fail volume_missing; risky_path "$TARGET" && fail other refused_path ;;
    newFolder) [ -e "$TARGET" ] && fail other target_exists; refused_path "$TARGET" && fail other refused_path ;; esac
  MSRC=$TARGET
fi
if [ "$PKIND" = olderFormat ]; then
  [ -r "$CONF" ] || fail other config_missing
else
  if [ "$WHERE" = s3 ]; then
    [ -r "$CONF" ] || fail other config_missing
    step download
    DL=$ROOT/tmp/rs-$RUN.tar.gz; ARCH=$DL
    waitbg rclone copyto --config "$CONF" "dest:$RDIR/$FILE" "$DL" 2>"$ROOT/tmp/rs-$RUN.err" || { k=$(rclone_kind "$ROOT/tmp/rs-$RUN.err" point_missing); rm -f "$ROOT/tmp/rs-$RUN.err"; fail "$k"; }
    rm -f "$ROOT/tmp/rs-$RUN.err"; chmod 0600 "$DL"
  fi
  [ -f "$ARCH" ] || fail point_missing
  step checksum
  if [ -n "$SHA" ]; then GOT=$(sha256sum < "$ARCH" | cut -c1-64); [ "$GOT" = "$SHA" ] || fail checksum_mismatch; fi
fi
if [ "$MODE" = inPlace ]; then
  step stop
  CANCELABLE=0
  for sc in $(users_of); do
    printf '%s %s\n' "$sc" "$(date +%s)" >> "$STATEF"; chmod 0600 "$STATEF"; MINE="$MINE $sc"
    docker unpause "$sc" >/dev/null 2>&1
    waitbg docker stop "$sc" >/dev/null 2>&1 || fail other stop_failed
  done
  step safety
  PR=$ROOT/pre-restore/$FOLDER; mkdir -p "$PR" && chmod 0700 "$PR" || fail permission_denied pre-restore
  SAFE=$PR/$BASE-$RUN.tar.gz
  free=$(free_kb "$PR"); [ -z "$free" ] || [ "$free" -ge 1048576 ] || fail disk_full
  waitbg helper ro -s "$HELPER" tar -czf - -C /volume . > "$SAFE.partial" || { rm -f "$SAFE.partial"; fail archive_failed safety; }
  chmod 0600 "$SAFE.partial"; mv -f "$SAFE.partial" "$SAFE"
  ls -1 "$PR" | grep -E '\.tar\.gz$' | sort -r | tail -n +4 | while read -r old; do rm -f -- "$PR/$old"; done
  step empty
  EMPTIED=1
  waitbg empty_volume || fail other empty
fi
case "$MODE" in
  newVolume|gone) eval "docker volume create $CREATE -- \"\$TARGET\"" >/dev/null 2>&1 || fail other volume_create; NEWVOL=1 ;;
esac
step extract
case "$MODE" in
  inPlace|newVolume|gone) waitbg extract_to_volume "$ARCH" || fail other extract ;;
  newFolder|sourceFolder)
    [ "$MODE" = sourceFolder ] && CANCELABLE=0
    [ "$MODE" = newFolder ] && { mkdir -p -- "$TARGET" || fail permission_denied mkdir; NEWDIR=1; }
    if [ "$PKIND" = olderFormat ]; then waitbg rclone copy --config "$CONF" "dest:$OLDDIR" "$TARGET" || fail other copy
    elif [ "$STRIP" = 1 ]; then waitbg tar -xzpf "$ARCH" --numeric-owner --strip-components=1 -C "$TARGET" || fail other extract
    else waitbg tar -xzpf "$ARCH" --numeric-owner -C "$TARGET" || fail other extract; fi ;;
esac
EXTRACTED=1; CANCELABLE=0
if [ -n "$MINE" ]; then step start; start_mine; fi
step done
STATUS=success
exit 0
```

#### L_READ_ROOT
Emit BK= lines for one root (`fB`).

```sh
read_root() {
  [ -d "$2" ] || return 0
  if [ ! -r "$2/jobs" ] || [ ! -x "$2/jobs" ]; then printf 'BK=root which=%s readable=0 self=%s\n' "$1" "$3"; return 0; fi
  printf 'BK=root which=%s readable=1 self=%s path=%s\n' "$1" "$3" "$(printf '%s' "$2" | base64 | tr -d '\n')"
  for rr_j in "$2"/jobs/*/job.json; do
    [ -r "$rr_j" ] || continue
    rr_i=${rr_j%/job.json}; rr_i=${rr_i##*/}
    case "$rr_i" in *[!0-9a-f]*|'') continue ;; esac
    printf 'BK=job which=%s id=%s data=%s\n' "$1" "$rr_i" "$(cat "$rr_j" 2>/dev/null | base64 | tr -d '\n')"
    [ -r "$2/status/$rr_i.last.json" ] && printf 'BK=last which=%s id=%s data=%s\n' "$1" "$rr_i" "$(cat "$2/status/$rr_i.last.json" 2>/dev/null | base64 | tr -d '\n')"
    if [ -r "$2/jobs/$rr_i/current" ]; then
      rr_c=$(cat "$2/jobs/$rr_i/current" 2>/dev/null)
      rr_p=$(printf '%s' "$rr_c" | sed -n 's/.*pid=\([0-9][0-9]*\).*/\1/p'); rr_b=$(printf '%s' "$rr_c" | sed -n 's/.*boot=\([^ ]*\).*/\1/p')
      rr_a=0; [ -n "$rr_p" ] && [ "$rr_b" = "$BOOT" ] && { kill -0 "$rr_p" 2>/dev/null || [ -d "/proc/$rr_p" ]; } && rr_a=1
      printf 'BK=current which=%s id=%s alive=%s data=%s\n' "$1" "$rr_i" "$rr_a" "$(printf '%s' "$rr_c" | base64 | tr -d '\n')"
    fi
  done
  if [ "$3" = 1 ]; then
    for rr_d in "$2"/destinations/*.conf; do
      [ -r "$rr_d" ] || continue
      rr_i=${rr_d%.conf}; rr_i=${rr_i##*/}
      case "$rr_i" in *[!0-9a-f]*|'') continue ;; esac
      rr_v=$(head -n 1 "$rr_d" 2>/dev/null | sed -n 's/^# ctrlops-rev:\([0-9a-f]*\)$/\1/p')
      printf 'BK=conf which=%s id=%s rev=%s\n' "$1" "$rr_i" "${rr_v:-none}"
    done
  fi
  for rr_s in "$2"/state/*.stopped; do
    [ -r "$rr_s" ] || continue
    rr_i=${rr_s%.stopped}; rr_i=${rr_i##*/}
    while read -r rr_c rr_e; do
      case "$rr_c" in ''|*[!0-9a-f]*) continue ;; esac
      case "$rr_e" in ''|*[!0-9]*) continue ;; esac
      if [ "$DOCKER" = 1 ]; then leftover_ok "$rr_c" "$rr_e" || continue; rr_k=1; else rr_k=0; fi
      printf 'BK=leftover which=%s id=%s cid=%s stop=%s checked=%s\n' "$1" "$rr_i" "$rr_c" "$rr_e" "$rr_k"
    done < "$rr_s"
  done
}
```

#### L_CRON_STATE
Detect cron daemon state (`hB`).

```sh
if ! command -v crontab >/dev/null 2>&1; then CS=missing
elif command -v pgrep >/dev/null 2>&1; then { pgrep -x cron || pgrep -x crond || pgrep -x dcron || pgrep -x cronie; } >/dev/null 2>&1 && CS=ok || CS=stopped
else ps -e -o comm= 2>/dev/null | grep -Eqx 'cron|crond|dcron' && CS=ok || CS=stopped; fi
```

#### L_TZ
Detect server timezone (`dB`).

```sh
tz="$(timedatectl show -p Timezone --value 2>/dev/null || true)"
[ -n "$tz" ] || tz="$(readlink /etc/localtime 2>/dev/null | sed -n 's|.*/zoneinfo/||p')"
[ -n "$tz" ] || tz="$(cat /etc/timezone 2>/dev/null || true)"
[ -n "$tz" ] || tz="${TZ:-}"
[ -n "$tz" ] || tz="$(date +%Z)"
```

### 3.7 Scripts and their output protocols

All outputs are line based with a `BK=<verb> key=value …` marker; values never contain spaces (free text is base64). Parse with: take the first line starting with the marker, then `key=(\S+)` per field. CR characters are stripped first.

#### 3.7.1 Read everything (`pB({withCrontab:true})`, label `backup-read`, timeout 30 s, access plain)
```sh
#@include L_PATH
#@include L_BOOT
if [ "$(id -u)" = 0 ]; then SELF=system; else SELF=user; fi
SYS=/var/lib/ctrlops/backups; USR=; [ -n "${HOME:-}" ] && USR="$HOME/.local/share/ctrlops/backups"
if [ "$SELF" = system ]; then ROOT=$SYS; else ROOT=$USR; fi
DOCKER=0; docker info >/dev/null 2>&1 && DOCKER=1
say() { :; }
#@include L_ISO
#@include L_LEFTOVERS
#@include L_SERVER_FOLDER
#@include L_READ_ROOT
printf 'BK=env uid=%s self=%s docker=%s user=%s\n' "$(id -u)" "$SELF" "$DOCKER" "$(printf '%s' "${SUDO_USER:-$(id -un)}" | base64 | tr -d '\n')"
read_root system "$SYS" "$([ "$SELF" = system ] && echo 1 || echo 0)"
[ -n "$USR" ] && [ "$USR" != "$SYS" ] && read_root user "$USR" "$([ "$SELF" = user ] && echo 1 || echo 0)"
server_folder; printf 'BK=server folder=%s source=%s\n' "${SF:-none}" "$SIDSRC"
#@include L_TZ
printf 'BK=tz data=%s\n' "$(printf '%s' "$tz" | base64 | tr -d '\n')"
printf 'BK=now epoch=%s\n' "$(date +%s)"
#@include L_CRON_STATE
printf 'BK=crontab state=%s\n' "$CS"
[ "$CS" = missing ] || crontab -l 2>/dev/null | grep -E '# job_[A-Za-z0-9_-]+[[:space:]]*$' | while IFS= read -r l; do printf 'BK=cron data=%s\n' "$(printf '%s' "$l" | base64 | tr -d '\n')"; done
echo BK=end
```
Output lines and parsing (`bB`):
* `BK=env uid=<n> self=system|user docker=0|1 user=<b64 login>`
* `BK=root which=system|user readable=0|1 self=0|1 path=<b64>` (one per existing root). `self=1` is the root of the current user.
* `BK=job which=<root> id=<16hex> data=<b64 job.json>` → JSON.parse.
* `BK=last which=<root> id=<id> data=<b64 last.json>`
* `BK=current which=<root> id=<id> alive=0|1 data=<b64 "runId=… pid=… startedAt=… step=… boot=…">` → parse `runId`, `pid`, `startedAt`, `step` with `(?:^|\s)key=(\S+)`; ignore if runId doesn't match `^\d{8}T\d{6}Z-[0-9a-f]{4}$`.
* `BK=conf which=<root> id=<destId> rev=<8hex|none>` (only for own root) → `configs[destId]=rev|null`.
* `BK=leftover …` (docker only).
* `BK=server folder=<sf|none> source=machine-id|dbus|server-id|none`
* `BK=tz data=<b64 timezone>` (e.g. `Europe/Berlin` or `UTC`)
* `BK=now epoch=<unix seconds>` → server clock; UI uses `serverNow = read.now + (Date.now() - readAt)` for "ago" and next-run computations.
* `BK=crontab state=ok|missing|stopped`
* `BK=cron data=<b64 crontab line>` for every crontab line ending in `# job_<id>`.
* `BK=end` → `complete=true`. **If `BK=end` is missing the read is treated as failed** ("CtrlOps could not read the backups.").

Derived: `jobs[] = {job,last,current,leftovers,which,self}` (only entries with job.id; `self` = which equals the own root). Crontab analysis (`yB`), using regex `#\s*job_([A-Za-z0-9_-]+)\s*$` and the strict form `/bin/sh '([^']+)/jobs/([0-9a-f]{16})/run\.sh' cron\s+#\s*job_\2\s*$`:
* `job_ctrlops-recover` → `recover=true`.
* strict match & id is a known job → scheduled.
* strict match & unknown id → **orphan** (`{id,line}`), shown as a row "Orphan schedule" with *Remove*.
* non-strict match (or an id from the legacy format) → `needsUpdate` (legacy).
* `scheduleMissing` = own jobs with `enabled` whose id has no strict crontab line → row tag "Schedule missing" + *Repair*.

Also fetched in parallel at each read: the rclone check (§3.7.15) and (CtrlOps-only) the legacy `jobs.txt` reader — skip the legacy part in Rigs.

#### 3.7.2 Save job (create/edit) (`hee`, label `backup-save`, timeout 90 s, secrets = [rclone config] when a destination record is available)
Create (new job, with config):
```sh
[ -n "${S1+x}" ] || { echo "BK=save fail=secret"; exit 0; }
#@include L_PATH
umask 077
#@include L_ROOT
case "$ROOT" in *"'"*|*%*) echo "BK=save fail=root"; exit 0 ;; esac
W=$(mktemp -d 2>/dev/null) || { echo "BK=save fail=tmp"; exit 0; }
trap 'rm -rf "$W"' EXIT; trap 'exit 129' HUP; trap 'exit 130' INT; trap 'exit 143' TERM
#@include L_JFIELD
#@include L_CRON
#@include L_SETUP_ROOT
#@include L_SERVER_FOLDER
ID='0123456789abcdef'; REV='89abcdef'; BASEREV=''; CRON='0 3 * * *'; JD="$ROOT/jobs/$ID"; NEWCONF=0; NEWJOB=0
setup_root || { echo "BK=save fail=mkdir"; exit 0; }
server_folder make
if [ -f "$JD/job.json" ]; then CUR=$(jfield "$JD/job.json" rev); [ "$CUR" = "$BASEREV" ] || { echo "BK=save fail=rev rev=${CUR:-none}"; exit 0; }
elif [ -n "$BASEREV" ]; then echo "BK=save fail=gone"; exit 0; else NEWJOB=1; fi
[ -d "$JD" ] || { mkdir -p "$JD" && chmod "$DM" "$JD"; } || { echo "BK=save fail=mkdir"; exit 0; }
for f in job.json run.sh; do [ -f "$JD/$f" ] && cp -p "$JD/$f" "$W/old.$f"; done
undo() {
  for f in job.json run.sh; do if [ -f "$W/old.$f" ]; then mv -f "$W/old.$f" "$JD/$f"; else rm -f "$JD/$f"; fi; done
  if [ "$NEWCONF" = 1 ]; then if [ -f "$W/old.conf" ]; then mv -f "$W/old.conf" "$CONF"; else rm -f "$CONF"; fi; fi
  [ "$NEWJOB" = 1 ] && rm -rf "$JD"
  return 0
}
[ -n "$SF" ] || { undo; echo "BK=save fail=server_id"; exit 0; }
: > "$JD/job.json".b64
# … printf '%s\n' '<76-char base64 chunk>' >> "$JD/job.json".b64   (repeated for every chunk of the file content)
base64 -d < "$JD/job.json".b64 > "$JD/job.json".tmp 2>/dev/null && chmod 0640 "$JD/job.json".tmp && mv -f "$JD/job.json".tmp "$JD/job.json" || { rm -f "$JD/job.json".tmp "$JD/job.json".b64; undo; echo "BK=save fail=write"; exit 0; }
rm -f "$JD/job.json".b64
: > "$JD/run.sh".b64
# … printf '%s\n' '<76-char base64 chunk>' >> "$JD/run.sh".b64   (repeated for every chunk of the file content)
base64 -d < "$JD/run.sh".b64 > "$JD/run.sh".tmp 2>/dev/null && chmod 0640 "$JD/run.sh".tmp && mv -f "$JD/run.sh".tmp "$JD/run.sh" || { rm -f "$JD/run.sh".tmp "$JD/run.sh".b64; undo; echo "BK=save fail=write"; exit 0; }
rm -f "$JD/run.sh".b64
for f in job.json run.sh; do sed "s/__CTRLOPS_SERVER_FOLDER__/$SF/g" "$JD/$f" > "$W/sf.tmp" && chmod 0640 "$W/sf.tmp" && mv -f "$W/sf.tmp" "$JD/$f" || { undo; echo "BK=save fail=write"; exit 0; }; done
: > "$ROOT/recover.sh".b64
# … printf '%s\n' '<76-char base64 chunk>' >> "$ROOT/recover.sh".b64   (repeated for every chunk of the file content)
base64 -d < "$ROOT/recover.sh".b64 > "$ROOT/recover.sh".tmp 2>/dev/null && chmod 0640 "$ROOT/recover.sh".tmp && mv -f "$ROOT/recover.sh".tmp "$ROOT/recover.sh" || { rm -f "$ROOT/recover.sh".tmp "$ROOT/recover.sh".b64; undo; echo "BK=save fail=write"; exit 0; }
rm -f "$ROOT/recover.sh".b64
CONF="$ROOT/destinations/fedcba9876543210.conf"
[ -f "$CONF" ] && cp -p "$CONF" "$W/old.conf"
printf '%s' "$S1" | base64 -d > "$W/conf" 2>/dev/null || { undo; echo "BK=save fail=config"; exit 0; }
S1=
case "$(head -n 1 "$W/conf")" in '# ctrlops-rev:'*) ;; *) undo; echo "BK=save fail=config"; exit 0 ;; esac
chmod 0600 "$W/conf" && mv -f "$W/conf" "$CONF" || { undo; echo "BK=save fail=config"; exit 0; }
NEWCONF=1
LINE="$CRON /bin/sh '$ROOT/jobs/$ID/run.sh' cron # job_$ID"
cron_apply() {
  if ! command -v crontab >/dev/null 2>&1; then CRONST=missing; return 0; fi
  cron_read || { undo; echo "BK=save fail=crontab_read"; exit 0; }
  cron_drop_job "$ID"
  if [ 1 = 1 ]; then printf '%s\n' "$LINE" >> "$W/next"; fi
  if other_jobs "$ID" || [ -f "$ROOT/jobs/$ID/job.json" ]; then cron_recover_line 1; else cron_recover_line 0; fi
  cron_commit; cc_r=$?
  [ "$cc_r" = 0 ] || { undo; cron_fail "$cc_r" save; exit 0; }
  if [ "$CRON_CHANGED" = 1 ]; then CRONST=$1; else CRONST=unchanged; fi
}
cron_apply installed
JSF="$SF"
echo "BK=save ok=1 rev=$REV serverFolder=${JSF:-none} cron=$CRONST read=$READ serverNow=${SF:-none}"
```
Differences on edit without a new config (`withConfig:false`, `baseRev` = loaded rev, serverFolder already known): no `[ -n "${S1+x}" ]` guard, no `CONF=…NEWCONF=1` block, no `[ -n "$SF" ] || …server_id` guard and no `sed` server-folder substitution; `BASEREV='<old rev>'`; `JSF='<serverFolder>'`. For a disabled (manual) job the `cron_apply` condition is `[ 0 = 1 ]` and the call is `cron_apply removed`.

The three uploaded files are written with this exact pattern (base64 in 76-char chunks, atomically moved, mode 0640):
```sh
: > "$JD/job.json".b64
printf '%s\n' '<chunk1>' >> "$JD/job.json".b64
printf '%s\n' '<chunk2>' >> "$JD/job.json".b64
base64 -d < "$JD/job.json".b64 > "$JD/job.json".tmp 2>/dev/null && chmod 0640 "$JD/job.json".tmp && mv -f "$JD/job.json".tmp "$JD/job.json" || { rm -f "$JD/job.json".tmp "$JD/job.json".b64; undo; echo "BK=save fail=write"; exit 0; }
rm -f "$JD/job.json".b64
```
Contents: `job.json` = `JSON.stringify(job) + "\n"`; `run.sh` = §3.7.3; `$ROOT/recover.sh` = §3.7.4.

Output: `BK=save ok=1 rev=<rev> serverFolder=<sf|none> cron=installed|removed|unchanged|missing read=user|root|group|acl serverNow=<sf|none>` or `BK=save fail=<reason>[ rev=<cur>]`. Reasons: `secret, root, tmp, mkdir, rev, gone, server_id, write, config, crontab_read, crontab_conflict, crontab_install`. Parser (`uB`) matches `^BK=(?:save|delete|config) .*$` → `{ok, reason, rev, serverFolder, serverNow, cron, read, deleted, failed, written}` (`none` → null).
`cron=missing` means crontab binary absent: job saved but not scheduled (UI shows the "Cron is not on this server" notice with *Install cron*).

#### 3.7.3 Per-job `run.sh` (`tB`) — the actual backup
Rendered for the sample job (S3 destination). Variables block is generated from the job; `RDIR`/`MAN_HEAD` contain the server folder.
```sh
#!/bin/sh
# CtrlOps backup run of job 0123456789abcdef. CtrlOps writes this file again at each Save. Do not edit it.
#@include L_PATH
[ "${BK_INNER:-}" = 1 ] || { if command -v timeout >/dev/null 2>&1; then BK_INNER=1; export BK_INNER; exec timeout -s TERM 43200 /bin/sh "$0" "$@"; fi; }
umask 077
case "$0" in /*/jobs/*/run.sh) ;; *) echo "BKRESULT rc=2 status=failed step=lock kind=other"; exit 2 ;; esac
J=${0%/run.sh}; ROOT=${J%/jobs/*}
TRIGGER=${1:-cron}; case "$TRIGGER" in cron|manual) ;; *) TRIGGER=manual ;; esac
ID='0123456789abcdef'
KIND='files'; STYPE='files'; SNAME=''; SPATH='/var/www/site'
BASE='my-site'; PREFIX=''; FOLDER='_files/my-site-01234567'
DTYPE='s3'; DESTID='fedcba9876543210'; RDIR='my-bucket/backups/web1-a1b2c3d4/_files/my-site-01234567'; CANDEL=1; BWLIMIT=''
KEEP=7; STOP=0; PAT='^my-site-[0-9]{8}T[0-9]{6}Z-[0-9a-f]{4}\.tar\.gz$'
IMG='alpine:3.24.2@sha256:294b683cb724975bec92580e1e685676bd4b50bda910ddb8c51d4cabeaec77e6'; IDS='sha256:320994c3b997e2ec6433f717f153e108023c5bec8fefa8d76b83451d16d05ea8 sha256:33bee74c45f307e3268adc2010c0f55c48e7a6041e12cd12432bb1a46e498e43'; MINRC='1.60.0'
VOLLOCK=''; APPV='1.2.3'
MAN_HEAD='{"schema":1,"kind":"files","source":{"type":"files","name":null,"path":"/var/www/site"},"folder":"_files/my-site-01234567","serverFolder":"web1-a1b2c3d4","jobId":"0123456789abcdef",'
#@include L_BOOT
#@include L_JSONVAL
#@include L_ISO
#@include L_MKD
#@include L_LOCKS
#@include L_KILLTREE
#@include L_RECORDS
#@include L_LEFTOVERS
#@include L_REFUSED
#@include L_SIZING
#@include L_BACKUP_FUNCS
#@include L_BACKUP_MAIN
```
Behaviour summary (for the implementer):
* Self-wraps in `timeout -s TERM 43200` (12 h). Refuses if not located at `*/jobs/*/run.sh`. `TRIGGER` = `$1` (`cron` from crontab, `manual` from the app; when `manual`, `say` also prints to stdout so the app sees progress).
* Steps (each logs `==> STEP <name>` and rewrites `$J/current`): `lock` → `recover` → `precheck` → [`stop` docker only] → `archive` → [`start`] → [`verify` (temp/local mode)] → [`upload` (temp mode)] → `verify` (S3 size check) → `manifest` → `prune` → `done`.
* Locking: `flock -n` on fd 8 for `$ROOT/locks/bk-<id>` (fallback mkdir lock with owner pid+boot id). Busy → status `skipped`, errorKind `busy`, exit 75 (and the log of a skipped run is deleted).
* Precheck: path exists & readable; resolve real path; refuse system paths (`refused_path`); exclude the backup root if inside the source; rclone present and ≥ 1.60.0; config file readable; size via `du -sk`.
* Mode selection: `stream` (default: `tar | tee >(sha256sum) >(wc -c) | rclone rcat`, no temp disk), `temp` (when containers must be stopped, or when `MemAvailable < chunk_MiB*3072 KiB`; archive to `$ROOT/tmp/<RUN>.tar.gz` then `rclone copyto`), `local` (local destination). Disk check for non-stream modes: need = size + 10% + 1 GiB.
* Upload flags: `--s3-chunk-size <CH>M --s3-upload-concurrency 2 [--bwlimit X]`, CH = ceil(sizeKiB / 9216000), clamped 16..512 MiB.
* tar exit 1 for files jobs = warning `files_changed` (not a failure). Empty archive / bad sha → `archive_failed`.
* Verify: `rclone lsjson --stat` Size must equal bytes sent, else `verify_failed`.
* Manifest upload (`rclone rcat … <file>.json`); after this point cancel is refused.
* Prune (only if destination `canDelete`): list `dest:$RDIR`, keep archives matching PAT that have a manifest, never delete the archive just made, never delete archives stamped >1 h in the future (warning `future_archives`), keep `KEEP` newest by manifest ModTime; deletes `<file>` and `<file>.json`. Failures → warning `prune_failed` ⇒ status `partial`.
* `finish` (EXIT trap): decides `cancelled` (if `$J/cancel` exists), `failed/timeout` (≥ 43140 s), or `interrupted`; kills child tree; removes temp/partial files; if manifest not done and upload started → deletes the partial object (if no manifest); writes the run record & last.json; prunes old records/logs; prints the final line:
  `BKRESULT rc=<n> status=<status> step=<step> kind=<errorKind or ->`
  Exit codes: success/partial 0, skipped 75, cancelled 130, interrupted 143, timeout 124, else 1.

#### 3.7.4 `recover.sh` (installed at `$ROOT/recover.sh`, run by `@reboot`)
```sh
#!/bin/sh
# CtrlOps backup recovery at boot (made by CtrlOps).
#@include L_PATH
umask 077
case "$0" in /*/recover.sh) ROOT=${0%/recover.sh} ;; *) exit 2 ;; esac
#@include L_BOOT
#@include L_JSONVAL
RLOG="$ROOT/recover.log"
[ -f "$RLOG" ] && tail -n 200 "$RLOG" > "$RLOG.tmp" 2>/dev/null && mv -f "$RLOG.tmp" "$RLOG"
: >> "$RLOG" && chmod 0640 "$RLOG"
say() { printf '%s %s\n' "$(now_iso)" "$*" >> "$RLOG"; return 0; }
#@include L_ISO
#@include L_LOCKS
#@include L_RECORDS
#@include L_LEFTOVERS
say "Recovery starts (boot $BOOT)."
i=0; while [ $i -lt 60 ] && ! docker info >/dev/null 2>&1; do sleep 5; i=$((i + 1)); done
if docker info >/dev/null 2>&1; then say "Docker answers after $((i * 5)) s."
else say "Docker did not answer in 5 minutes. The lists of stopped containers stay for the next run or Start them."; fi
mkdir -p "$ROOT/locks" "$ROOT/status" 2>/dev/null
for jd in "$ROOT"/jobs/*/; do
  id=${jd%/}; id=${id##*/}
  case "$id" in *[!0-9a-f]*|"") continue ;; esac
  lock_8 "bk-$id" || { say "Job $id: a run holds the lock. Skipped."; continue; }
  for rf in "$ROOT/runs/$id"/*.json; do [ -f "$rf" ] && grep -q '"status":"running"' "$rf" && { mark_interrupted "$rf"; write_last_from "$rf" "$id"; say "Job $id: the run ${rf##*/} did not end. It is now interrupted."; }; done
  rm -f "$ROOT/jobs/$id/current" "$ROOT/jobs/$id/cancel"
  start_leftovers "$ROOT/state/$id.stopped"
  free_locks; exec 8>&-
done
say "Recovery ends."
exit 0
```

#### 3.7.5 Run now — launch through the detached job runner
Body (`iee`):
```sh
#@include L_PATH
#@include L_ROOT
[ -f "$ROOT/jobs/0123456789abcdef/run.sh" ] || { echo "BKRESULT rc=2 status=failed step=lock kind=other"; exit 2; }
exec /bin/sh "$ROOT/jobs/0123456789abcdef/run.sh" manual
```
Launcher (`cQ`, label `job-launch-backup`, timeout 30 s, access plain, paths `~/.cache/ctrlops`, kind `backup`, lock `bk-<jobId>`, extraLocks `[job.volLock]` filtered):
```sh
set -u
umask 022
[ -n "${HOME:-}" ] || { echo "JOB=error reason=home"; exit 0; }
ROOT="$HOME"/'.cache/ctrlops'
JOBS="$HOME"/'.cache/ctrlops/jobs'
LOCKS="$HOME"/'.cache/ctrlops/locks'
LOCK="$LOCKS/bk-0123456789abcdef"
KIND='backup'
#@include L_JOB_ALIVE
user=${SUDO_USER:-$(id -un)}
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

cat > "$J/job.sh" <<'CTRLOPS_JOB_BODY_END'
#@include L_PATH
#@include L_ROOT
[ -f "$ROOT/jobs/0123456789abcdef/run.sh" ] || { echo "BKRESULT rc=2 status=failed step=lock kind=other"; exit 2; }
exec /bin/sh "$ROOT/jobs/0123456789abcdef/run.sh" manual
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
if command -v setsid >/dev/null 2>&1; then
  setsid sh "$J/run.sh" "$J" "$LOCK" "$id" < /dev/null > /dev/null 2>&1 &
else
  nohup sh "$J/run.sh" "$J" "$LOCK" "$id" < /dev/null > /dev/null 2>&1 &
fi
echo $! > "$J/pid"
printf 'JOB=started jobId=%s read=%s\n' "$id" "$read"
```
(With extra locks, the launcher also defines `take_lock_at`/`live_holder` and acquires each extra lock file in `$LOCKS`, writing their paths to `$J/locks`; with `scope:true` (root only) it wraps with `systemd-run --scope --quiet --collect --unit=ctrlops-job-$id`. Not used by the Backup tab.)

Launcher output parsing (`yQ`): find line starting `JOB=`; `JOB=started jobId=<32hex> read=plain|sudo` → started; `JOB=running jobId=<32hex>` followed by `jobId=… user=… kind=… startedAt=…` lines → already running (if holder kind is `backup` and we're launching a backup → **attach** to it; otherwise **busy** → toast "A backup of X runs now." / "A restore of X runs now."); `JOB=error reason=home|user|mkdir|id|lock|secret` → launch error (shown as job failure notice "The backup failed." with report).

#### 3.7.6 Follow a detached job (`K6`, label `job-follow`, timeout 20 s, every 2 s)
```sh
JOBS="$HOME"/'.cache/ctrlops/jobs'
LOCKS="$HOME"/'.cache/ctrlops/locks'
#@include L_JOB_ALIVE
J="$JOBS/00112233445566778899aabbccddeeff"
[ -d "$J" ] || { echo "FOLLOW=gone"; exit 0; }
[ -r "$J/job.log" ] || { echo "FOLLOW=denied"; exit 0; }
echo "FOLLOW=ok"
if [ -f "$J/done" ]; then cat "$J/done"
else pid=$(cat "$J/pid" 2>/dev/null); [ -n "$pid" ] && printf 'ALIVE=%s\n' "$(job_alive "$J" "$pid")"
fi
printf 'chunk='
tail -c +1 "$J/job.log" | head -c 65536 | base64 | tr -d '\n'
echo
```
(`tail -c +<offset+1>`, max 65536 bytes per poll.) Parse (`V6`): `FOLLOW=ok|gone|denied`; `DONE=<exit>` (present once finished); `ALIVE=yes|no|unknown`; `chunk=<base64>` → bytes appended to the accumulated log (decode as UTF-8 streaming). Loop (`nL`):
* wait 2 s between polls, except poll immediately again if the chunk was full (65536 bytes).
* `FOLLOW=denied` while plain and runAs≠plain → switch to runAs access.
* non-ok status: `gone` → state `lost (gone)`; 5 consecutive failures → `lost`.
* ok & chunk not full & `DONE` present → `done` with exitCode.
* ok & chunk not full & `ALIVE=no` → `died` (→ failed).
* after 30 min show "still running" note (`Runs now`); hard cap 725 min → `lost`.
* each chunk: parse progress from the accumulated text (`uee`): steps = all `^==> STEP (\S+)$`; result = last `^BKRESULT rc=(\d+) status=([a-z]+) step=([a-z]+) kind=(\S+)$` (`-` → null).
* final state: `cancelled` if result.status=cancelled or (no result and exit 143); else `done` if result.status ∈ {success, partial, skipped} (or exit 0 without result); else `failed`.

#### 3.7.7 Cancel a running backup (`oee`, label `backup-cancel`, timeout 20 s)
Only offered while the run's steps do not yet include `manifest|prune|done`.
```sh
#@include L_PATH
#@include L_ROOT
#@include L_BOOT
J="$ROOT/jobs/0123456789abcdef"
[ -d "$J" ] || { echo "BK=cancel state=gone"; exit 0; }
[ -f "$J/current" ] || { echo "BK=cancel state=done"; exit 0; }
c=$(cat "$J/current" 2>/dev/null)
pid=$(printf '%s' "$c" | sed -n 's/.*pid=\([0-9][0-9]*\).*/\1/p'); st=$(printf '%s' "$c" | sed -n 's/.*step=\([a-z]*\).*/\1/p'); bt=$(printf '%s' "$c" | sed -n 's/.*boot=\([^ ]*\).*/\1/p')
if [ -z "$pid" ] || [ "$bt" != "$BOOT" ] || ! kill -0 "$pid" 2>/dev/null; then echo "BK=cancel state=done"; exit 0; fi
case "$st" in manifest|prune|done) echo "BK=cancel state=refused"; exit 0 ;; esac
: > "$J/cancel"
kill -TERM "$pid" 2>/dev/null || { rm -f "$J/cancel"; echo "BK=cancel state=done"; exit 0; }
i=0; while [ $i -lt 15 ] && [ -f "$J/current" ]; do sleep 0.2 2>/dev/null || sleep 1; i=$((i + 1)); done
echo "BK=cancel state=sent"
```
Parse: `^BK=cancel state=(sent|refused|gone|done)\b` (default `done`).

#### 3.7.8 Runs history (`yee`, label `backup-runs`, timeout 30 s) and run log (`_ee`, label `backup-log-tail`)
```sh
#@include L_PATH
SYS=/var/lib/ctrlops/backups; USR=; [ -n "${HOME:-}" ] && USR="$HOME/.local/share/ctrlops/backups"
for R in "$SYS" "$USR"; do [ -n "$R" ] && [ -d "$R/runs/0123456789abcdef" ] || continue
  ls -1 "$R/runs/0123456789abcdef" 2>/dev/null | grep -E '^[0-9]{8}T[0-9]{6}Z-[0-9a-f]{4}\.json$' | sort -r | head -n 20 | while read -r f; do printf 'BK=run data=%s\n' "$(base64 < "$R/runs/0123456789abcdef/$f" 2>/dev/null | tr -d '\n')"; done
  break
done
echo BK=end
```
Parse: lines `BK=run data=<b64>` → JSON.parse, keep with `runId`, sort by runId desc, show 20. Each → `{runId,status,outcome,trigger,time:startedAt,finishedAt,bytes,durationSec,errorKind,step,warnings,file,failed}`; outcome map: success→"Done", partial→"Done with a problem", failed→"Failed", skipped→"Skipped", interrupted→"Stopped before the end", cancelled→"Cancelled", running→"Runs now".
```sh
#@include L_PATH
SYS=/var/lib/ctrlops/backups; USR=; [ -n "${HOME:-}" ] && USR="$HOME/.local/share/ctrlops/backups"
F=
for R in "$SYS" "$USR"; do [ -n "$R" ] && [ -r "$R/runs/0123456789abcdef/20260101T030000Z-1a2b.log" ] && { F="$R/runs/0123456789abcdef/20260101T030000Z-1a2b.log"; break; }; done
if [ -n "$F" ]; then printf 'BK=log found=1 data=%s\n' "$(tail -n 200 "$F" | base64 | tr -d '\n')"; else echo "BK=log found=0 data="; fi
```
Parse: `^BK=log found=([01]) data=(\S*)$` → base64-decode text (last 200 lines).

#### 3.7.9 Restore points of a job (`kL`, label `backup-points`, timeout 60 s)
```sh
#@include L_PATH
umask 077
#@include L_ROOT
#@include L_BOOT
W=$(mktemp -d 2>/dev/null) || { echo "BK=points ok=0 kind=other"; exit 0; }
chmod 0700 "$W"; trap 'rm -rf "$W"' EXIT; trap 'exit 129' HUP; trap 'exit 130' INT; trap 'exit 143' TERM
emit() { while read -r n s t; do printf 'BK=%s where=%s name=%s size=%s time=%s\n' "$1" "$2" "$(printf '%s' "$n" | base64 | tr -d '\n')" "$s" "$t"; done; }
#@include L_RCLONE_KIND
CONF="$ROOT/destinations/fedcba9876543210.conf"; [ -r "$CONF" ] || { echo "BK=points ok=0 kind=other"; exit 0; }
command -v rclone >/dev/null 2>&1 || { echo "BK=points ok=0 kind=rclone_missing"; exit 0; }
D='my-bucket/backups/web1-a1b2c3d4/_files/my-site-01234567'
if TZ=UTC rclone lsjson --files-only --no-mimetype --contimeout 5s --timeout 15s --retries 1 --low-level-retries 1 --config "$CONF" "dest:$D" > "$W/ls" 2> "$W/err"; then sed -n 's/.*"Name":"\([^"]*\)".*"Size":\([0-9-]*\).*"ModTime":"\([^"]*\)".*/\1 \2 \3/p' "$W/ls" | emit obj s3
elif ! grep -qi 'directory not found' "$W/err"; then echo "BK=points ok=0 kind=$(rclone_kind "$W/err")"; exit 0; fi
for f in "$ROOT/pre-restore/"'_files/my-site-01234567'/*; do [ -f "$f" ] || continue; printf '%s %s -\n' "${f##*/}" "$(wc -c < "$f" | tr -d ' ')"; done | emit pre local
RUNNING=-
c=$(cat "$ROOT/jobs/0123456789abcdef/current" 2>/dev/null); p=$(printf '%s' "$c" | sed -n 's/.*pid=\([0-9][0-9]*\).*/\1/p'); b=$(printf '%s' "$c" | sed -n 's/.*boot=\([^ ]*\).*/\1/p'); r=$(printf '%s' "$c" | sed -n 's/^runId=\([^ ]*\).*/\1/p')
[ -n "$p" ] && [ "$b" = "$BOOT" ] && kill -0 "$p" 2>/dev/null && [ -n "$r" ] && RUNNING=$r
echo "BK=points ok=1 running=$RUNNING now=$(date +%s)"
```
For "Restore from a destination" (no job; destination passed as secret, `CONF="$W/c"`):
```sh
[ -n "${S1+x}" ] || { echo "BK=points ok=0 kind=other"; exit 0; }
#@include L_PATH
umask 077
#@include L_ROOT
#@include L_BOOT
W=$(mktemp -d 2>/dev/null) || { echo "BK=points ok=0 kind=other"; exit 0; }
chmod 0700 "$W"; trap 'rm -rf "$W"' EXIT; trap 'exit 129' HUP; trap 'exit 130' INT; trap 'exit 143' TERM
emit() { while read -r n s t; do printf 'BK=%s where=%s name=%s size=%s time=%s\n' "$1" "$2" "$(printf '%s' "$n" | base64 | tr -d '\n')" "$s" "$t"; done; }
#@include L_RCLONE_KIND
printf '%s' "$S1" | base64 -d > "$W/c" 2>/dev/null || { echo "BK=points ok=0 kind=other"; exit 0; }; S1=; CONF="$W/c"
command -v rclone >/dev/null 2>&1 || { echo "BK=points ok=0 kind=rclone_missing"; exit 0; }
D='my-bucket/backups/web1-a1b2c3d4/_files/my-site-01234567'
if TZ=UTC rclone lsjson --files-only --no-mimetype --contimeout 5s --timeout 15s --retries 1 --low-level-retries 1 --config "$CONF" "dest:$D" > "$W/ls" 2> "$W/err"; then sed -n 's/.*"Name":"\([^"]*\)".*"Size":\([0-9-]*\).*"ModTime":"\([^"]*\)".*/\1 \2 \3/p' "$W/ls" | emit obj s3
elif ! grep -qi 'directory not found' "$W/err"; then echo "BK=points ok=0 kind=$(rclone_kind "$W/err")"; exit 0; fi
for f in "$ROOT/pre-restore/"'_files/my-site-01234567'/*; do [ -f "$f" ] || continue; printf '%s %s -\n' "${f##*/}" "$(wc -c < "$f" | tr -d ' ')"; done | emit pre local
RUNNING=-
echo "BK=points ok=1 running=$RUNNING now=$(date +%s)"
```
Parse (`TL`): status line `BK=points ok=(\d)( kind=…)?( running=…)?( now=…)?`; entries `^BK=(obj|pre|old) where=(s3|local) name=(\S*) size=(-?\d+) time=(\S+)$` (name base64). For `obj`: parse name with the archive regex (§3.3); `.json` files mark manifests. Point = `{file,size,time,prefix,where,hasManifest,kind:"archive",uploading}`; `uploading` = no manifest and (stamp == running runId, or in browse mode: younger than 12 h). `pre` → `kind:"preRestore"`. States: `preRestore` | `olderFormat` | `uploading` | `ok` (has manifest) | `incomplete`. `canRestore` = not uploading/incomplete; `canDelete` = not uploading; `canDownload` only for local+ok (not used for S3). Sorted newest first, paged 10/page.

#### 3.7.10 Browse a destination (`RL`, label `backup-browse`, timeout 60 s, secret = rclone config)
Level 1 (servers, `serverFolder=null`):
```sh
[ -n "${S1+x}" ] || { echo "BK=browse ok=0 kind=other"; exit 0; }
#@include L_PATH
umask 077
W=$(mktemp -d 2>/dev/null) || { echo "BK=browse ok=0 kind=other"; exit 0; }
chmod 0700 "$W"; trap 'rm -rf "$W"' EXIT; trap 'exit 129' HUP; trap 'exit 130' INT; trap 'exit 143' TERM
printf '%s' "$S1" | base64 -d > "$W/c" 2>/dev/null || { echo "BK=browse ok=0 kind=other"; exit 0; }; S1=
command -v rclone >/dev/null 2>&1 || { echo "BK=browse ok=0 kind=rclone_missing"; exit 0; }
#@include L_RCLONE_KIND
D='my-bucket/backups'
if rclone lsf --dirs-only --contimeout 5s --timeout 15s --retries 1 --low-level-retries 1 --config "$W/c" "dest:$D" > "$W/ls" 2> "$W/err"; then while IFS= read -r n; do printf 'BK=dir name=%s\n' "$(printf '%s' "${n%/}" | base64 | tr -d '\n')"; done < "$W/ls"
elif ! grep -qi 'directory not found' "$W/err"; then echo "BK=browse ok=0 kind=$(rclone_kind "$W/err")"; exit 0; fi
echo BK=browse ok=1
```
Level 2 (folders of a server):
```sh
[ -n "${S1+x}" ] || { echo "BK=browse ok=0 kind=other"; exit 0; }
#@include L_PATH
umask 077
W=$(mktemp -d 2>/dev/null) || { echo "BK=browse ok=0 kind=other"; exit 0; }
chmod 0700 "$W"; trap 'rm -rf "$W"' EXIT; trap 'exit 129' HUP; trap 'exit 130' INT; trap 'exit 143' TERM
printf '%s' "$S1" | base64 -d > "$W/c" 2>/dev/null || { echo "BK=browse ok=0 kind=other"; exit 0; }; S1=
command -v rclone >/dev/null 2>&1 || { echo "BK=browse ok=0 kind=rclone_missing"; exit 0; }
#@include L_RCLONE_KIND
D='my-bucket/backups/web1-a1b2c3d4'
if rclone lsf --dirs-only --contimeout 5s --timeout 15s --retries 1 --low-level-retries 1 --config "$W/c" "dest:$D" > "$W/ls" 2> "$W/err"; then while IFS= read -r n; do printf 'BK=dir name=%s\n' "$(printf '%s' "${n%/}" | base64 | tr -d '\n')"; done < "$W/ls"
elif ! grep -qi 'directory not found' "$W/err"; then echo "BK=browse ok=0 kind=$(rclone_kind "$W/err")"; exit 0; fi
D='my-bucket/backups/web1-a1b2c3d4/_files'
if rclone lsf --dirs-only --contimeout 5s --timeout 15s --retries 1 --low-level-retries 1 --config "$W/c" "dest:$D" > "$W/ls" 2> "$W/err"; then while IFS= read -r n; do printf 'BK=fdir name=%s\n' "$(printf '%s' "${n%/}" | base64 | tr -d '\n')"; done < "$W/ls"
elif ! grep -qi 'directory not found' "$W/err"; then echo "BK=browse ok=0 kind=$(rclone_kind "$W/err")"; exit 0; fi
echo BK=browse ok=1
```
Parse (`EL`): `BK=browse ok=(\d)( kind=…)?`; `BK=dir name=<b64>` / `BK=fdir name=<b64>`. Level 1: servers = dir names matching `^[A-Za-z0-9._-]+-[0-9a-f]{8}$`. Level 2: `dir` (≠ `_files`) → `{folder:name, name, kind: /^bind-[0-9a-f]{8}$/ ? "bind" : "volume"}`; `fdir` → `{folder:"_files/"+name, name: name without /-[0-9a-f]{8}$/, kind:"files"}`. Level 3 = points (§3.7.9 browse variant).

#### 3.7.11 Restore precheck (`IL`, label `backup-restore-precheck`, timeout 90 s)
Run when the restore dialog opens and whenever mode/target change (with the placeholder target `/tmp/ctrlops-restore-check` if empty), and again right before launching.
```sh
#@include L_PATH
umask 077
#@include L_ROOT
W=$(mktemp -d 2>/dev/null) || { echo "BK=precheck ok=0 reason=other"; exit 0; }
chmod 0700 "$W"; trap 'rm -rf "$W"' EXIT; trap 'exit 129' HUP; trap 'exit 130' INT; trap 'exit 143' TERM
#@include L_REFUSED
#@include L_SIZING
#@include L_RCLONE_KIND
TARGET='/var/www/site-restored-20260101-0300'; FILE='my-site-20260101T030000Z-1a2b.tar.gz'; RDIR='my-bucket/backups/web1-a1b2c3d4/_files/my-site-01234567'; ARCH="$ROOT/archives/_files/my-site-01234567/my-site-20260101T030000Z-1a2b.tar.gz"; MODE='newFolder'
CONF="$ROOT/destinations/fedcba9876543210.conf"; [ -r "$CONF" ] || { echo "BK=precheck ok=0 reason=other"; exit 0; }
command -v rclone >/dev/null 2>&1 || { echo "BK=precheck ok=0 reason=rclone_missing"; exit 0; }
SIZE=0
rclone cat --config "$CONF" "dest:$RDIR/$FILE.json" > "$W/m" 2> "$W/err" || { k=$(rclone_kind "$W/err" destination_auth); [ "$k" = point_missing ] && k=manifest_missing; echo "BK=precheck ok=0 reason=$k"; exit 0; }
SIZE=$(rclone lsjson --stat --config "$CONF" "dest:$RDIR/$FILE" 2> "$W/err" | sed -n 's/.*"Size":\([0-9][0-9]*\).*/\1/p'); [ -n "$SIZE" ] || { echo "BK=precheck ok=0 reason=point_missing"; exit 0; }
printf 'BK=manifest data=%s\n' "$(base64 < "$W/m" | tr -d '\n')"
EX=0; [ -e "$TARGET" ] && EX=1
CUR=0; [ "$MODE" = inPlace ] && [ "$EX" = 1 ] && CUR=$(du -sk "$TARGET" 2>/dev/null | awk '{ print $1 }')
: > "$W/u"
case "$MODE" in inPlace|sourceFolder) risky_path "$TARGET" && { echo "BK=precheck ok=0 reason=refused_path"; exit 0; } ;; *) refused_path "$TARGET" && { echo "BK=precheck ok=0 reason=refused_path"; exit 0; } ;; esac
if [ "$MODE" = inPlace ] && docker info >/dev/null 2>&1; then for c in $(docker ps -aq --no-trunc 2>/dev/null); do docker inspect -f '{{range .Mounts}}{{println .Source}}{{end}}' "$c" 2>/dev/null | grep -Fqx -- "$TARGET" && docker inspect -f '{{.Id}}|{{.Name}}|{{.State.Status}}|{{index .Config.Labels "com.docker.swarm.task.id"}}' "$c" 2>/dev/null >> "$W/u"; done; fi
while IFS= read -r l; do [ -n "$l" ] && printf 'BK=user data=%s\n' "$(printf '%s' "$l" | base64 | tr -d '\n')"; done < "$W/u"
FREE=$(free_kb "$ROOT"); [ -n "$FREE" ] || FREE=-1
echo "BK=precheck ok=1 bytes=${SIZE:-0} free=$FREE current=${CUR:-0} targetExists=$EX"
```
(When restoring from a browsed destination: guard `[ -n "${S1+x}" ]`, `CONF="$W/c"` from the secret. For local archives: checks `$ARCH` and `$ARCH.json` exist, `cat "$ARCH.json" > "$W/m"; SIZE=$(wc -c < "$ARCH")`.)
Parse (`$L`): status line `BK=precheck …`; `BK=manifest data=<b64 JSON>`; `BK=user data=<b64 "id|name|state|swarmTaskId">`. If `ok!=1` → `{ok:false, reason}`. Else compute `bytes` = manifest.bytes ?? `bytes`, `current` = `current`×1024, `free` = `free`×1024 (null if -1), `need` = (download? bytes:0) + (inPlace? current:0) + 1 GiB. Refusal reason priority: `swarm` (inPlace & a swarm task container) → `target_exists` (newFolder/newVolume & target exists) → `manifest_missing` (manifest sha256 not 64 hex) → `disk_full` (free < need). UI messages: disk_full "There is not enough free disk space. CtrlOps needs X. The server has Y."; refused_path "CtrlOps cannot restore to P."; target_exists "A folder with this name exists."; others → failure notice "CtrlOps could not read the backup." + cause text.

#### 3.7.12 Restore body (`Pw`) — launched via the job runner
kind `restore`, lock `rs-<fnv16(folder)>`, extraLocks `[volLock]` where volLock = `vol-<fnv16(target)>` (or the job's volLock for in-place volume restore). Body for mode `newFolder` (files):
```sh
#@include L_PATH
umask 077
#@include L_ROOT
#@include L_BOOT
#@include L_LOCKS
#@include L_KILLTREE
#@include L_REFUSED
#@include L_SIZING
#@include L_RCLONE_KIND
MODE='newFolder'; STYPE='files'; TARGET='/var/www/site-restored-20260101-0300'; FOLDER='_files/my-site-01234567'; BASE='my-site'
WHERE='s3'; PKIND='archive'; FILE='my-site-20260101T030000Z-1a2b.tar.gz'; SHA='aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'
DESTID='fedcba9876543210'; CONF="$ROOT/destinations/"'fedcba9876543210.conf'; RDIR='my-bucket/backups/web1-a1b2c3d4/_files/my-site-01234567'; OLDDIR=''; TEMPCONF=0
ARCH="$ROOT/archives/_files/my-site-01234567/my-site-20260101T030000Z-1a2b.tar.gz"
IMG='alpine:3.24.2@sha256:294b683cb724975bec92580e1e685676bd4b50bda910ddb8c51d4cabeaec77e6'; IDS='sha256:320994c3b997e2ec6433f717f153e108023c5bec8fefa8d76b83451d16d05ea8 sha256:33bee74c45f307e3268adc2010c0f55c48e7a6041e12cd12432bb1a46e498e43'
VOLLOCK='vol-8e24c5e94e07bd83'; RSKEY='rs-8e24c5e94e07bd83'; STRIP=1
CREATE=''
#@include L_RESTORE_FUNCS
#@include L_RESTORE_MAIN
```
Modes: `newFolder` (files; target must not exist; `mkdir -p`; extract with `--strip-components=1` because archives contain the leaf folder), `sourceFolder` (files; target = source path, must exist; overwrites same-named files, other files stay; **not cancelable** once extracting), plus docker-only `inPlace`, `newVolume`, `gone`. `SHA` comes from the precheck manifest; mismatch → `checksum_mismatch`. Restore prints `BKINFO rolledBack=0|1 copy=<b64 path> notStarted=<n>` and the `BKRESULT` line. Parse (`Fw`) = steps + result + `^BKINFO rolledBack=([01]) copy=(\S*) notStarted=(\d+)$`.
Progress steps shown: `download` (S3 only) → `checksum` → `extract` (labels "Get the backup", "Check the backup", "Restore the backup"); step state pending/active/done/failed. Cancel restore = job-runner cancel (§3.7.13); allowed for newFolder/newVolume/gone until step `start` appears, for others until step `stop` appears.
Before launching a restore from a browsed destination, the rclone config is first written to the server via the config script (§3.7.16) — `TEMPCONF=1` makes the restore delete it afterwards if no job uses it.

#### 3.7.13 Cancel restore (`uQ`, label `restore-cancel`, `refuseAfterPhase:false`)
```sh
JOBS="$HOME"/'.cache/ctrlops/jobs'
LOCKS="$HOME"/'.cache/ctrlops/locks'
#@include L_JOB_ALIVE
J="$JOBS/00112233445566778899aabbccddeeff"
[ -d "$J" ] || { echo "CANCEL=gone"; exit 0; }
[ -f "$J/done" ] && { echo "CANCEL=done"; exit 0; }
pid=$(cat "$J/pid" 2>/dev/null)
case "$pid" in ''|*[!0-9]*) echo "CANCEL=gone"; exit 0 ;; esac
kill -s TERM -- "-$pid" 2>/dev/null || { pkill -TERM -P "$pid" 2>/dev/null; kill -s TERM "$pid" 2>/dev/null; }
i=0
while [ $i -lt 20 ] && [ ! -f "$J/done" ] && [ "$(job_alive "$J" "$pid")" = yes ]; do sleep 0.1 2>/dev/null || sleep 1; i=$((i + 1)); done
if [ ! -f "$J/done" ] && [ "$(job_alive "$J" "$pid")" = no ]; then
  printf 'DONE=143\n' > "$J/done.tmp" && mv -f "$J/done.tmp" "$J/done"
  grep -qx "jobId=00112233445566778899aabbccddeeff" "$LOCKS/rs-f2403d77d8fef49d" 2>/dev/null && rm -f "$LOCKS/rs-f2403d77d8fef49d"
  [ -f "$J/locks" ] && while IFS= read -r L; do grep -qx "jobId=00112233445566778899aabbccddeeff" "$L" 2>/dev/null && rm -f "$L"; done < "$J/locks"
fi
echo "CANCEL=sent"
```
Parse: `CANCEL=(\w+)` → `sent|done|gone|refused` (else `error`).

#### 3.7.14 Delete job (`wee`, label `backup-delete`, timeout 10 min) / delete one restore point (`vee`, label `backup-delete-point`, 60 s)
```sh
#@include L_PATH
umask 077
#@include L_ROOT
case "$ROOT" in *"'"*|*%*) echo "BK=delete fail=root"; exit 0 ;; esac
W=$(mktemp -d 2>/dev/null) || { echo "BK=delete fail=tmp"; exit 0; }
trap 'rm -rf "$W"' EXIT; trap 'exit 129' HUP; trap 'exit 130' INT; trap 'exit 143' TERM
#@include L_JFIELD
#@include L_CRON
#@include L_BOOT
#@include L_LOCKS
ID='0123456789abcdef'; JD="$ROOT/jobs/$ID"; DEL=0; BAD=0
[ -d "$JD" ] || { echo "BK=delete fail=gone"; exit 0; }
mkdir -p "$ROOT/locks" 2>/dev/null
lock_8 "bk-$ID" || { echo "BK=delete fail=busy"; exit 0; }
VL=$(jfield "$JD/job.json" volLock); if [ -n "$VL" ]; then lock_7 "$VL" || { free_locks; echo "BK=delete fail=busy"; exit 0; }; fi
LINE=
cron_apply() {
  if ! command -v crontab >/dev/null 2>&1; then CRONST=missing; return 0; fi
  cron_read || { undo; echo "BK=delete fail=crontab_read"; exit 0; }
  cron_drop_job "$ID"
  if false; then printf '%s\n' "$LINE" >> "$W/next"; fi
  if other_jobs "$ID" || [ -f "$ROOT/jobs/$ID/job.json" ]; then cron_recover_line 1; else cron_recover_line 0; fi
  cron_commit; cc_r=$?
  [ "$cc_r" = 0 ] || { undo; cron_fail "$cc_r" delete; exit 0; }
  if [ "$CRON_CHANGED" = 1 ]; then CRONST=$1; else CRONST=unchanged; fi
}
mv "$JD/job.json" "$W/job.json" 2>/dev/null
undo() { mv -f "$W/job.json" "$JD/job.json" 2>/dev/null; free_locks; }
cron_apply removed
PAT='^my-site-[0-9]{8}T[0-9]{6}Z-[0-9a-f]{4}\.tar\.gz$'
if [ "s3" = s3 ]; then
  CONF="$ROOT/destinations/fedcba9876543210.conf"; RDIR='my-bucket/backups/web1-a1b2c3d4/_files/my-site-01234567'
  rclone lsf --files-only --config "$CONF" "dest:$RDIR" > "$W/ls" 2>/dev/null || : > "$W/ls"
  grep -E "$PAT" "$W/ls" > "$W/del" || :
  while read -r a; do if rclone deletefile --config "$CONF" "dest:$RDIR/$a" 2>/dev/null; then DEL=$((DEL + 1)); rclone deletefile --config "$CONF" "dest:$RDIR/$a.json" 2>/dev/null; else BAD=$((BAD + 1)); fi; done < "$W/del"
else
  LD="$ROOT/archives/_files/my-site-01234567"
  ls -1 "$LD" 2>/dev/null | grep -E "$PAT" > "$W/del" || :
  while read -r a; do if rm -f -- "$LD/$a" "$LD/$a.json"; then DEL=$((DEL + 1)); else BAD=$((BAD + 1)); fi; done < "$W/del"
fi
DEST=$(sed -n 's/.*"destination":{"id":"\([0-9a-f]*\)".*/\1/p' "$W/job.json")
rm -rf -- "$JD" "$ROOT/runs/$ID"; rm -f -- "$ROOT/status/$ID.last.json" "$ROOT/state/$ID.stopped"
if [ -n "$DEST" ] && ! grep -l "\"destination\":{\"id\":\"$DEST\"" "$ROOT"/jobs/*/job.json >/dev/null 2>&1; then rm -f -- "$ROOT/destinations/$DEST.conf"; fi
free_locks
echo "BK=delete ok=1 cron=$CRONST deleted=$DEL failed=$BAD"
```
(Without "Also delete the backups" the `PAT=… fi` block is omitted.) Output `BK=delete ok=1 cron=… deleted=<n> failed=<n>` or `BK=delete fail=gone|busy|crontab_read|crontab_conflict|crontab_install|root|tmp`.
```sh
#@include L_PATH
umask 077
#@include L_ROOT
W=$(mktemp -d 2>/dev/null) || { echo "BK=save fail=tmp"; exit 0; }
trap 'rm -rf "$W"' EXIT; trap 'exit 129' HUP; trap 'exit 130' INT; trap 'exit 143' TERM
#@include L_BOOT
#@include L_LOCKS
#@include L_RCLONE_KIND
ID='0123456789abcdef'; F='my-site-20260101T030000Z-1a2b.tar.gz'; GONE=0
mkdir -p "$ROOT/locks" 2>/dev/null
lock_8 "bk-$ID" || { echo "BK=save fail=busy"; exit 0; }
CONF="$ROOT/destinations/fedcba9876543210.conf"; [ -r "$CONF" ] || { echo "BK=save fail=other"; exit 0; }
RDIR='my-bucket/backups/web1-a1b2c3d4/_files/my-site-01234567'
if ! rclone deletefile --config "$CONF" "dest:$RDIR/$F" 2> "$W/err"; then k=$(rclone_kind "$W/err" permission_denied); [ "$k" = point_missing ] || { echo "BK=save fail=$k"; exit 0; }; GONE=1; fi
rclone deletefile --config "$CONF" "dest:$RDIR/$F.json" 2> "$W/err" || { k=$(rclone_kind "$W/err" permission_denied); [ "$k" = point_missing ] || { echo "BK=save fail=$k"; exit 0; }; [ "$GONE" = 1 ] && { echo "BK=save fail=point_missing"; exit 0; }; }
free_locks
echo "BK=save ok=1 rev=none serverFolder=none cron=unchanged read=none"
```
(For a local or pre-restore point: `LD="$ROOT/"'archives/<folder>'` or `'pre-restore/<folder>'`; `[ -f "$LD/$F" ] || [ -f "$LD/$F.json" ] || fail point_missing; rm -f -- "$LD/$F" "$LD/$F.json" || fail permission_denied`. If destination `canDelete === false` the whole script is just `echo "BK=save fail=cannot_delete"`.) Output uses the `BK=save` protocol.

#### 3.7.15 Repair schedule (`mee`, label `backup-repair`, 90 s) and remove orphan crontab line (`gee`, label `backup-orphan`, 90 s)
```sh
#@include L_PATH
umask 077
#@include L_ROOT
case "$ROOT" in *"'"*|*%*) echo "BK=save fail=root"; exit 0 ;; esac
W=$(mktemp -d 2>/dev/null) || { echo "BK=save fail=tmp"; exit 0; }
trap 'rm -rf "$W"' EXIT; trap 'exit 129' HUP; trap 'exit 130' INT; trap 'exit 143' TERM
#@include L_JFIELD
#@include L_CRON
ID='0123456789abcdef'; JD="$ROOT/jobs/$ID"
[ -f "$JD/job.json" ] || { echo "BK=save fail=gone"; exit 0; }
undo() { :; }
CRON=$(sed -n 's/.*"schedule":{"preset":"[a-z]*","cron":"\([0-9*/, -]*\)"}.*/\1/p' "$JD/job.json")
[ -n "$CRON" ] || { echo "BK=save fail=write"; exit 0; }
REV=$(jfield "$JD/job.json" rev); SF=$(jfield "$JD/job.json" serverFolder); READ=$(cat "$ROOT/.read" 2>/dev/null)
LINE="$CRON /bin/sh '$ROOT/jobs/$ID/run.sh' cron # job_$ID"
cron_apply() {
  if ! command -v crontab >/dev/null 2>&1; then CRONST=missing; return 0; fi
  cron_read || { undo; echo "BK=save fail=crontab_read"; exit 0; }
  cron_drop_job "$ID"
  if grep -q '"enabled":true' "$JD/job.json"; then printf '%s\n' "$LINE" >> "$W/next"; fi
  if other_jobs "$ID" || [ -f "$ROOT/jobs/$ID/job.json" ]; then cron_recover_line 1; else cron_recover_line 0; fi
  cron_commit; cc_r=$?
  [ "$cc_r" = 0 ] || { undo; cron_fail "$cc_r" save; exit 0; }
  if [ "$CRON_CHANGED" = 1 ]; then CRONST=$1; else CRONST=unchanged; fi
}
cron_apply installed
echo "BK=save ok=1 rev=$REV serverFolder=${SF:-none} cron=$CRONST read=${READ:-user}"
```
```sh
#@include L_PATH
umask 077
#@include L_ROOT
case "$ROOT" in *"'"*|*%*) echo "BK=save fail=root"; exit 0 ;; esac
W=$(mktemp -d 2>/dev/null) || { echo "BK=save fail=tmp"; exit 0; }
trap 'rm -rf "$W"' EXIT; trap 'exit 129' HUP; trap 'exit 130' INT; trap 'exit 143' TERM
#@include L_JFIELD
#@include L_CRON
LINE='0 3 * * * /bin/sh '\''/home/u/.local/share/ctrlops/backups/jobs/aaaaaaaaaaaaaaaa/run.sh'\'' cron # job_aaaaaaaaaaaaaaaa'
command -v crontab >/dev/null 2>&1 || { echo "BK=save fail=crontab_read"; exit 0; }
cron_read || { echo "BK=save fail=crontab_read"; exit 0; }
grep -Fvx -- "$LINE" "$W/cur" > "$W/next" || :
cron_commit; cc_r=$?; [ "$cc_r" = 0 ] || { cron_fail "$cc_r" save; exit 0; }
if [ "$CRON_CHANGED" = 1 ]; then CRONST=removed; else CRONST=unchanged; fi
echo "BK=save ok=1 rev=none serverFolder=none cron=$CRONST read=none"
```
(The orphan line must match `# job_[A-Za-z0-9_-]+\s*$` and contain no newline.) Enable/disable without editing (`pee`) exists in the engine but is not used by the Backup tab:
```sh
#@include L_PATH
umask 077
#@include L_ROOT
case "$ROOT" in *"'"*|*%*) echo "BK=save fail=root"; exit 0 ;; esac
W=$(mktemp -d 2>/dev/null) || { echo "BK=save fail=tmp"; exit 0; }
trap 'rm -rf "$W"' EXIT; trap 'exit 129' HUP; trap 'exit 130' INT; trap 'exit 143' TERM
#@include L_JFIELD
#@include L_CRON
ID='0123456789abcdef'; JD="$ROOT/jobs/$ID"
[ -f "$JD/job.json" ] || { echo "BK=save fail=gone"; exit 0; }
cp -p "$JD/job.json" "$W/old.json"
undo() { mv -f "$W/old.json" "$JD/job.json"; }
REV=$(od -An -N4 -tx1 /dev/urandom 2>/dev/null | tr -d ' \n'); case "$REV" in [0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f]) ;; *) echo "BK=save fail=write"; exit 0 ;; esac
sed -e 's/"enabled":true/"enabled":false/' -e 's/"enabled":false/"enabled":false/' -e "s/\"rev\":\"[0-9a-f]*\"/\"rev\":\"$REV\"/" -e "s/\"updatedAt\":\"[^\"]*\"/\"updatedAt\":\"$(date -u +%Y-%m-%dT%H:%M:%SZ)\"/" "$JD/job.json" > "$W/new.json" && chmod 0640 "$W/new.json" && mv -f "$W/new.json" "$JD/job.json" || { echo "BK=save fail=write"; exit 0; }
CRON=$(sed -n 's/.*"schedule":{"preset":"[a-z]*","cron":"\([0-9*/, -]*\)"}.*/\1/p' "$JD/job.json")
[ -n "$CRON" ] || { undo; echo "BK=save fail=write"; exit 0; }
SF=$(jfield "$JD/job.json" serverFolder); READ=$(cat "$ROOT/.read" 2>/dev/null)
LINE="$CRON /bin/sh '$ROOT/jobs/$ID/run.sh' cron # job_$ID"
cron_apply() {
  if ! command -v crontab >/dev/null 2>&1; then CRONST=missing; return 0; fi
  cron_read || { undo; echo "BK=save fail=crontab_read"; exit 0; }
  cron_drop_job "$ID"
  if [ 0 = 1 ]; then printf '%s\n' "$LINE" >> "$W/next"; fi
  if other_jobs "$ID" || [ -f "$ROOT/jobs/$ID/job.json" ]; then cron_recover_line 1; else cron_recover_line 0; fi
  cron_commit; cc_r=$?
  [ "$cc_r" = 0 ] || { undo; cron_fail "$cc_r" save; exit 0; }
  if [ "$CRON_CHANGED" = 1 ]; then CRONST=$1; else CRONST=unchanged; fi
}
cron_apply removed
echo "BK=save ok=1 rev=$REV serverFolder=${SF:-none} cron=$CRONST read=${READ:-user}"
```

#### 3.7.16 Destination test (`dee`, label `backup-test`, timeout 45 s, secret = rclone config) and config sync (`cB`, label `backup-config-sync`/`backup-config`, 30 s)
```sh
[ -n "${S1+x}" ] || { echo "BK=test ok=0 kind=other"; exit 0; }
#@include L_PATH
umask 077
T=$(mktemp -d 2>/dev/null) || { echo "BK=test ok=0 kind=other"; exit 0; }
chmod 0700 "$T"; trap 'rm -rf "$T"' EXIT; trap 'exit 129' HUP; trap 'exit 130' INT; trap 'exit 143' TERM
printf '%s' "$S1" | base64 -d > "$T/c" 2>/dev/null || { echo "BK=test ok=0 kind=other"; exit 0; }
S1=
command -v rclone >/dev/null 2>&1 || { echo "BK=test ok=0 kind=rclone_missing"; exit 0; }
#@include L_VER_GE
RV=$(rclone version 2>/dev/null | sed -n '1s/^rclone v\([0-9][0-9.]*\).*/\1/p'); [ -n "$RV" ] && ver_ge "$RV" '1.60.0' || { echo "BK=test ok=0 kind=rclone_missing reason=old_version"; exit 0; }
#@include L_RCLONE_KIND
TO=; command -v timeout >/dev/null 2>&1 && TO="timeout 20"
FL="--contimeout 5s --timeout 15s --retries 1 --low-level-retries 1 --bwlimit 10M"; DIR='my-bucket/backups'
step_fail() { if [ "$1" = 124 ]; then echo "BK=test ok=0 kind=timeout"; else echo "BK=test ok=0 kind=$(rclone_kind "$T/err" "$2")"; fi; exit 0; }
$TO rclone lsf --max-depth 1 $FL --config "$T/c" "dest:$DIR" > /dev/null 2> "$T/err"; r=$?
if [ "$r" != 0 ] && ! grep -qi "directory not found" "$T/err"; then step_fail "$r" destination_auth; fi
printf 'ctrlops\n' | $TO rclone rcat $FL --config "$T/c" "dest:$DIR/.ctrlops-test" > /dev/null 2> "$T/err"; r=$?
[ "$r" = 0 ] || step_fail "$r" no_write
CD=1; $TO rclone deletefile $FL --config "$T/c" "dest:$DIR/.ctrlops-test" > /dev/null 2> "$T/err" || CD=0
echo "BK=test ok=1 canDelete=$CD"
```
Parse (`fee`): `^BK=test .*$` → `{ok: ok=1, kind (when not ok, default other), canDelete: canDelete=1}`. Kinds and messages: `destination_auth` "The keys are not correct.", `bucket_missing` "The bucket {bucket} does not exist.", `no_write` "The keys cannot write files to the bucket.", `endpoint_unreachable` "CtrlOps cannot connect to the endpoint.", `timeout` "The test did not end in 20 seconds.", `rclone_missing` "rclone is not on this server.", other "Could not reach destination". `canDelete=0` → warning "The keys cannot delete files." and the destination is saved with `canDelete:false` (then pruning is disabled: "Old backups stay: these keys cannot delete files.").
```sh
[ -n "${S1+x}" ] || { echo "BK=config fail=secret"; exit 0; }
#@include L_PATH
umask 077
#@include L_ROOT
case "$ROOT" in *"'"*|*%*) echo "BK=config fail=root"; exit 0 ;; esac
W=$(mktemp -d 2>/dev/null) || { echo "BK=config fail=tmp"; exit 0; }
trap 'rm -rf "$W"' EXIT; trap 'exit 129' HUP; trap 'exit 130' INT; trap 'exit 143' TERM
#@include L_JFIELD
#@include L_CRON
#@include L_SETUP_ROOT
setup_root || { echo "BK=config fail=mkdir"; exit 0; }
CONF="$ROOT/destinations/fedcba9876543210.conf"
if [ "$(head -n 1 "$CONF" 2>/dev/null)" = '# ctrlops-rev:0a1b2c3d' ]; then S1=; echo "BK=config ok=1 written=0"; exit 0; fi
printf '%s' "$S1" | base64 -d > "$W/conf" 2>/dev/null || { echo "BK=config fail=config"; exit 0; }
S1=
chmod 0600 "$W/conf" && mv -f "$W/conf" "$CONF" || { echo "BK=config fail=write"; exit 0; }
echo "BK=config ok=1 written=1"
```
Output `BK=config ok=1 written=0|1` / `BK=config fail=secret|mkdir|config|write|…`. **Config sync** (`xB`): after every successful read, for each `BK=conf id rev` where the local destination record's rev differs, run this script once per (server,dest,rev) (silently, logged only).

#### 3.7.17 rclone check / install (needs root)
Check (`ML`, label `backup-rclone-check`, 20 s, plain, run with every read):
```sh
#@include L_PATH
A=$(uname -m 2>/dev/null); case "$A" in x86_64|amd64) A=amd64 ;; aarch64|arm64) A=arm64 ;; *) A=other ;; esac
if command -v rclone >/dev/null 2>&1; then P=1; V=$(rclone version 2>/dev/null | sed -n '1s/^rclone v\([0-9][0-9.]*\).*/\1/p'); else P=0; V=; fi
PKG=; for m in apt-get dnf yum apk pacman zypper; do command -v $m >/dev/null 2>&1 && { PKG=$m; break; }; done
PV=
case "$PKG" in
  apt-get) PV=$(apt-cache policy rclone 2>/dev/null | sed -n 's/^ *Candidate: *\([^ ]*\).*/\1/p' | head -n 1); [ "$PV" = "(none)" ] && PV= ;;
  dnf|yum) PV=$($PKG -C -q info rclone 2>/dev/null | sed -n 's/^Version *: *\([^ ]*\).*/\1/p' | head -n 1) ;;
  apk) PV=$(apk policy rclone 2>/dev/null | sed -n '2s/^ *\([0-9][^:]*\):.*/\1/p') ;;
esac
echo "BK=rclone present=$P version=${V:--} arch=$A pkg=${PKG:--} pkgVersion=${PV:--}"
```
Parse (`AL`): `^BK=rclone present=…` → `{present, version, ok: present && version ≥ 1.60.0, arch: amd64|arm64|other, pkg, pkgVersion}` (`-` → null). Not ok → warning notice "rclone is not on this server." with button **Install rclone**.

Pinned install (`OL`, used when arch is amd64/arm64; rclone **1.75.2**, sha256 amd64 `349ac8fba6ff65d6247043f1750cdcb518ec5d500ef91463a10d37c0ccdf3702`, arm64 `7e1e8d69654941b7b7df84ee74c5f7fb09cce7d5496947fb7bf16b55ff427d10`; label `rclone-install`, timeout 10 min):
```sh
#@include L_PATH
umask 022
[ "$(id -u)" = 0 ] || { echo "BK=rclone ok=0 fail=root"; exit 0; }
T=$(mktemp -d 2>/dev/null) || { echo "BK=rclone ok=0 fail=download"; exit 0; }
trap 'rm -rf "$T"' EXIT; trap 'exit 129' HUP; trap 'exit 130' INT; trap 'exit 143' TERM
URL='https://downloads.rclone.org/v1.75.2/rclone-v1.75.2-linux-amd64.zip'; SUM='349ac8fba6ff65d6247043f1750cdcb518ec5d500ef91463a10d37c0ccdf3702'
if command -v curl >/dev/null 2>&1; then curl -fsSL --retry 2 --max-time 300 -o "$T/r.zip" "$URL" 2>/dev/null; elif command -v wget >/dev/null 2>&1; then wget -q -T 60 -O "$T/r.zip" "$URL"; else false; fi || { echo "BK=rclone ok=0 fail=download"; exit 0; }
GOT=$( (sha256sum "$T/r.zip" 2>/dev/null || shasum -a 256 "$T/r.zip" 2>/dev/null) | cut -c1-64)
[ "$GOT" = "$SUM" ] || { echo "BK=rclone ok=0 fail=checksum"; exit 0; }
mkdir -p "$T/x"
if command -v unzip >/dev/null 2>&1; then unzip -q -o "$T/r.zip" -d "$T/x"; elif command -v busybox >/dev/null 2>&1; then busybox unzip -q -o "$T/r.zip" -d "$T/x"; elif command -v python3 >/dev/null 2>&1; then python3 -m zipfile -e "$T/r.zip" "$T/x"; else false; fi >/dev/null 2>&1 || { echo "BK=rclone ok=0 fail=unzip"; exit 0; }
B="$T/x/rclone-v1.75.2-linux-amd64/rclone"; [ -f "$B" ] || { echo "BK=rclone ok=0 fail=unzip"; exit 0; }
mkdir -p /usr/local/bin && { install -m 0755 "$B" /usr/local/bin/rclone 2>/dev/null || { cp -f "$B" /usr/local/bin/rclone && chmod 0755 /usr/local/bin/rclone; }; } || { echo "BK=rclone ok=0 fail=install"; exit 0; }
V=$(/usr/local/bin/rclone version 2>/dev/null | sed -n '1s/^rclone v\([0-9][0-9.]*\).*/\1/p')
[ -n "$V" ] || { echo "BK=rclone ok=0 fail=install"; exit 0; }
echo "BK=rclone ok=1 version=$V"
```
Package-manager fallback (`DL`; commands per manager: apt-get `apt-get update && apt-get install -y rclone`, dnf `dnf install -y rclone`, yum `yum install -y rclone`, apk `apk add --no-cache rclone`, pacman `pacman -Sy --noconfirm rclone`, zypper `zypper --non-interactive install rclone`):
```sh
#@include L_PATH
#@include L_VER_GE
[ "$(id -u)" = 0 ] || { echo "BK=rclone ok=0 fail=root"; exit 0; }
{ apt-get update && apt-get install -y rclone; } >/dev/null 2>&1 < /dev/null || { echo "BK=rclone ok=0 fail=pkg"; exit 0; }
V=$(rclone version 2>/dev/null | sed -n '1s/^rclone v\([0-9][0-9.]*\).*/\1/p')
[ -n "$V" ] || { echo "BK=rclone ok=0 fail=pkg"; exit 0; }
ver_ge "$V" '1.60.0' || { echo "BK=rclone ok=0 fail=old_version version=$V"; exit 0; }
echo "BK=rclone ok=1 version=$V"
```
(Shown for apt-get; the install line is swapped per package manager. Stdout/stderr of the package manager are discarded and `DEBIAN_FRONTEND` is not set.) Parse (`BL`): `^BK=rclone ok=…` → `{ok, reason: fail (root|download|checksum|unzip|install|pkg|old_version), version}`.
"Show commands" text shown in the consent dialog (for manual install):
```
curl -fsSL -o /tmp/rclone.zip https://downloads.rclone.org/v1.75.2/rclone-v1.75.2-linux-amd64.zip
echo "349ac8fba6ff65d6247043f1750cdcb518ec5d500ef91463a10d37c0ccdf3702  /tmp/rclone.zip" | sha256sum -c -
unzip -q -o /tmp/rclone.zip -d /tmp/rclone
sudo install -m 0755 /tmp/rclone/rclone-v1.75.2-linux-amd64/rclone /usr/local/bin/rclone
rm -rf /tmp/rclone /tmp/rclone.zip
rclone version
```
(or `sudo <pkg> install rclone` when arch is unknown.)

#### 3.7.18 Cron install / start (needs root)
Notice when `BK=crontab state=missing`: "Cron is not on this server. Backups cannot run on a schedule." + **Install cron**; when `stopped`: "Cron does not run on this server." + **Start cron**. These call the shared Cron-Jobs agent script (see the Cron Jobs spec) via `invoke("ssh_execute_private_command_with_stdin", { sessionId: backupSessionId, command: "/bin/sh -s -- install" | "/bin/sh -s -- start", stdin: <cron agent script>, timeoutMs: 300000 | 120000 })`. Relevant agent branches:
```sh
run_root() {
  if [ "$(id -u)" -eq 0 ]; then sh -c "$1"; elif command -v sudo >/dev/null 2>&1; then sudo -n sh -c "$1"; else return 1; fi
}
start)
  run_root 'systemctl start cron 2>/dev/null || systemctl start crond 2>/dev/null || service cron start 2>/dev/null || service crond start 2>/dev/null || rc-service dcron start 2>/dev/null' || fail privilege ;;
install)
  if command -v apt-get >/dev/null 2>&1; then cmd='apt-get update && apt-get install -y cron'; elif command -v dnf >/dev/null 2>&1; then cmd='dnf install -y cronie'; elif command -v yum >/dev/null 2>&1; then cmd='yum install -y cronie'; elif command -v apk >/dev/null 2>&1; then cmd='apk add --no-cache dcron'; elif command -v pacman >/dev/null 2>&1; then cmd='pacman -Sy --noconfirm cronie'; elif command -v zypper >/dev/null 2>&1; then cmd='zypper install -y cronie'; else fail packageManager; fi
  run_root "$cmd" || fail privilege ;;
```
(`fail X` prints `ERROR:X`; success prints `OK`.) Errors: output line `^ERROR:(.+)` or `success=false` → toast-less notice "CtrlOps could not change the cron service." (kind `permission_denied` if message contains `privilege`, else `cron_missing`). Success toasts: "Cron installed and service started successfully!" / "Cron service started!", then re-read. Note: uses `sudo -n` only — **no password prompt**; Rigs could reuse its sudo flow instead.

### 3.8 Error kinds (code → user text)
Normalization (`e8`): `rejected→sudo_rejected`, `notSudoer→sudo_not_sudoer`, `needsPassword→sudo_needs_password`, `timedOut→timeout`, `lock|running→busy`, `conflict→crontab_conflict`, `cronMissing→cron_missing`, `denied→permission_denied`, `rev→other`; known kinds pass through; anything else → `other`.

| kind | text ("Likely cause") |
|---|---|
| destination_auth | The S3 keys are not correct. |
| bucket_missing | The bucket does not exist. |
| no_write | The keys cannot write files to the bucket. |
| endpoint_unreachable | The server cannot connect to the endpoint. |
| rclone_missing | rclone is not on this server. |
| cron_missing | Cron is not on this server. |
| image_pull_failed | CtrlOps could not get the image {image}. |
| volume_missing | The volume {volume} is not on the server. |
| disk_full | The disk of the server is full. |
| archive_failed | CtrlOps could not make the archive. |
| upload_failed | The upload to {destination} failed. |
| verify_failed | The uploaded file does not have the correct size. |
| checksum_mismatch | The backup file has damage. Its SHA-256 is not correct. |
| restart_failed | {n} containers did not start again. |
| busy | Another backup or restore of this volume runs now. |
| timeout | The backup did not end in 12 hours. |
| permission_denied | The server refused the access. |
| rollback_failed | CtrlOps could not put the current data back. |
| cancelled | The user cancelled the backup. |
| interrupted | The server stopped the backup before the end. |
| point_missing | The backup file is not in the destination now. |
| manifest_missing | The backup has no manifest. CtrlOps cannot restore it. |
| crontab_conflict | Another program changed the crontab at the same time. Try again. |
| docker_unavailable | Docker does not run on this server. |
| needs_thaw | The backup is in a cold storage class. Thaw it in your S3 console first. |
| sudo_rejected / sudo_not_sudoer / sudo_needs_password / other | (no specific text) |

`{x}` placeholders are filled from vars (e.g. destination name). Failure notices carry a copyable **report** (plain text):
```
CtrlOps — Backup tab report

<title>
Likely cause  <text>

Server      <name or host>
Step        <step label: Save the backup | Run the backup | Test the destination | Read the backups | Read the restore points | Restore the backup | Install rclone | Update the old jobs>
Kind        <kind>
Run         <runId>
Exit code   <n>
Took        <s.s>s

Output (last lines)
<last 30 non-empty lines of output>

App <version> · <userAgent> · <ISO now>
```
(Missing rows omitted; keys padded to 10.) A thrown JS error maps to kind `timeout` if the message matches `/timed? ?out/i`, else `other`.

### 3.9 UI — Backup tab (per server, sidebar item "Backup", key "7")

Initial load (before the first read completes): skeleton (two stat cards + list placeholders). The tab reads when the connection is `connected`, again when the tab becomes active after being hidden ("read on return"), and **every 30 s while any job has a live `current`** (and the tab is active).

Top to bottom:
1. **Notices** (stacked banners):
   * action failure (e.g. orphan removal failed) — error with report.
   * read failure while a previous read exists — error + *Retry*.
   * cron missing (warn) + **Install cron** (primary) / cron stopped (warn) + **Start cron**; cron action failure (error + report).
   * rclone missing/too old (warn) + **Install rclone** (opens consent dialog).
   * (docker) system root unreadable: "CtrlOps cannot read the Docker backups of this server as this user." (info)
2. (CtrlOps legacy-migration banner — skip in Rigs.)
3. **Stats cards** (4): Total "Jobs", Active "Running", Completed "Success", Errors "Failed". Counted over non-orphan rows: running = row.running; success = !running && effective last status = success; failed = !running && status ∈ {failed, partial, interrupted}; effective status = `lastRealStatus` when last status is `skipped`.
4. **Header**: title "Backup Configuration" with info popover ("Backup Management": "Automate and manage your file and folder backups. Schedule routine backups, review historical backup sizes and durations, and download or restore your data securely."). Buttons: **Refresh** (spinner while refreshing), **Restore from a destination…** (disabled until a read exists and the vault is available), **Create Job** (primary; subject to plan limit `backup.jobs` in CtrlOps — ignore in Rigs).
5. **Job list** (table): columns **Job Name**, **Destination**, **Status**, **Last run**, **Actions**.
   * Empty state: "No backup jobs yet." / "Create a job to make backups of a folder of this server to S3." + *Create Job*.
   * Read failed with no data: error block with report + *Retry*.
   * Row order: files jobs (own root, sorted by name), [legacy rows], docker jobs (only if user is sudo; sorted), orphan crontab rows.
   * **Job Name** cell: name; sub "`<source path> → S3`"; tags: "Docker" (docker rows), "Made on another device" (files job whose destination id is not in the local destination store — the user cannot edit/run it with keys until they add the destination on this device: notice "Another device made this backup. Add the keys of {dest} on this device to change it."), "Orphan schedule".
   * **Destination** cell: "`<dest name> (<provider label>)`" (or "S3" / "This server"); sub `bucket/path`.
   * **Status** cell: health **dot** + status text + sub-line.
     - Dot state (`n8`): `off` if job disabled ("Off"); `failed` if effective last status ∈ {failed, partial, interrupted} ("The last backup failed {ago}."); `late` if `lateAfter>0` and `serverNow − (lastSuccessAt ?? createdAt) > lateAfter·1000` ("No good backup since {ago}. The backup is late."); `ok` if there is a lastSuccessAt or status success ("Last backup {ago}."); else `never` ("No backup yet."). `ago`: "now" (<60 s), "N min ago", "N h ago", "N d ago".
     - Status text: running → "Runs now" (busy tone); no runs → "No runs yet."; else outcome text with tone ok/warn/fail/muted.
     - Sub-line: next run "Next run 05 Jan 03:00 (CET, server time)" computed from cron in server timezone, or "Manual" if disabled; if schedule missing → tag "Schedule missing" + **Repair** button.
   * **Last run** cell: time (local), tooltip "<time> (<tz>, server time)", size (human bytes), duration ("N s", "N min", "N.N h").
   * **Actions** (files rows): circle buttons **Run Backup** (primary; spinner while running), **Edit**, **Delete** (danger). All three disabled with tooltip "A backup of {name} runs now." / "A restore of {name} runs now." while running/restoring. Docker rows: text button "Open in Docker" (tooltip "Change this backup in the Docker tab."). Orphan rows: "Remove" (danger, tooltip "The crontab has a backup schedule, but the backup is not on the server.").
   * **Expandable details** (files rows; expanding loads runs + points, each cached 30 s; Run now / Edit / Delete-point invalidate the cache):
     - notices: job action failure (error + report), point-delete failure, "The schedule of this backup is not in the crontab." + Repair, other-device info, "Old backups stay: these keys cannot delete files." (canDelete=false), "Some files changed during the backup." (last run warning files_changed), "Some backups have a time in the future. CtrlOps does not remove them. Check the clock of the server." (future_archives).
     - **Last run** block with dot, outcome, size, duration, "Show details" (only for failed/partial/interrupted or runs with warnings) and **Cancel** (only while running and cancelable).
     - **Runs** list (≤20): time, outcome, size, duration, trigger ("cron"/"manual"), "Show details" link for failed/warned runs.
     - **Restore points** table: columns Time / Size / Where / Prefix; row kind labels ("Not complete. CtrlOps cannot restore it.", "Upload runs now", "Before restore", "Folder copy (older format)"); actions **Restore…**, **Delete** (Delete disabled with "The keys cannot delete files." when canDelete=false; Restore disabled with "A restore of X runs now." while restoring). Pager "Restore points". Empty: "No backups of {name} yet." + **Start backup** button. Read failure: "CtrlOps could not read the restore points." + report.
6. **Run details modal** ("Show details"): title = job name; notice (warn for success/partial, error otherwise) titled "Last run: <time> · <outcome>", text = cause (or "Some files changed during the backup."), copy-report, **Retry** (re-runs, only if not running); body: last 200 log lines in a monospace pre (green on black), spinner while loading; log-read failure notice. Close: ✕/Esc.
7. **Create / Edit job modal** (800 px, not mask-closable, body scroll): title "Create Backup Job" / "Edit Backup Job"; footer **Cancel**, **Create**/**Update** (spinner while saving; closing disabled while saving). Sections:
   * notices (rev conflict: "This backup changed on the server. Read it again." + **Read again** → closes modal and re-reads; save failure: "The backup was not saved." + report; destination test failure: "The test of the destination failed." + report).
   * **Basic Information**: Job Name (max 80, placeholder `my-backup-job`; errors "Please enter job name" / "Use 1 to 80 characters." / "Job name must be unique"); Destination Type (disabled select, "S3-Compatible Storage"); Source Path (max 4096, placeholder `/path/to/source/directory`; errors "Please enter source path", "Use an absolute path that starts with /.", "Path cannot contain line breaks or control characters.", "CtrlOps cannot make a backup of {path}." for refused paths). Refused: `/`, `/proc`, `/sys`, `/dev`, `/run`, `/boot`, `/var/lib/docker`, `/run/docker.sock` (and children), `..` segments, the backup roots (`/var/lib/ctrlops/backups…`, `*/.local/share/ctrlops/backups…`). Paths are normalized (`//`→`/`, trailing `/` removed, `/var/run`→`/run`).
   * **Schedule Configuration**: warning "Cron is not on this server…" when cron missing. Radio **Schedule Type**: "Manual - Run backups manually only" | "Interval - Set up recurring backups" | "Custom - Advanced cron expression". Interval: **Interval Type** (Daily/Weekly/Monthly/Yearly), **Time** (HH:mm picker, required "Please select time"), **Day of Week** (Sunday..Saturday, weekly), **Day of Month** (1-31, monthly), **Month** + **Date** (yearly; date list limited to days in month, Feb=29). Custom: five inputs Minute/Hour/Day/Month/Weekday (max 40 chars each, tooltips "Minute (0-59) or * for every minute" etc.) + **Preview** (code) + info box "Cron Expression Help" with examples `0 2 * * *` Daily at 2:00 AM, `0 9 * * 1` Every Monday at 9:00 AM, `0 0 1 * *` Monthly on 1st at midnight, `0 12 * * 0` Every Sunday at noon. **Schedule Summary** alert (success / warning if notes / error if invalid): human description, "Cron: `<expr>`", "Next run <date> <time> (<tz>, server time)", notes: "A backup every minute uses much disk space and network." (`* * * * *`), "This schedule does not run." (no next run), "Months with less than N days have no run." (monthly day ≥29). Invalid → "Use five fields with numbers, for example 0 3 * * *."
     Form ⇄ cron: interval → `"<m> <h> * * *"` daily, `"<m> <h> * * <wd>"` weekly, `"<m> <h> <dom> * *"` monthly, `"<m> <h> <min(date,daysIn(month))> <month> *"` yearly; custom → five fields joined (empty → `*`). Loading an existing job reverses this (numeric fields only; otherwise custom). Preset = the matching preset key (`day` for `0 3 * * *`, etc.) else `custom`. Defaults: manual, daily, 03:00, Sunday, day 1, January 1, custom `0 3 * * *`, keep 7.
   * **Destination Configuration** (destination picker, see 3.9.1). Notices: vault unavailable, other-device, "Pick or create an S3 destination" (required), picker test failure.
   * **Advanced Options**: **Keep last backups** (InputNumber 1-1000, placeholder 7; error "Use a whole number from 1 to 1000."); note "Old backups stay: these keys cannot delete files." if the destination can't delete.
   Submit flow (`P2.submit`): validate form → build draft → engine validation → **test destination** (§3.7.16; on failure stop with error notice) → if `canDelete` differs from the record, update the stored destination → build job (`GQ`, keep `folder`/`archiveBase` of an existing job) → run save script with the rclone config as secret → on `rev`/`gone` show conflict notice → on success: mark destination `usedBy` (serverId=connection id, jobId), unmark the old destination if changed, re-read, toast "Backup job created successfully!" / "Backup job updated successfully!", close.

#### 3.9.1 Destination picker + inline destination form
* Searchable combobox (placeholder "search destinations…"), list items "`<name> (<provider label>)`", loading "Loading destinations…", empty "No destinations on this device.", no match "Nothing matches “q”" + "Clear search"; footer "+ Add destination" (uses the typed text as the new name and bucket; if empty → toast "Type a destination name first"). Per-item menu "Destination actions": **Edit**, **Delete**. **Test** button next to the picker (states Test / Testing… / Connection OK / Connection failed; success toast "Connection OK · {name}"). Disabled when vault unavailable or saving.
* If the job's destination id is unknown locally it is still listed (from the job snapshot) so editing keeps it ("other device").
* Inline form (Add/Edit): **Name** (placeholder `offsite-backups`), **Provider** (select, placeholder "select a provider"), **Access key ID** (`AKIA…`), **Secret key** (password field, show/hide "Show the secret key"/"Hide the secret key"; on edit left empty = keep the stored secret), **Use IAM Role** checkbox (hint "The server gets the keys from its IAM role."; hides keys), **Bucket name** (`woofer-backups`), **Folder** (optional, `backups`), **Region** (`eu-central-1`), **Endpoint** (required for MinIO/R2/Other; `https://s3.eu-central-1.amazonaws.com`), **Additional flags** (optional, `--storage-class STANDARD_IA`). Buttons **Test connection** (Testing… → "connected"/"failed" + kind text), **Save** (validates → tests → saves with `canDelete` from the test; toast "Destination {name} added."), **Cancel**.
* Delete destination confirm: "Delete the destination {name}?"; refused with "N backups use this destination." when in use.

#### 3.9.2 Delete job dialog
Title "Delete the backup of {name}?", description = source → S3. Checkbox "Also delete the {N} backups in {dest}" (N = points with manifest, "…" while loading; disabled if destination can't delete ("The keys cannot delete files.") or points not loaded). When checked: typed confirmation "Type {name} to delete the backups." (case-insensitive trimmed match) required. Confirm **Delete** (danger, spinner), **Cancel**. `busy` → inline refusal "A backup or a restore of {name} runs now. Try again when it ends." Other failures → close dialog, show error notice on the row (expanded). Success: unmark destination usage, re-read, toast "Backup job deleted successfully!", and if `failed>0` toast warning "N backups were not deleted."

#### 3.9.3 Restore dialog (from a job's points or from a browsed destination)
Title "Restore {name}", description "<time> · <size>". Mode radio: **Restore to a new folder** (default) | **Restore to the source folder**. While precheck runs: "CtrlOps reads the backup." (confirm disabled).
* new folder: input "New folder", default `<sourcePath>-restored-<YYYYMMDD-HHMM of the point (UTC)>` (source path from the job or from the manifest), placeholder `<source>-restored` or `/`.
* source folder: info note "CtrlOps replaces the files that have the same name. The other files stay." + the path; typed confirmation "Type {name} to restore." required; dialog in danger tone; confirm disabled if the source path is unknown.
* refusal/failure banners from precheck (§3.7.11). Client-side path check before launch: source folder uses the risky check (`/etc`, `/root` also refused); new folder uses the refused check.
* Notice when browsing another server's backups: "These backups are from the server {sf}."
* **Restore** → precheck again → (browse: write config §3.7.16) → launch restore via job runner. Busy → refusal "A backup of X runs now."/"A restore of X runs now.". Started → dialog closes and **Restore progress modal** opens: title "Restore {name}", step list (Get the backup / Check the backup / Restore the backup), **Cancel** while cancelable, info "Runs now" after 30 min, result: ok "CtrlOps restored {name} from the backup of {time}.", info "You cancelled the restore. Nothing changed.", error "The restore failed." + cause + report. Closing while running hides it; when the hidden restore ends a toast reports done/failed.

#### 3.9.4 Restore from a destination dialog
"Restore from a destination", four stacked levels each with a searchable list (placeholder "Search", "Change" link to go back): **Destination** (local destinations: "<name>" sub "<provider label> · bucket/path"; empty "No destinations on this device.") → **Server** (server folders found in the bucket; the current server marked "This server") → **Volume or folder** (files folders: sub "files"; volume/bind only when sudo, sub "volume · Open in Docker" which closes and opens Docker) → **Restore point** (points table, browse mode). Empty: "This destination has no CtrlOps backups."; failure "CtrlOps could not read the destination." + report. Picking a point opens the restore dialog with `{browse:{record, serverFolder, folder, name}}`; every browse script gets the rclone config as secret.

#### 3.9.5 Install rclone consent dialog
Title "Install rclone", text "CtrlOps installs rclone 1.75.2 in /usr/local/bin. CtrlOps checks the SHA-256 of the file first." (fallback text "CtrlOps cannot get rclone 1.75.2. Install rclone {pkgVersion} from the package manager?"), collapsible "Show commands"/"Hide commands", **Install** (spinner), **Cancel**. Access resolution: role root → `plain`; sudo with NOPASSWD → `sudoNoPassword`; else known password (cached accepted → connection.sudoPassword → connection.password → `invoke("get_session_sudo_password", {sessionId})`) → `sudoPassword`; none → warning "Run these commands on the server as root, then click Refresh." and commands expanded (no password prompt is shown in this tab). Sudo failure → password marked rejected. Download failure with a package manager available → switch to fallback mode. `old_version` → "This server has rclone X. CtrlOps needs rclone 1.60.0 or later." Success → toast "Rclone installed successfully!", close, re-read.

### 3.10 Flows summary (who calls what)

| # | Action | Script | Access | Timeout | Secrets |
|---|---|---|---|---|---|
| 1 | Open tab / Refresh / poll | rclone check + read (§3.7.17, §3.7.1) | plain | 20 s / 30 s | – |
| 2 | Create/Edit | test (§3.7.16) then save (§3.7.2) | plain | 45 s / 90 s | rclone conf |
| 3 | Run Backup | job-runner launch with `iee` body → follow loop | plain | 30 s / 20 s per poll | – |
| 4 | Cancel run | `oee` | plain | 20 s | – |
| 5 | Expand row | runs (§3.7.8) + points (§3.7.9) | plain | 30 s / 60 s | – |
| 6 | Show details | log tail (§3.7.8) | plain | 30 s | – |
| 7 | Delete job | `wee` | plain | 10 min | – |
| 8 | Delete point | `vee` | plain | 60 s | – |
| 9 | Repair schedule | `mee` | plain | 90 s | – |
| 10 | Remove orphan | `gee` | plain | 90 s | – |
| 11 | Restore | precheck → [config] → job-runner launch with `Pw` body → follow | plain | 90 s / 30 s | conf only when browsing |
| 12 | Cancel restore | `uQ` | plain | 20 s | – |
| 13 | Restore from destination | browse (§3.7.10) ×2 → points (browse) | plain | 60 s | rclone conf |
| 14 | Install rclone | `OL` or `DL` | root/sudo | 10 min | – |
| 15 | Install/Start cron | cron agent `install`/`start` | `sudo -n` inside | 5 min / 2 min | – |
| 16 | Config sync (automatic) | `cB` | plain | 30 s | rclone conf |

Run-end handling (`onEnd`): toast success "Backup \"{name}\" completed successfully", partial (warning) "Backup \"{name}\": Done with a problem.", failed/interrupted (error) "{name}: The backup failed."; restore end toasts if the progress modal was hidden; then re-read and invalidate the job's cached runs/points. Launch refused (non-busy) → row notice "The backup failed." with cause + report and the row is expanded.

### 3.11 Background badge (outside the tab)
`J7`: when a server is connected, every **10 minutes** (skipped while the document is hidden) and when the user leaves the Backup tab, run the read script **without crontab** (`pB({withCrontab:false})`, label `backup-signs`, 30 s, plain, backup session). Count jobs whose health state is `failed` or `late` → sidebar badge on "Backup" with tooltip "1 backup failed or is late." / "N backups failed or are late.". It also performs config sync. Rigs: optional, cheap to keep.

### 3.12 Local persistence (desktop)
* Destinations: see §3.5 (encrypted). Rigs: Keychain + local DB.
* `localStorage["ctrlops.backup.jobs.<connectionId>.backup_tab"]` = `{ "bk:<jobId>" | "rs:<folder>": { remoteJobId:"<32hex>", kind:"backup"|"restore", jobId, folder, startedAt:<ms>, runAs:"plain", mode } }` — in-flight detached runs; on tab mount, every entry with a valid remoteJobId is re-attached (follow loop resumes from offset 0, read=plain). Removed when the follow ends (unless lost without `gone`).
* `localStorage["ctrlops.backup.runResults"]` = array (≤200) of remoteJobIds already reported (analytics dedupe only — not needed).
* No job list cache; the server is the source of truth.

### 3.13 Timing constants
Read 30 s (rclone check 20 s); auto-refresh every 30 s while a run is alive; runs/points cache 30 s; save 90 s; test 45 s (rclone timeout 20 s, `--contimeout 5s --timeout 15s --retries 1 --low-level-retries 1`); launch 30 s; follow poll every 2 s, call timeout 20 s, 5 failures → lost, "still running" after 30 min, cap 725 min; run hard timeout 12 h (`timeout 43200`, timeout classification at ≥43140 s); delete job 10 min; delete point 60 s; precheck 90 s; browse 60 s; rclone install 10 min; badge every 10 min; job runner sweeps finished job dirs older than 1440 min.

### 3.14 Sudo handling summary
* Backups, restores, reads, saves, deletes: **no sudo** — run as the SSH login user; crontab is the user's; backups can only read what the user can read (`permission_denied` otherwise).
* rclone install: root/sudo via the wrapper (`sudoNoPassword` or `sudoPassword` with the known password; no prompt in this tab; if no password known, show manual commands).
* cron install/start: `sudo -n` inside the cron agent (no password).
* Docker-volume backups (Docker tab) run as root (`runAs:"root"`) — out of scope here.

### 3.15 Rigs implementation notes / renaming
* Replace every `ctrlops`/`CtrlOps` token consistently: root dirs (`.local/share/rigs/backups`, `/var/lib/rigs/backups`, `.cache/rigs`), crontab tags (`# job_<id>` can stay, but use `# rigs-job_<id>` and `job_rigs-recover` if you want to avoid clashing with an existing CtrlOps install — then update every regex that parses them), config header `# rigs-rev:`, heredoc delimiter `CTRLOPS_JOB_BODY_END`, test object `.ctrlops-test`, docker label/helper names (`ctrlops-bk-`, `ctrlops-rs-`), placeholder `__CTRLOPS_SERVER_FOLDER__`, `/tmp/ctrlops-restore-check`, browse prefix. Keep the `BK=`/`JOB=`/`FOLLOW=`/`CANCEL=`/`BKRESULT`/`BKINFO`/`==> STEP` protocols as is.
* Minimum viable subset: files jobs + S3 destinations; read, save, test, run now (+follow/cancel), runs, log, points, restore (new folder / source folder), delete job/point, repair, orphan removal, rclone check/install, cron notices. Skip: docker volume paths, legacy migration (`<storagePath>/backup/jobs.txt`), analytics, plan limits.
* Gaps observed: the "Download" restore-point action exists only for local archives and is not wired in the Backup tab; no backup-failure notifications through alert channels.



---

## 4. SSH Management

Source: `InstanceDetailsPage-BYSULllB.js`, per-server tab key `"8"`, label "SSH Management" (icon Shield), panel component `vE` (~line 36121). Internally it is called the "Access Control Manager" / "Registry". Supporting code: the access library in `index-BDQPkqe3.js` (lines ~172-1600: key parsing, authorized_keys read/write, session kill, server scan, local cache), the add-user flow in `InstanceDetailsPage` (~10290-12100), and helpers in `index-CdPzdaog.js` (sudo preamble ~32559, sshd policy and account-status parsers ~53918-54120).

### 4.0 Scope: what this section does and does not do

What it does:
- It shows a registry of SSH public keys, built by reading `~/.ssh/authorized_keys` for every login-capable Linux account. Each row is one unique key. The row lists the accounts that hold the key.
- **Add User**: create a Linux account with a role (restricted, standard or sudo) and install a public key in it. **Add Key**: add a key to an account that already exists. The public key can be pasted, uploaded as a `.pub` file, or generated locally as a keypair.
- Key options: `no-port-forwarding`, `no-agent-forwarding`, `no-X11-forwarding`, and `expiry-time="YYYYMMDDHHMMSS"`. The expiry uses OpenSSH's own option. There is no cron job.
- **Edit access**: choose which accounts hold a key.
- **Revoke a key** on one account or on all accounts. Revoking also kills live sshd sessions that authenticated with that key.
- **Remove all SSH access** for an account: empty its authorized_keys and kill its sessions.
- **Delete a Linux account**: either keep the home directory, or wipe it with an optional tar.gz backup to `/root` first.
- **Repair `~/.ssh` ownership**: this runs automatically.
- **Unlock immutable account files** (`chattr -a -i`): offered as an "Unlock & retry" auto-fix.

What it does NOT do. There is no code for any of these in this section:
- no sshd_config editing (sshd_config is only *read* through `sshd -T`, to compute "login blocked" reasons)
- no fail2ban (fail2ban appears only as a log source in the Logs tab)
- no list of active sessions (who/w/loginctl)
- no password management
- no server-side "registry" file. The registry is computed live on every load and cached locally in IndexedDB.

Role gating:
- If the *login's* role is `restricted`, the app shows only the Logs tab (`"9"`). The SSH Management tab is hidden.
- Plan gating exists and can be ignored in Rigs. The free plan shows only 2 key rows (`sshManagement.users` → `{visible: 2}`, extra rows rendered as "locked" with an upgrade link), and Add User is disabled (`sshManagement.addUser` → `{enabled: false}`). Rigs should drop all of this.

---

### 4.1 Tauri invoke commands used

| Command | Args | Returns / notes |
|---|---|---|
| `ssh_execute_command` | `{ sessionId, command }` | A string, or `{ stdout \| output, stderr }`. Normalise as `typeof r === "string" ? r : (r.output \|\| r.stdout \|\| "")`. Some call sites append `stderr`. |
| `ssh_execute_command_with_stdin` | `{ sessionId, command, stdin }` | Same as above. Used whenever a sudo password is piped (see 4.2). |
| `ssh_connect` | `{ sessionId, config }` | Opens a dedicated SSH connection. `config = { host: conn.ipAddress \|\| conn.host, username, port: parseInt(port) \|\| 22, privateKey: conn.pemKeyPath \|\| conn.path \|\| null, keyPassword, password: <sudo/connect pw> \|\| conn.password \|\| null, proxyCommand \|\| null }`. Result `{ success?, error?, errorType?, errorKind? }`. A truthy `error` means failure. |
| `ssh_disconnect` | `{ sessionId }` | Always called in `finally` for dedicated connections. Errors are ignored. |
| `get_session_sudo_password` | `{ sessionId }` | Returns the sudo password the main session already knows, or null. It can throw; treat a throw as null. |
| `sftp_get_session_auth_info` | `{ sessionId }` | `{ auth_method: "password"\|"agent"\|"key_file"\|"fallback_key"\|"unknown", public_key?: "<ssh-... line>" }`. Polled up to 4 times, 1200 ms apart, until `auth_method` is truthy. |
| `generate_ssh_keypair` | `{ keyType: "ed25519" \| "rsa", comment: <username> }` | `{ success, publicKey, privateKey, fingerprint, error? }`. Generated **locally** by the Rust side, not on the server. `"rsa"` means RSA 4096. |
| `export_data_to_file` | `{ path, data }` | Writes a local file. Used for "Download .pub" and "Save private key". |
| `plugin:dialog\|save` | `{ options: { title, defaultPath } }` | Native save panel. Titles are "Download public key" (default `<sanitised-name>.pub`) and "Save private key" (default `<username>_<keyType>.pem`). |

Sessions:
- **Main session** (`sessionId` from the instance context): used for the scan, the account list, `date +%z`, create-user, add-key, remove-all-SSH, and delete-user. The latter call these via `reuseSessionId`.
- **Dedicated connections** are opened with `ssh_connect` for:
  - revoke: `mutator-<connId>-<Date.now()>`
  - edit access: `mutator-<connId>-<Date.now()>`
  - `.ssh` ownership repair: `mutator-<connId>-<Date.now()>`
  - unlock: `unlock-db-<connId>-<Date.now()>`
  - scan fallback: `access-worker-<connId>`. This is used only when the borrowed main session is dead, detected by the error regex `/session .*not found|not connected|no active main connection/i`.
  - create, delete and remove-all fallback: `create-user-…`, `delete-user-…`. Used only when no reuse session is available.

  The password field of these connections is: the typed sudo password, else `conn.password`, else `get_session_sudo_password`.

`ssh_execute_private_command_with_stdin` (`{sessionId, command, stdin, timeoutMs, outputFilter?}`) is NOT used by SSH Management. It belongs to the backup and cron code.

---

### 4.2 Sudo handling (shared pattern, used by every command below)

Helper `Ta(useSudo, sudoPassword)` (in `index-BDQPkqe3.js`) returns `{prefix, preamble, stdin}`:

| useSudo | sudoPassword | prefix | preamble | stdin | invoke |
|---|---|---|---|---|---|
| false | any | `""` | `""` | null | `ssh_execute_command` |
| true | null | `"sudo -n "` | `""` | null | `ssh_execute_command` |
| true | set | `"sudo "` | see below | `password + "\n"` | `ssh_execute_command_with_stdin` |

The preamble is prepended to the command and is followed by a newline:
```sh
IFS= read -r __AUDIT_PW
sudo() { printf '%s\n' "$__AUDIT_PW" | command sudo -S -p '' "$@"; }
```
The password is never placed in the command text. It is read from stdin into a shell variable, and a `sudo` shell function pipes it to `sudo -S` with an empty prompt. Literal `command sudo -n …` bypasses the function.

`useSudo` is decided per target account. It is `targetUsername !== loginUsername`: your own files are touched without sudo, and other users' files need sudo. Exceptions:
- Session-kill uses `useSudo = loginUser !== "root"`.
- Delete-user, create-user and unlock use `useSudo = loginUser !== "root"`.

Retry rule (read and write of authorized_keys): if a non-sudo attempt fails with `PERMISSION_DENIED`, `SUDO_REQUIRED` or `WRITE_FAILED`, and a sudo password is known, retry once with `useSudo = true`. This covers a root-owned file in the user's own home.

Where the sudo password comes from, in order:
1. the password typed into the panel's "Sudo Password Required" banner (in memory only)
2. `connection.password` (the saved login password)
3. `invoke("get_session_sudo_password", {sessionId})`

The add-user flow uses `connection.sudoPassword || connection.password || get_session_sudo_password`.

Reusable UI from `useSudoPassword-Cx790_OL.js`, also used by other tabs:
- A warning block plus an `Input.Password` with placeholder "Sudo password". It shows an error state and alternate text when rejected. Enter submits.
- The `useSudoPassword` hook has `resolveKnown()`, which returns the cached password, `conn.sudoPassword`, `conn.password`, or `get_session_sudo_password`, and the methods `accept(pw)`, `reject()` (clears the cached password and sets `rejected=true`) and `reset()`.
- An expandable "Show commands" / "Hide commands" `<pre>` block that displays the script about to run.

---

### 4.3 Exit-status protocol used by the row commands

Most mutation commands end with `echo "__RESULT__:$RC"`. The output parser `xV`:
1. Concatenates all output.
2. Strips ANSI (`/\x1b\[[0-9;?]*[a-zA-Z]/g`, `/\x1b\][^\x07]*\x07/g`, `/\x1b[()][AB012]/g`, `/\x1b[ABCDHIJM]/g`) and `\r`.
3. Matches `/(?:__RESULT__|CMD_EXIT):\s*(\d+)/i`. Code 0 means success, anything else means failure.

If there is no match, neither callback fires and the caller's timeout rejects.

---

### 4.4 Public-key parsing (client side)

Recognised types (`Pc`): `ssh-rsa`, `ssh-ed25519`, `ecdsa-sha2-nistp256`, `ecdsa-sha2-nistp384`, `ecdsa-sha2-nistp521`, `sk-ssh-ed25519`, `sk-ecdsa-sha2-nistp256`.

`parseKeyLine(line)` (`Ra`):
1. Trim the line.
2. Return null if it is empty, starts with `#`, matches `/\[?root@.*[#$\]]/` (a shell prompt), or contains `__RESULT__` or `KEYDATA`.
3. Split on whitespace and find the first token equal to a known type. The tokens before it are joined with a space and become `options`.
4. `data` is the next token. It must be at least 50 chars, otherwise return null.
5. `comment` is the rest. It is truncated at any later key-type token, because one line can hold concatenated keys.
6. Return `{type, data, name: comment, raw: [options,type,data,comment].filter(Boolean).join(" "), options}`.

`parseAllKeysOnLine` (`zd`) loops `Ra` across a line to extract several glued keys.

`validatePublicKey` (`T0`) returns `{valid}` or `{valid:false, error}`:
- `"Empty"`
- `"Private key"`, if it matches `/-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----/`
- `"Multiple keys"`, if the text contains a newline
- `"Invalid format"`, if it does not start with a known type
- `"Invalid data"`, if the second token is shorter than 50 chars

UI messages for each error:
- Valid: "Valid public key"
- Private key: "That's a PRIVATE key - never share it. Use the matching .pub (public) key instead."
- Multiple keys: "This has more than one line. Add one key at a time - paste just the single .pub line."
- Invalid format: "That doesn't look like a valid public key."
- Anything else: "Invalid key: <error>."

Other helpers:
- **Replace comment** (`v3`): `[options, type, data, newComment].filter(Boolean).join(" ")`.
- **Fingerprint id** (`cu`): `"fp:" + hex(SHA-256(UTF-8 bytes of the base64 data string))`. It hashes the base64 *text*, not the decoded blob. It is not the OpenSSH fingerprint and is only used as a stable id.
- **Type label** (`x3`): ssh-rsa→RSA, ssh-ed25519→ED25519, ecdsa-sha2-nistp256→ECDSA-256, ecdsa-sha2-nistp384→ECDSA-384, ecdsa-sha2-nistp521→ECDSA-521, sk-ssh-ed25519→SK-ED25519, sk-ecdsa-sha2-nistp256→SK-ECDSA.
- **Type colour** (`y3`): ed25519→success (green), rsa→processing (blue), ecdsa→purple, sk-*→warning, otherwise default.
- **Short key** (`S3`): `data.length < 20 ? data : data.slice(0,10) + "..." + data.slice(-8)`.
- **Identity from comment** (`ore`):
  - If the comment contains `\S+@\S+`: `{name: comment.split("@")[0], email: match}`.
  - Otherwise: `{name: comment, email: null}`.
  - Empty comment: `{name:"Unknown", email:null}`.
- **Option merge** (`Wd`): split options on commas, ignoring commas inside double quotes. Key each option by its lowercase name before `=`. Later values win. Return them in insertion order.

---

### 4.5 Loading the registry (the server scan)

When it runs:
- **On mount**: first an instant load from the local cache (4.12). Then `performLoad()` runs once, but only when `userDetails` exists. Otherwise loading is set to false.
- **On Reload**: the Reload button runs it again.
- **On the "Authenticate" button**: it runs again with the typed password.
- **On the window event `ctrlops-session-restored`**: it runs again if `detail.sessionId` is absent or equal to this session.

It is guarded against concurrent runs by a "shell busy" ref.

Steps in `performLoad(typedPw?)`:
1. `pw = typedPw || conn.password || await get_session_sudo_password(sessionId)`. If the password came from the session, keep it as the panel's sudo password.
2. Run the scan script on the main session. If `pw` is set:
   - prepend the preamble from 4.2
   - use `S = "sudo "`
   - call `ssh_execute_command_with_stdin` with `stdin = pw + "\n"`

   Otherwise use `S = "sudo -n "` and call `ssh_execute_command`. If the main session is dead, retry on a dedicated `access-worker-<id>` connection.
3. Parse the output (4.5.2) and set `users`.
4. Set `canWrite = result.canManageOthers ?? result.canElevate` and `selfSshForeignOwned`.
5. Compute the load error. `G` is the row for the login user, `isRoot` means the login username is `root`, and `pwAuth` means the connection's auth type is `"password"` (see 4.8). Apply the first rule that matches:

   | Condition (all must hold) | loadError |
   |---|---|
   | `!canElevate`, `!isRoot`, `selfKeysUnreadable` | `"OWN_KEYS_NEED_ROOT"` |
   | `!canElevate`, `!isRoot`, `G.canSudo`, no typed password, `!pwAuth` | `"SUDO_PASSWORD_REQUIRED"` |
   | `!canElevate`, `!isRoot`, `G.canSudo`, a typed password, `!pwAuth` | `"SUDO_PASSWORD_REJECTED"` |

6. Write the result to the local cache (4.12).
7. In the background, poll `sftp_get_session_auth_info` (4 attempts, 1.2 s apart). Set `authMethod`, and set `activePublicKeyData = parseKeyLine(public_key).data`. That value is the base64 blob of the key holding the current session.
8. If the result has `error`, show `loadError = error` with `loadErrorKind = errorKind` and empty the users. If the whole call throws, show `loadError = message || "Couldn't read the registry"` with kind `"error"`, and toast "Failed to load users for server".

**Automatic `.ssh` ownership repair.** This runs once per mount, when `selfSshForeignOwned && sudoPassword`:
- Open a dedicated `mutator-` connection and run the repair script (4.6.4) for `homeDir` and `targetUser`.
- On success, toast "Repaired <user>'s ~/.ssh ownership - reloading keys…".
- Always reload afterwards.

#### 4.5.1 Scan script (verbatim, after JS unescaping)

`{S}` is `sudo ` or `sudo -n `. `{E}` is the following, with the `{S}` prefix:
```sh
{S}sh -c 'echo @@SHADOW@@; cat /etc/shadow 2>/dev/null; echo @@SUDOERS@@; cat /etc/sudoers /etc/sudoers.d/* 2>/dev/null; echo @@AKS@@; getent passwd | while IFS=: read u p x g c home s; do if [ -f "$home/.ssh/authorized_keys" ]; then echo "@@H@@$home"; cat "$home/.ssh/authorized_keys" 2>/dev/null; fi; done'
```
The full script, trimmed and followed by `\n`, with the sudo preamble prepended when a password is used:
```sh
echo "SCAN_START"
if [ "$(id -u)" = "0" ]; then echo "===ELEV|root==="
elif command sudo -n true 2>/dev/null; then echo "===ELEV|sudo==="
elif {S}true 2>/dev/null; then echo "===ELEV|sudo==="
else echo "===ELEV|none==="; fi
echo "===SSHDCFG_START==="
({S}sshd -T 2>/dev/null || sshd -T 2>/dev/null) | grep -iE '^(permitrootlogin|allowusers|denyusers|allowgroups|denygroups) ' || true
echo "===SSHDCFG_END==="
SENS=$({E} 2>/dev/null)
# Always read the LOGIN user's own authorized_keys unprivileged and append it in the
# same @@H@@ format. A non-root login with no passwordless sudo can't run the elevated
# bulk above (SENS comes back empty), but it can always read its OWN keys — so this is
# what lets a limited login still see its real access instead of an empty matrix. The
# per-user parser dedupes by fingerprint, so a duplicate when the bulk DID succeed is harmless.
SELF=$(if [ -f "$HOME/.ssh/authorized_keys" ]; then echo "@@H@@$HOME"; cat "$HOME/.ssh/authorized_keys" 2>/dev/null; fi)
SENS=$(printf '%s\n%s\n' "$SENS" "$SELF")
SHADOW=$(printf '%s\n' "$SENS" | awk '/^@@SHADOW@@/{f=1;next} /^@@SUDOERS@@/{f=0} /^@@AKS@@/{f=0} f')
SUDOERS=$(printf '%s\n' "$SENS" | awk '/^@@SUDOERS@@/{f=1;next} /^@@AKS@@/{f=0} f')
if [ -n "$SHADOW" ]; then echo "===ELEVREAD|ok==="; else echo "===ELEVREAD|empty==="; fi
GRP=$(getent group 2>/dev/null)
getent passwd | awk -F: '($3==0||$3>=1000) && $3!=65534 && $7!~/(nologin|false|sync|halt|shutdown)$/ {print $1":"$3":"$6":"$7}' | while IFS=: read -r user uid dir shell; do
  has_sudo="false"
  if [ "$uid" -eq 0 ]; then
    has_sudo="true"
  elif printf '%s\n' "$GRP" | awk -F: '$1=="sudo"||$1=="wheel"||$1=="admin"{print $4}' | tr ',' '\n' | grep -qx "$user"; then
    has_sudo="true"
  elif printf '%s\n' "$SUDOERS" | grep -Eq "^[[:space:]]*$user[[:space:]]"; then
    has_sudo="true"
  fi
  last_login=$(lastlog -u "$user" 2>/dev/null | tail -1 | grep -v 'Never logged in' | awk '{print $4, $5, $6}' | sed 's/ /_/g')
  acct="active"
  shadow_line=$(printf '%s\n' "$SHADOW" | awk -F: -v u="$user" '$1==u{print; exit}')
  pwhash=$(printf '%s' "$shadow_line" | cut -d: -f2)
  case "$pwhash" in "!"*) acct="locked";; esac
  expdays=$(printf '%s' "$shadow_line" | cut -d: -f8)
  if [ -n "$expdays" ] && [ "$expdays" -gt 0 ] 2>/dev/null; then acct="${acct}::expdays=$expdays"; fi
  # The CtrlOps "Restricted / Log only" signature: a member of BOTH adm AND systemd-journal (set
  # by usermod -aG at create time). These accounts keep a bash shell, so a shell-only check reads
  # them as STANDARD — check the groups so the registry shows the role they were actually granted.
  logonly=false
  if printf '%s\n' "$GRP" | awk -F: '$1=="adm"{print $4}' | tr ',' '\n' | grep -qx "$user" && printf '%s\n' "$GRP" | awk -F: '$1=="systemd-journal"{print $4}' | tr ',' '\n' | grep -qx "$user"; then logonly=true; fi
  echo "===USER|$user|$uid|$has_sudo|$last_login|$dir|$shell|$acct|$logonly==="
  printf '%s\n' "$SENS" | awk -v h="@@H@@$dir" '$0==h{f=1;next} /^@@H@@/{f=0} /^@@/{f=0} f'
  echo "===ENDUSER==="
done
echo "===SELFDIAG_START==="
echo "login=$(id -un 2>/dev/null) home=$HOME"
ls -ld "$HOME/.ssh" "$HOME/.ssh/authorized_keys" 2>&1
if [ -r "$HOME/.ssh/authorized_keys" ]; then echo "own_ak=readable"; elif [ -e "$HOME/.ssh/authorized_keys" ]; then echo "own_ak=UNREADABLE"; else echo "own_ak=ABSENT"; fi
echo "===SELFDIAG_END==="
SSH_OWNER=$(stat -c '%U' "$HOME/.ssh" 2>/dev/null); [ -z "$SSH_OWNER" ] && SSH_OWNER=$(ls -ld "$HOME/.ssh" 2>/dev/null | awk 'NR==1{print $3}')
if [ -e "$HOME/.ssh" ] && [ -n "$SSH_OWNER" ] && [ "$SSH_OWNER" != "$(id -un 2>/dev/null)" ]; then echo "===SELFSSH|foreign==="; fi
echo "SCAN_END"
```

#### 4.5.2 Scan output parsing (`U0`)

First strip ANSI escapes (`/\u001b\[[0-9;]*m/g`) and `\r`. Take the text between the last `SCAN_START` and the last `SCAN_END`. If either marker is missing, the user list is empty. Split into lines, trim each, skip blanks, and process them in order:

| Line | Action |
|---|---|
| `===ELEV\|X===` | `elevMode = X` (`root` \| `sudo` \| `none`) |
| `===ELEVREAD\|ok===` / `\|empty===` | `elevReadOk = includes("\|ok")` |
| `===SSHDCFG_START===` … `===SSHDCFG_END===` | Collect the lines between the markers as sshd -T lines. |
| `===SELFDIAG_START===` … `_END===` | Diagnostic lines, logged only. If any line contains `own_ak=UNREADABLE`, set `selfKeysUnreadable = true`. |
| `===SELFSSH\|foreign===` | `selfSshForeignOwned = true` |
| `===USER\|f0\|f1\|…\|f7===` | Start a user. Strip 8 chars at the front and 3 at the end, then split on `\|`. The fields are user, uid, has_sudo, last_login, dir, shell, acct, logonly. |
| `===ENDUSER===` | End the current user. |
| any other line, while inside a user, not starting with `#` | Parse it with `zd` (multi-key). For each key, compute `fp = cu(data)` and skip it if the user already has that fp. Otherwise push the key object (below). |

User object:
```
{ username, uid:int, isRoot: uid==0, canSudo: has_sudo=="true",
  displayRole, shell, lastLogin: last_login ? last_login.replace(/_/g," ") : null,
  homeDir: dir, keys: [] }
```
displayRole rules, in order:
1. If uid is 0: `"SUDO"`.
2. Else if the username is one of `ubuntu, ec2-user, admin, debian, centos, azureuser, opc`: `"STANDARD"`. This takes priority even if the account can sudo. That is the upstream behaviour, and Rigs may prefer to fix it.
3. Else if canSudo: `"SUDO"`.
4. Else if logonly is `"true"`, or the shell is `/bin/false` or `/usr/sbin/nologin`, or the shell contains `rbash`: `"RESTRICTED"`.
5. Otherwise: `"STANDARD"`.

Key object:
```
{ id: fp, fingerprint: fp, type, data, name: comment || "Unknown", raw,
  identity: ore(comment).name, email: ore(comment).email,
  source: `${homeDir}/.ssh/authorized_keys`, username, hasSudo: canSudo, lastLogin }
```

Post-processing:
- **sshd policy** (`are`): each collected line is lowercased and split at the first space into a directive and its values. The result is `{permitRootLogin: first value | null, allowUsers[], denyUsers[], allowGroups[], denyGroups[]}`.
- **Account status** (`lre` on `acct`):
  - `locked` = the status starts with `"locked"`.
  - If `::expdays=N` is present: `expires = ISO date (YYYY-MM-DD) of N*86400000 ms`, and `expired = that time < now`.
  - The format `::exp=<str>` is also accepted. Underscores become spaces, and the result is passed to `Date.parse`.
- **Login blocked** (`cre`), first match wins:
  1. Account expired: "Account expired".
  2. The user is in DenyUsers: "Blocked by sshd DenyUsers".
  3. The user is root and `permitRootLogin === "no"`: "Root login disabled (PermitRootLogin no)".
  4. `allowUsers` is non-empty, `allowGroups` is empty, and the user is not in AllowUsers: "Not in sshd AllowUsers".

  The `loginBlocked`, `blockReason`, `accountLocked` and `accountExpired` flags are copied onto every key of the user.
- **Result**:
  ```
  { serverId, serverName, tag, isKeyAuth, scanTimestamp: ISO, userCount, users,
    status: "connected", elevMode,
    canElevate: elevMode in (root,sudo), elevReadOk,
    canManageOthers: elevMode=="root" || (elevMode=="sudo" && elevReadOk),
    selfSshForeignOwned, selfKeysUnreadable,
    limited: !canManageOthers && login!="root",
    limitReason: limited ? "Couldn't elevate on this server (no passwordless sudo / no sudo password), so users other than the login account may be hidden." : null,
    sshdPolicy }
  ```

Connection or scan failure maps to `{status:"unreachable", errorKind, error, connected}` (`hre`):
- If already connected and the message matches `/timed out|timeout/`: `scan_timeout` / "Read timed out".
- Otherwise, if already connected: `scan_failed` / "Couldn't read keys".
- `errorType=="auth"` with `errorKind` `CodeRequired`: `auth_question` / "Verification code needed".
- `errorType=="auth"` with `errorKind` `PasswordChangeRequired`: `auth_question` / "Password change needed".
- `errorType=="keyFile"`: `key_file`, with the label chosen by errorKind:
  - PasswordRequired: "Key password needed"
  - WrongPassword: "Key password was wrong"
  - Unsupported: "Key format not supported"
  - NotFound: "Key file not found"
  - anything else: "Key file could not be used"
- `errorType=="auth"`, or the message matches `/authentication|auth failed|permission denied|\bdenied\b/i`: `auth` / "Sign-in failed".
- Network errors, by message:
  - timeout: `timeout` / "No response — may be offline"
  - refused: `refused` / "SSH not reachable"
  - host not found or unresolvable: `host` / "Host not found"
  - anything else: `network` / "Network error"
- `errorType=="protocol"`: `protocol` / "SSH config error".
- Anything else: `error` / "Couldn't scan".

#### 4.5.3 Derived table data

- **`keyRows` (`sE`)**: group all users' keys by `data`. Each row is `{...firstKeyObject, systemUsers: [userObj,…]}`. The row key is `data`.
- **Filter (`rE`)**:
  - If the user filter set is non-empty, keep rows where some `systemUsers.username` is in the set.
  - If the search text (trimmed, lowercased) is non-empty, match it as a substring of `[name, comment, type, data, fingerprint, ...usernames].join(" ")`.
- **Stats (`oE`)**:
  - `totalKeys`: number of rows
  - `ed25519Count`: rows whose type includes "ed25519"
  - `rsaCount`: rows whose type includes "rsa"
  - `otherCount`: the remainder
- **User-filter options**: the sorted unique usernames across all rows.

---

### 4.6 authorized_keys primitives (verbatim)

In this subsection:
- `{p}` is the sudo prefix and `{pre}` the preamble from 4.2.
- `H` is the home dir. It must match `/^\/[\w./-]*$/`; otherwise it falls back to `/root` for root and `/home/<user>` for everyone else.
- `D = H/.ssh` and `P = H/.ssh/authorized_keys`.
- Usernames are validated against `/^[a-z_][a-z0-9_-]{0,31}$/`. If validation fails, throw `Invalid username "<u>". Use only lowercase letters, numbers, underscores, or hyphens.`

#### 4.6.1 Read keys (`Nh`), 12 s timeout (`READ_TIMEOUT`)
```sh
{pre}echo "KEYDATA_START"; if {p}true 2>/dev/null; then if {p}test -e "P" 2>/dev/null; then {p}cat "P" 2>/dev/null && echo "__AK_OK__" || echo "__AK_DENIED__"; else echo "__AK_MISSING__"; fi; else echo "__AK_NOSUDO__"; fi; echo "KEYDATA_END"; echo "__RESULT__:$?"
```
Parsing:
1. Strip ANSI escapes and `\r`.
2. Find the last `KEYDATA_START` and the last `KEYDATA_END`. If either is missing, or END comes before START, the error is `READ_FAILED` ("Unexpected output while reading authorized_keys").
3. Look at the text between the markers:
   - contains `__AK_NOSUDO__`: error `SUDO_REQUIRED`
   - contains `__AK_DENIED__`: error `PERMISSION_DENIED`
   - contains `__AK_MISSING__`: return `[]`
   - otherwise the text must contain `__AK_OK__`; if not, the error is `READ_FAILED`
4. Take the text before the last `__AK_OK__`, trim it, and split it into lines.
5. Parse each non-empty line with `zd`. Give each key `id = "<lineIdx>_<keyIdx>_<data[0..12]>"`.

#### 4.6.2 Rewrite the whole file (`_h`), 20 s timeout (`WRITE_TIMEOUT`)

The file is always rewritten from the full desired key list. There is never a `sed` in place. `lines` are each key's `raw`, trimmed, with blank lines dropped. Each line is single-quoted, with `'` escaped as `'\''`.

`{WRITE}` is:
- `: > "$T"` when the list is empty
- `printf '%s\n' 'line1' 'line2' … > "$T"` otherwise

`{CHOWN}` is ` && {p}chown 'OWNER' "D" "P"`, but only when `useSudo` is set and an owner is known. `OWNER = ownerUser || basename(H)`.
```sh
{pre}T=$(mktemp 2>/dev/null || echo "/tmp/.ctrlops_ak.$$"); {WRITE} && {p}mkdir -p "D" && {p}chmod 700 "D" && {p}cp "$T" "P" && {p}chmod 600 "P"{CHOWN}; RC=$?; rm -f "$T" 2>/dev/null; echo "__RESULT__:$RC"
```
Success means `__RESULT__:0`. Anything else is `WRITE_FAILED` ("Failed to write authorized_keys on the server").

User-facing error texts (`_3`):
- `SUDO_REQUIRED`: "Needs sudo on this server (your login can't elevate without a password)."
- `PERMISSION_DENIED`: "Permission denied on this server."
- `READ_*`: "Couldn't read the current keys — aborted to avoid wiping the file."
- `WRITE_*`: "The change failed to write on the server."

Higher-level operations built on these:
- **addKey(keyLine, currentKeys)** (`D0`):
  1. Validate the line (4.4), then parse it.
  2. If a key with the same `data` already exists, merge options (old then new, by name) and keep the comment (new if non-empty, else old). If neither the options nor the comment changed, throw `code:"ALREADY_EXISTS"` ("Key already exists"). Otherwise replace that entry with `raw = [opts.join(","), type, data, comment].filter(Boolean).join(" ")`.
  3. If no such key exists, append the new one.
  4. Rewrite the file.
- **removeKey(data)** (`k3`): drop every entry with that `data`, then rewrite.
- **addKeyForUser** (`L3`, used by Add User/Key):
  1. Target `d = targetUsername || loginUser`, then validate it.
  2. `H = home || default`.
  3. `useSudo = d !== loginUser`.
  4. Build the line: `label = parsed.comment || username`. Merge `parsed.options` with the UI `keyOptions`. The line is `"<opts joined by ,> <type> <data> <label>"`, with the options part omitted when empty.
  5. Read with 4.6.1, then addKey.
  6. On `PERMISSION_DENIED` or `SUDO_REQUIRED`, when not already using sudo and a password is known, retry with sudo.

  This runs on the main session.

#### 4.6.3 Kill live sessions that used a key (`O0`)

15 s timeout. On timeout or failure it resolves `{closed:0,error}` and never throws. `PUBKEY` is the key's raw line and `TARGET` is the username, both with `'` escaped. If either is empty, return `{closed:0,noFp:true}` without running anything.
```sh
{pre}PUBKEY='<raw key line>'; TARGET='<user>'; MY_SSHD=$(ps -o ppid= -p $$ 2>/dev/null | tr -d ' '); T=$(mktemp 2>/dev/null || echo /tmp/.ctrlops_pk.$$); printf '%s\n' "$PUBKEY" > "$T"; FP=$(ssh-keygen -lf "$T" 2>/dev/null | awk '{print $2}'); rm -f "$T" 2>/dev/null; echo "KS_START"; if [ -z "$FP" ]; then echo "KS_NOFP"; else PIDS=$( { {p}journalctl _COMM=sshd --no-pager 2>/dev/null || {p}cat /var/log/auth.log 2>/dev/null || {p}cat /var/log/secure 2>/dev/null; } | grep "Accepted publickey for $TARGET " | grep -F "$FP" | grep -oE 'sshd\[[0-9]+\]' | grep -oE '[0-9]+' | sort -u); if [ -z "$PIDS" ]; then echo "KS_NONE"; fi; CLOSED=0; for p in $PIDS; do [ "$p" = "$MY_SSHD" ] && continue; if ps -p "$p" >/dev/null 2>&1; then {p}kill -TERM "$p" 2>/dev/null && CLOSED=$((CLOSED+1)); fi; done; for p in $PIDS; do [ "$p" = "$MY_SSHD" ] && continue; ps -p "$p" >/dev/null 2>&1 && {p}kill -KILL "$p" 2>/dev/null; done; echo "KS_CLOSED:$CLOSED"; fi; echo "KS_END"; echo "__RESULT__:$?"
```
Parse with `/KS_CLOSED:(\d+)/`, which gives `closed`. `noFp` means the output includes `KS_NOFP`, and `none` means it includes `KS_NONE`.

Here `useSudo` is `loginUser !== "root"`. The script never kills the sshd that is the parent of its own shell (`MY_SSHD`).

#### 4.6.4 Repair `~/.ssh` ownership (`A3`)

Always uses sudo. 20 s timeout.
```sh
{pre}{p}chown -R 'USER' "H/.ssh" && {p}chmod 700 "H/.ssh"; RC=$?; {p}chmod 600 "H/.ssh/authorized_keys" 2>/dev/null; echo "__RESULT__:$RC"
```

---

### 4.7 Panel UI (top to bottom)

Layout: a full-height column that scrolls vertically (`registry-pane`). The login identity is:
- `targetUser = userDetails.username || connection.username || "root"`
- `homeDir = userDetails.homeDir || ("/root" if root else "/home/<user>")`

1. **Error / auth banner** (`mE`). Shown only when `loadError` is set. It always has a **Retry** button, which reloads without a typed password.

   | loadError | Alert type | Title | Body |
   |---|---|---|---|
   | `SUDO_PASSWORD_REQUIRED` | error | "Sudo Password Required" | "The server requires a password for sudo to manage other users' keys." plus a password input ("Enter sudo password") and an **Authenticate** button. Enter also submits. Submitting stores the password in panel state and reloads with it. |
   | `SUDO_PASSWORD_REJECTED` | error | "Incorrect Sudo Password" | "That sudo password was rejected. Please re-enter it and try again." plus the same input and button. |
   | `OWN_KEYS_NEED_ROOT` | **warning** | "<user>'s keys are managed by root" | "<user>'s ~/.ssh/authorized_keys is owned by root, and <user> has no sudo rights on this server - so its keys can't be read or changed from this login. Open this same server as root (or a sudo user) to manage <user>'s keys; the file's ownership will be repaired automatically when you do." |
   | any other value | error | The error string, else "Couldn't read the registry" | Chosen by `errorKind`, see the table below. |

   Body text for the "any other value" row, by `errorKind`:

   | errorKind | Body |
   |---|---|
   | `auth` | "The server refused this login. Check the username and the key or password on this connection." |
   | `timeout` | "The server didn't respond. It may be offline, or the network dropped on the way." |
   | `refused` | "Nothing is listening for SSH on that address and port." |
   | `host` | "That hostname couldn't be resolved." |
   | `network` | "The connection failed on the way to the server." |
   | `protocol` | "The server's SSH configuration rejected the request." |
   | `scan_timeout` | "The connection is fine - reading the key files didn't finish in time. Retry; if it keeps happening the server is likely under load." |
   | `scan_failed` | "The connection is fine - reading the key files failed. This is not about sudo, so retry and check the server's logs if it persists." |
   | anything else | "Retry, or reconnect this server if it keeps failing." |

2. **Info banner** (`dE`). Shown when there is no error, loading has finished, and either `!canWrite` or the session is password-authenticated.
   - If `!canWrite`, the title is "You manage your own SSH key" and the body is: "Connected as **<user>** - this login manages its own SSH key. Use **Add Key** to add or replace it." When the session uses password auth, it adds: " You signed in with a password, so you can always reconnect - replacing it is safe."
   - Otherwise the title is "Password authentication" and the body is: "You signed in with this server's password, so keys can be managed freely - you can always reconnect even after removing the key you are using."

3. **Stat cards** (`wE`). Four cards, each with a label, title and value:
   - "Total" / "Registry" = totalKeys
   - "Secure" / "ED25519" = ed25519Count (green)
   - "Standard" / "RSA" = rsaCount (blue)
   - "General" / "Access" = otherCount (orange)

4. **Header bar** (`gE`):
   - Title "Registry Governance" with a help popover. The popover title is "Access Control" and its text is "Manage SSH keys and system users across your server. Add new keys, revoke access, and control read/write privileges seamlessly to ensure robust security and accountability."
   - Subtitle "Authorized Keys Management System".
   - Right side:
     - A search box (placeholder "Search keys or users…", with a clear ✕).
     - An **auth-method badge** (`pE`, see 4.8).
     - A **Reload** icon button (tooltip "Reload Registry"). It shows a spinner while loading.
     - A primary button labelled **"Add User"** when `canWrite` and **"Add Key"** otherwise. Its tooltip is "Register a public key and create/grant a Linux user on this server" or "Add or replace your own SSH key on this server".

5. **Keys table** (antd Table, small size, no pagination, `rowKey = data`, `scroll.x = 1000`, fixed layout):
   - If there are no users and it is not loading: an empty state reading "No Users Found".
   - If there are no users and it is loading: a large spinner.
   - Otherwise the table. Its overlay spinner is shown while `loading || parentLoading`.
   - The table's empty text is "No keys for the selected users" when the user filter is active, otherwise "No keys found".

   Columns:

   | Column | Width | Content |
   |---|---|---|
   | **Name / Identity** | 280 | Key icon plus the comment, truncated at 64 chars. A tooltip shows up to 300 chars when the comment is longer than 64. With no comment it shows "Unnamed Signature". A "Syncing" pill appears for optimistic rows. A "Current Session" badge with a pulsing dot appears when `row.data === activePublicKeyData`. |
   | **Signature** | 118 | A pill with the type label and the type colour. |
   | **Public Key Identity** | flex | Clicking toggles reveal for this row (one row at a time). Collapsed: the short key (`S3`) plus the comment, truncated at 96, and a hint "Reveal Full Identity". Expanded: the full `raw` line. |
   | **System User** | 180 | Header: "System User" plus a filter button (tooltip "Filter by system user"). The button opens a portal dropdown of usernames with checkmarks, a "Clear filter" button, and "No system users" when the list is empty. It closes on an outside click or Esc. A count badge shows how many users are selected. Cells: one pill per holder, warning colour for root or SUDO and success colour otherwise. |
   | **Actions** | 172, fixed right | Four buttons, listed below. |

   The four action buttons:
   1. **Copy to Clipboard** writes `raw` to the clipboard and toasts "Key copied to clipboard".
   2. **Download .pub** opens the save dialog with "Download public key" and the default name `<comment sanitised by /[^a-z0-9._-]+/gi → "_", trailing .pub removed>.pub`. It writes `raw + "\n"` via `export_data_to_file` and toasts "Public key downloaded". On error it toasts "Couldn't download the key: <msg>".
   3. **Edit Access** (pencil) opens 4.9. It is disabled when `!canWrite`, with the tooltip "Assigning a key to other accounts needs admin access."
   4. **Revoke Access** (trash, danger) opens 4.10. It is disabled, with a tooltip, in these cases, checked in order:
      - `!canWrite` and some holder is not the login user: "You can only manage your own key from this login."
      - The key is the current session's key: "Cannot remove the key currently in use by CtrlOps."
      - Every holder is the login user, each holder has at most one key, and the session does not use password auth: "Cannot remove the last remaining key to prevent lockout."

      Otherwise the tooltip is "Revoke Access".

---

### 4.8 Auth-method badge (`pE`)

The configured auth type `Ru(conn)` is decided in this order:
- `"pem"`: `connectionType==="pem"`, or `pemKeyPath`, or `path` is set
- `"password"`: `authMethod==="password"` or `password` is set
- `"agent"`: otherwise

The actual method comes from `sftp_get_session_auth_info.auth_method`.

- **No actual method yet** (or it is `"unknown"`): the badge reads `{pem:"PEM KEY", password:"PASSWORD", agent:"SSH AGENT"}[cfg] + "…"`. The tooltip is "Set to use X. Still confirming how this session actually signed in - if the shell just dropped, reconnecting settles it."
- **Mismatch**: either the config is password and the actual method is not, or the config is pem and the actual method is `fallback_key` or `agent`. The badge reads `<{password:"PASSWORD AUTH", agent:"SSH AGENT", key_file:"KEY AUTH", fallback_key:"KEY AUTH"}[actual]> (FALLBACK)` and is amber. The tooltip explains: "This connection is set to use X, but CtrlOps signed in with your SSH agent / a key from ~/.ssh instead - so you're connected with a different credential than configured. …"
- **Otherwise**:
  - config pem with actual `key_file`: "PEM KEY"
  - any other case: the mapped label for the actual method

  The tooltip is "Signed in with this server's password." for password, "Signed in through your local SSH agent." for agent, "Signed in with this connection's PEM key file." for pem, and "Signed in with an SSH key." for anything else.

---

### 4.9 Edit access modal (`HT`, hook `tE`)

Modal (width 560, not dismissable by clicking outside):
- Title: "Edit access"
- Description: "Choose which accounts this key can sign in as."
- Help: "What this changes": "Ticking an account installs this key in that account's authorized_keys, so the key's owner can sign in as them. Unticking removes it. The account you're signed in as is locked when this is the key holding your session open - removing it would end your own access."
- Body:
  - A "Key" box showing the comment, or the short key.
  - A form field "Accounts that can use this key". It is a checkbox list of users, filtered to `canWrite || username===login || user has ≥1 key`. Each item has a role tag: SUDO (orange), STANDARD (green) or RESTRICTED (default). Root is always shown as SUDO. The legacy values `READ ONLY`→RESTRICTED and `READ/WRITE`→STANDARD are normalised.
  - Validation: required, with the message "Select at least one account".
- A checkbox is disabled, with this tooltip, in these cases:
  - Login user, initially ticked, and the key is the current session key: "This key is holding your session open - removing it would end your own access."
  - It is the only ticked box: "A key has to stay on at least one account. To take it off everywhere, use Revoke."
  - `!canWrite` and the user is not the login user: "Assigning a key to other accounts needs admin access."
- Footer: "Nothing changes until you save.", with **Cancel** and **Save changes** (which shows a spinner while saving).

On submit:
1. `added = selected − initial`.
2. `removed = initial − selected`, excluding the login user when the key is the session key.
3. If both lists are empty, just close.
4. Otherwise apply optimistic UI state: added users get a temporary key `{id:"temp_edit_<ts>", …, isOptimistic:true}`, and removed users lose the key.
5. Queue the work on a serial promise chain, so mutations never overlap. The work opens a dedicated `mutator-` connection. For each removed user, it reads the user's keys and then removes the key. For each added user, it reads the keys and then adds `raw`. `useSudo` is `user !== loginUser`, and `ownerUser` is the user.
6. Reload. On success toast "Access updated successfully". On failure toast "Update failed: <msg>" and reload anyway. Finally close the modal.

---

### 4.10 Remove dialog (revoke key / remove all SSH / delete user) (`GT`, hooks `LT` and `ZT`)

It opens from the table's Revoke button with:
- `accounts` = the key's holders filtered to removable accounts. root is not removable ("root can't be removed."), and neither is the login user ("You can't remove the account you're signed in as.").
- `keyTarget = {id, name, data, raw, systemUsers}`.

Options ("rungs"):
- **Revoke this key** (only when there is a key target). "Removes the key and closes sessions using it. Their other keys and the account stay." Effect chips: kept account, kept other keys, kept files.
- The three rungs below appear only if `accounts` is non-empty:
  - **Remove all SSH access**: "They can no longer log in by key. The Linux account and its files stay." Effect: kept account, **gone SSH access**, kept files.
  - **Delete account - keep files**: "The login is removed; the home directory is left on disk to recover or reassign." Effect: gone account, kept home dir.
  - **Delete account + all files**: "Everything the user owns in their home and mail spool is erased. There is no undo." Effect: gone account, gone home + mail.

The default selection is `revoke` if there is a key target, otherwise `ssh`.

Title and description:
- If revoke is the only rung: title "Remove SSH key", description "Takes this key off the account. The account itself stays."
- Otherwise: title "Remove user", description "Take away access, or delete the account entirely."

The help popover explains each option. It ends: "Nothing runs until you press the button."

Body:
- A "Key" box, when there is a key target.
- An account picker:
  - **revoke**: "Remove this key from" with the options "All N accounts that have it" (sentinel `__all__`) plus each username. When there is only one holder, it shows a single account chip instead. The caption is the comma-separated list of usernames when "all" is chosen.
  - **Other rungs**: "Linux user", choosing among the removable accounts.
- The rung radio list, or a "What happens" list when revoke is the only rung.
- **Delete rungs only**: a "Point of no return" box containing:
  - A checkbox "End their sessions & processes first (recommended - userdel refuses a logged-in user)", on by default.
  - **wipe only**: a checkbox "Back up their home to /root first (a .tar.gz named after the account - if the backup fails, nothing is deleted)", off by default.
  - "Type <username> to confirm" with a text input. The input shows an error state when its text is non-empty and wrong. The action button is disabled until the input matches exactly (trimmed).
- An error box (red), when the action fails. It shows the message and, when available, "Run this on the server" with a copyable fix command.

Footer:
- Left side: a hint.
  - While a revoke runs: "Removing the key from each account in turn."
  - After a revoke: "Registry refreshed."
  - wipe: "Their home and mail spool are erased. There is no undo."
  - keep: "The login is removed - their home directory stays on disk."
  - revoke: "Removes this key from every account listed." when "all" is chosen with more than one holder, otherwise "Only this account loses the key."
  - ssh: "Removes all their keys and ends live sessions."
- Buttons: **Cancel**, plus a danger primary button. Its label is:
  - "Working..." while submitting
  - for revoke: "Revoke from N accounts", or "Revoke key"
  - for ssh: "Remove access"
  - for wipe: "Delete user + files"
  - for keep: "Delete user"

  When the button is disabled because confirmation is missing, its tooltip is "Type <user> above to enable this."
- While or after a batch revoke, the footer shows only **Close**, reading "Working…" while running. Close is ignored while a revoke is running.

**Revoke (batch, `LT`)**:
1. Rows are `{username, status: waiting|removing|done|failed, sessionsClosed, error}`.
2. Open ONE dedicated `mutator-` connection.
3. For each target user, sequentially:
   - Set the row to removing.
   - Read the keys (4.6.1, `useSudo = user !== login`).
   - Remove the key (4.6.2). Optimistically drop it from local state.
   - Run session-kill (4.6.3, with `useSudo = login !== root`).
   - Set the row to done, with `"N live session(s) closed"`, or to failed with the error.
4. If the connection itself fails, all rows that are not done become failed, and the app toasts "Couldn't reach the server to revoke the key: <msg>".
5. Progress view: an "Accounts" list (an avatar letter, the username, the closed-sessions text, and a status icon: Waiting / Removing… / Done / Failed) and a summary line:
   - while running: "X of N done"
   - after success: "Key removed from N account(s) · M live session(s) closed"
   - after partial failure: "Removed from X of N accounts · F failed" (red)
6. Reload afterwards.

**Remove all SSH access (`XT`)**. Runs on the main session.
1. Rewrite the user's authorized_keys to empty (4.6.2 with `[]`, `useSudo = user !== login`).
2. Run session-kill for every key the user had.
3. Toast "Removed all SSH access for <u> and closed N live session(s)." or "Removed all SSH access for <u>."
4. Close and reload.

On error, the dialog shows "Couldn't remove SSH access: <msg>".

**Delete user (`QT`)**. Runs on the main session; if none is available, on a dedicated `delete-user-<id>-<ts>` connection. `useSudo = login !== root`, and `{p}`/`{pre}` come from 4.2. The lines are joined with `\n` and blank lines are dropped:
```sh
{pre}
echo "___DEL_START___"
export PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/sbin:/usr/bin:/bin:$PATH"
U='<username>'
[ "$U" = root ] && { echo "___REFUSED_ROOT___"; exit 1; }
ME="$(id -un 2>/dev/null)"; [ "$U" = "$ME" ] && { echo "___REFUSED_SELF___"; exit 1; }
uid=$(id -u "$U" 2>/dev/null) || { echo "___NOT_FOUND___"; exit 0; }
[ "$uid" -lt 1000 ] && { echo "___REFUSED_SYSTEM___"; exit 1; }
if [ "$(id -u)" != "0" ] && [ "$({p}id -u 2>/dev/null)" != "0" ]; then echo "___NO_PRIVILEGE___"; exit 1; fi
# only when backupHome:
H=$(getent passwd "$U" | cut -d: -f6); if [ -n "$H" ] && [ -d "$H" ]; then B="/root/<username>-backup-$(date +%Y%m%d-%H%M%S).tar.gz"; BKE="/tmp/.ctrlops_bk.$$"; if {p}tar czf "$B" -C "$H" . 2>"$BKE"; then echo "___BACKUP___:$B"; rm -f "$BKE"; else echo "___BACKUP_FAILED___"; sed 's/^/BK: /' "$BKE" 2>/dev/null; rm -f "$BKE"; exit 1; fi; fi
UDCMD=""; UDKIND=""; UDAPP=""; for p in userdel /usr/sbin/userdel /sbin/userdel; do if command -v "$p" >/dev/null 2>&1 || [ -x "$p" ] || [ -e "$p" ]; then UDCMD="$p"; UDKIND="userdel"; break; fi; done
if [ -z "$UDCMD" ]; then for p in deluser /usr/sbin/deluser /sbin/deluser; do if command -v "$p" >/dev/null 2>&1 || [ -x "$p" ] || [ -e "$p" ] || {p}sh -c "[ -e '$p' ]" >/dev/null 2>&1; then UDCMD="$p"; UDKIND="deluser"; break; fi; done; fi
if [ -z "$UDCMD" ] && command -v busybox >/dev/null 2>&1; then if busybox deluser --help >/dev/null 2>&1 || busybox deluser 2>&1 | grep -qi usage; then UDCMD="busybox"; UDAPP="deluser"; UDKIND="deluser"; fi; fi
if [ -z "$UDCMD" ]; then
  echo "___INSTALLING_USERDEL___"
  PME="/tmp/.ctrlops_pm.$$"
  {p}sh -c 'PME="$1"; T=""; command -v timeout >/dev/null 2>&1 && T="timeout 60"; export DEBIAN_FRONTEND=noninteractive; if command -v apt-get >/dev/null 2>&1; then $T dpkg --configure -a >>"$PME" 2>&1; $T apt-get install -y --no-install-recommends passwd adduser >>"$PME" 2>&1 || { $T apt-get update >>"$PME" 2>&1; $T apt-get install -y --no-install-recommends passwd adduser >>"$PME" 2>&1; }; $T apt-get install -y --no-install-recommends --reinstall passwd adduser >>"$PME" 2>&1; elif command -v dnf >/dev/null 2>&1; then $T dnf install -y shadow-utils >>"$PME" 2>&1 || $T dnf reinstall -y shadow-utils >>"$PME" 2>&1; elif command -v yum >/dev/null 2>&1; then $T yum install -y shadow-utils >>"$PME" 2>&1 || $T yum reinstall -y shadow-utils >>"$PME" 2>&1; elif command -v apk >/dev/null 2>&1; then $T apk add --no-cache shadow >>"$PME" 2>&1; elif command -v zypper >/dev/null 2>&1; then $T zypper --non-interactive install --force shadow >>"$PME" 2>&1; fi' _ "$PME"
  # Surface the package manager's OWN last words - "it wouldn't run" with no reason is untriageable.
  [ -s "$PME" ] && tail -n 3 "$PME" | sed 's/^/PM: /'
  {p}rm -f "$PME" 2>/dev/null; rm -f "$PME" 2>/dev/null
  # Re-scan through sudo as well: on a hardened box /usr/sbin may not be readable unprivileged, so
  # an unprivileged [ -e ] can miss a binary that is actually there (same check the create path uses).
  for p in userdel /usr/sbin/userdel /sbin/userdel; do if command -v "$p" >/dev/null 2>&1 || {p}sh -c "[ -e '$p' ]" >/dev/null 2>&1; then UDCMD="$p"; UDKIND="userdel"; break; fi; done
  if [ -z "$UDCMD" ]; then for p in deluser /usr/sbin/deluser /sbin/deluser; do if command -v "$p" >/dev/null 2>&1 || {p}sh -c "[ -e '$p' ]" >/dev/null 2>&1; then UDCMD="$p"; UDKIND="deluser"; break; fi; done; fi
fi
[ -z "$UDCMD" ] && { echo "___NO_USERDEL___"; exit 1; }
# only when endSessions:
{p}loginctl terminate-user "$U" 2>/dev/null; {p}pkill -KILL -u "$U" 2>/dev/null; sleep 1
# ACL cleanup (always):
if command -v setfacl >/dev/null 2>&1; then TOA=""; command -v timeout >/dev/null 2>&1 && TOA="timeout 15"; {p}$TOA sh -c 'for r in /srv /var/www /opt /mnt /home /root; do [ -d "$r" ] || continue; find "$r" -maxdepth 6 -name ".*" -prune -o \( -type d -o -type f \) -exec setfacl -x "u:$1" {} + >/dev/null 2>&1; find "$r" -maxdepth 6 -name ".*" -prune -o -type d -exec setfacl -d -x "u:$1" {} + >/dev/null 2>&1; done' _ "$U"; fi; true
E="/tmp/.ctrlops_ud.$$"; if [ "$UDKIND" = "deluser" ]; then {p}"$UDCMD" $UDAPP <--remove-home if wipe>"$U" 2>"$E"; else {p}"$UDCMD" $UDAPP -f <-r if wipe>"$U" 2>"$E"; fi
if id "$U" >/dev/null 2>&1; then echo "___STILL_EXISTS___"; sed 's/^/UD: /' "$E" 2>/dev/null; rm -f "$E"; exit 1; fi
rm -f "$E"; echo "___DELETED___"
```
The `# only when …` lines are annotations and are not sent. The real script just omits those lines. `<--remove-home if wipe>` stands for the literal `--remove-home ` (with a trailing space) when wiping, otherwise nothing. Likewise `-r `.

Output parsing: `out = stdout + stderr`. Collect the `UD: ` lines, joined with "; ". `backupPath` comes from `/___BACKUP___:([^\n]+)/`. Then check, in this order:

| Marker | Result |
|---|---|
| `___REFUSED_ROOT___` | error "root can't be deleted." |
| `___REFUSED_SELF___` | error "You can't delete the account you're signed in as." |
| `___REFUSED_SYSTEM___` | error `"<u>" is a system account (uid < 1000) and is protected from deletion.` |
| `___BACKUP_FAILED___` | error "Backup failed, so nothing was deleted - the account and its files are untouched: <BK: lines joined, or "couldn't write the archive to /root.">" |
| `___NO_USERDEL___` | See below. |
| `___NOT_FOUND___` | success, `alreadyGone`. Toast "<u> was already gone - refreshed the registry." |
| `___NO_PRIVILEGE___` | With a password: "Couldn't get root to delete the account - this login's sudo didn't grant it (wrong password, or sudo here is limited to specific commands). Connect as root or a full sudo user." Without one: "Deleting a user needs root, and this login can't sudo to it. Connect as root or a sudo user (or set a sudo password for this server), then try again." |
| `___STILL_EXISTS___` | "The account is still present after userdel: <UD lines or "userdel didn't complete - check the server.">" |
| no `___DELETED___` | "User deletion failed: <stderr lines without ___ markers, or UD lines, or "Unknown error. Check server logs.">" |
| `___DELETED___` | Success. Toast "Deleted <u> and erased their home directory." (wipe) or "Deleted <u>; home directory kept." If there is a backup, also toast an info "Home backed up to <path>." Close and reload. |

`___NO_USERDEL___` message:
- If the output contains `___INSTALLING_USERDEL___`: "Neither `userdel` nor `deluser` is present on this server, and CtrlOps couldn't restore either." followed by either " The package manager said: <last 2 PM: lines>" or " The package manager produced no output at all, which usually means it couldn't start.", and then " On Debian/Ubuntu this is typically a broken or interrupted dpkg (a crashed or OOM-killed install), where a package can read as "installed" while its files are gone."
- Otherwise: "This server has neither `userdel` nor `deluser`, so the account can't be deleted from here."

In both cases `fixCommand = "sudo dpkg --configure -a && sudo apt-get install -y --reinstall passwd adduser"`.

Dialog failure text: "Couldn't delete <u>: <msg>", plus the fix command when present.

---

### 4.11 Add User / Add Key modal (`am`, hook `Lv`)

It opens from the header button. When `!canWrite` it runs in **locked mode**, with `lockedUsername = login user`: the title is "Add My Key" and the description is "Add or replace an SSH key on your own account (<user>)." Otherwise the title is "Add User" and the description is "Register a public key and grant access to this server." The modal is 560 wide and is not dismissable by clicking outside.

The help popover "Adding a user" reads: "New user: we create the Linux account and install this key so they can log in. Existing user: we just add the key to an account that's already here. Pick their account power below - Restricted (a log-reading observer), Standard (a plain login), or Sudo (admin)."

The same modal is reused by the File Manager "Team access" share flow, with origin `"share"` and submit label "Add to grants". That flow is out of scope here.

**On open**, run in parallel on the main session with `ssh_execute_command`:
1. `date +%z`. Parse with `/^([+-])(\d{2})(\d{2})$/` into the offset in minutes (sign × (hh·60+mm)), or null. This is the server's timezone, used for expiry.
2. List accounts:
   ```sh
   GRP=$(getent group 2>/dev/null)
   inG() { printf '%s\n' "$GRP" | awk -F: -v g="$1" '$1==g{print $4}' | tr ',' '\n' | grep -qx "$2"; }
   getent passwd | awk -F: '($3==0||$3>=1000) && $3!=65534 && $7!~/(nologin|false|sync|halt|shutdown)$/ {print $1"|"$6"|"$3}' | while IFS='|' read -r u h uid; do
     r=0; s=0
     if inG adm "$u" && inG systemd-journal "$u" && ! inG sudo "$u" && ! inG wheel "$u" && ! inG admin "$u"; then r=1; fi
     if [ "$uid" = "0" ]; then s=1; fi
     echo "$u|$h|$r|$s"
   done
   ```
   Parsing: take each trimmed line that contains `|` and split it into `{user, home, restricted: r==="1", isSuper: s==="1"}`.

On open, reset the state: mode `existing` (locked) or `new`, role `standard`, restrictions all off, expiry off, key mode `paste`, and the paste text set to `defaultKey`.

**Sections**:

1. **Linux user** (segmented control: "New user" | "Existing user"). In locked mode "New user" is disabled with the hint "You can only add a key to your own account", and the section shows a fixed card: an avatar, the username, the home dir, and a "You" tag.
   - **New**: a text input (placeholder `deploy-ci`, truncated to 32 chars, no autocorrect). It is valid if it matches `/^[a-z_][a-z0-9_-]{0,31}$/`.
     - If the input is invalid and non-empty, show "Use lowercase letters, numbers, - or _ (start with a letter or _, max 32)." Add a suggestion button `Use "<s>"` when the sanitised form is valid and different. Sanitising: take the part before `@`, lowercase it, turn runs of `[^a-z0-9_-]` into `-`, trim `-` and `_` from the ends, prefix `_` if it starts with a digit, then cut to 32.
     - If the name is valid and already in the account list, show `"<u>" already exists on this server.` with a button **"Add the key to it instead"**, which switches to Existing with that user.
   - **Existing**: a searchable list of accounts (placeholder "Search accounts on this server…", sorted). After a pick it shows the chosen account with a **Change** button.

2. **Public key** (segmented control: "Paste" | "Upload" | "Generate"):
   - **Paste**: a textarea (placeholder `ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAI… user@host`) with a live validity message (4.4). Below it: "Don't have their key? Generate one here · .pub".
   - **Upload**: a file picker that accepts `.pub,text/plain` and shows "Choose a .pub file" or the file name. Error cases:
     - file larger than 16 KiB: "That file is too large to be a public key - pick the .pub file."
     - empty file: "That file is empty."
     - private key: "That's a PRIVATE key - never upload or share it. Choose the matching .pub (public) file."
     - read error: "Couldn't read that file - try again."
   - **Generate**:
     - Key type: `ed25519` | `RSA 4096`.
     - **Generate keypair** is enabled only when the username is valid. Otherwise the hint is "Name the user first. The keypair is labelled with it, and the private key is saved to a file named after it."
     - Generating calls `invoke("generate_ssh_keypair", {keyType, comment: username})`.
     - After generation it shows "Keypair generated" and a **Download private key** button. This opens the save dialog "Save private key" with default `<username>_<type>.pem`, then calls `export_data_to_file`.
     - The note reads "Download the private key to continue - it is shown only once and is never stored by CtrlOps." until saved, then "Private key saved. It is shown only once and is never stored by CtrlOps."
     - Until the private key is downloaded, the submit button reads **"Download key to continue"** and is disabled.
     - If the username changes after generation, the keypair is discarded with the message "The username changed, so that keypair was discarded. Generate a new one for this name."
     - The generated public key's comment is replaced by the username (`v3`).
     - If saving fails: "Couldn't save the private key: <msg>. It's still shown above - try again before closing."

3. **Linux user role**. Only shown for new users. Three pill buttons plus the selected role's hint, under the title "What this account can do":
   - **Restricted** ("Log only"): "An observer - signs in, uses CtrlOps, and can read logs. No admin. Beyond logs, reaches only what you share with them."
   - **Standard** ("Recommended", the default): "A normal login account - no admin and no blanket log access. Reaches only its own files and whatever you share (Read or Read / Write is set per share)."
   - **Sudo** ("Admin"): "Full admin - can run any command with sudo (a password is required)." Note that the actual sudoers line written is `NOPASSWD:ALL`, which contradicts the hint.

4. **Session restrictions**. Checkbox chips; each one turns into an authorized_keys option:
   - `no-port-forwarding`: "Blocks tunnelling to other hosts through this session"
   - `no-agent-forwarding`: "Stops their local SSH agent being reused from this server"
   - `no-X11-forwarding`: "Prevents forwarding graphical apps back to their machine"

5. **Set an expiry**. A switch; turning it on defaults to now + 2 hours. The text reads "Access is revoked automatically at the time below - pick a quick duration or a date." There are quick chips (1 hour, 2 hours, 6 hours, 1 day, 7 days, 30 days) and a date-time picker in which past days, hours and minutes are disabled. This produces the option `expiry-time="YYYYMMDDHHMMSS"`:
   - If the server offset is known, the value is `new Date(ms + offsetMin*60000)`, formatted from its UTC fields. That gives the server's local wall-clock time.
   - Otherwise the value is formatted in client local time.

   Enforcement is done by sshd (OpenSSH 8.2+). Nothing is scheduled.

**Footer** (`kv`):
- An error area: the message plus, when there is one, the fix command (copyable) and an **Unlock & retry** button.
- **Cancel**.
- The primary button, labelled "Add User", "Add My Key", or "Download key to continue".

It is enabled when all of these hold:
- the user is valid (new: matches the regex; existing: non-empty)
- a new username is not already taken
- the key is non-empty and valid
- nothing is being submitted
- the generate step does not still need a key download

**Submit** (`Mt`):
1. If the expiry is set and not after now, show "That expiry time has already passed. Pick a new one - the key would be dead the moment it was installed."
2. Resolve the sudo password (4.2).
3. For an **existing** user, take the home dir from the account list. For a new user it is null, which means `/home/<u>`.
4. For a **new** user, run createLinuxUser (below) and keep any `roleWarning`.
5. Run addKeyForUser (4.6.2) with `keyOptions` = the restrictions plus the expiry option, `targetUsername = u`, and `reuseSessionId = main session`.
6. Handle the result:
   - On success, close the modal, reload, and toast `"Key added - you can now sign in with it."` (self) or `"<u> can now sign in to this server."`. If there is a `roleWarning`, also show a warning toast for 8 s.
   - `ALREADY_EXISTS`: info toast "You already had this key - nothing to change." / "<u> already had this key - nothing to change."
   - `USER_EXISTS`: if the user is in the account list, switch to Existing and show `"<u>" already exists - switched to Existing user. Press Add User to attach this key to it.` Otherwise show `"<u>" is already taken by a system account on this server. Pick a different username.`
   - Other errors: show the message plus the `fixCommand`.

**Unlock & retry** (`ps`) runs on a dedicated `unlock-db-<id>-<ts>` connection with `useSudo = login !== root`:
```sh
{pre}
{p}chattr -a -i /etc/passwd /etc/shadow /etc/group /etc/gshadow 2>&1
echo "___UNLOCK_DONE___"
```
It succeeds iff the output contains `___UNLOCK_DONE___`; otherwise the error is "Couldn't reach the server to unlock the account files.". On success it re-runs Submit. On failure it shows "Couldn't unlock the account files automatically: <msg>. You can run the command above by hand instead."

**createLinuxUser** (`Av`) runs on the main session, or on a dedicated `create-user-<id>-<ts>` connection if none is available. `useSudo = login !== root`. `accessLevel` is `restricted`, `standard` or `sudo`. The lines are joined with `\n`, with empties dropped:
```sh
{pre}
echo "___CHECK_START___"
export PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/sbin:/usr/bin:/bin:$PATH"
U='<username>'
SP=''; for s in /bin/bash /usr/bin/bash /bin/sh /usr/bin/sh; do
  [ -x "$s" ] || continue
  m=$(stat -c %a "$s" 2>/dev/null || stat -f %Lp "$s" 2>/dev/null)
  case "$m" in *[13579]) SP="$s"; break;; esac
done
[ -n "$SP" ] || { echo "___NO_USABLE_SHELL___"; for s in /bin/bash /bin/sh; do [ -e "$s" ] && echo "SH: $s $(stat -c %a "$s" 2>/dev/null || stat -f %Lp "$s" 2>/dev/null)"; done; exit 1; }
{p}sh -c 'touch /etc/.ctrlops_wtest 2>/dev/null && rm -f /etc/.ctrlops_wtest' >/dev/null 2>&1 || { echo "___FS_READONLY___"; exit 1; }
if [ "$(id -u)" != "0" ] && [ "$({p}id -u 2>/dev/null)" != "0" ]; then echo "___NO_PRIVILEGE___"; exit 1; fi
LOCKED=$({p}lsattr /etc/passwd /etc/shadow /etc/group /etc/gshadow 2>/dev/null | awk '$1 ~ /[ai]/ {printf "%s ", $2}'); [ -n "$LOCKED" ] && { echo "___IMMUTABLE_SHADOW___:$LOCKED"; exit 1; }
UACMD=""; for p in useradd /usr/sbin/useradd /sbin/useradd /usr/local/sbin/useradd; do if command -v "$p" >/dev/null 2>&1 || {p}sh -c "[ -x '$p' ]" >/dev/null 2>&1 || {p}sh -c "[ -e '$p' ]" >/dev/null 2>&1; then UACMD="$p"; break; fi; done
ADCMD=""; for p in adduser /usr/sbin/adduser /sbin/adduser; do if command -v "$p" >/dev/null 2>&1 || {p}sh -c "[ -x '$p' ]" >/dev/null 2>&1 || {p}sh -c "[ -e '$p' ]" >/dev/null 2>&1; then ADCMD="$p"; break; fi; done
if [ -n "$UACMD" ]; then CT=useradd; elif [ -n "$ADCMD" ]; then CT=adduser; else CT=""; fi
if [ -z "$CT" ]; then
  echo "___INSTALLING_USERADD___"
  {p}sh -c 'T=""; command -v timeout >/dev/null 2>&1 && T="timeout 60"; export DEBIAN_FRONTEND=noninteractive; if command -v apt-get >/dev/null 2>&1; then $T dpkg --configure -a >/dev/null 2>&1; $T apt-get install -y --no-install-recommends passwd adduser >/dev/null 2>&1 || { $T apt-get update >/dev/null 2>&1; $T apt-get install -y --no-install-recommends passwd adduser >/dev/null 2>&1; }; $T apt-get install -y --no-install-recommends --reinstall passwd adduser >/dev/null 2>&1; elif command -v dnf >/dev/null 2>&1; then $T dnf install -y shadow-utils >/dev/null 2>&1 || $T dnf reinstall -y shadow-utils >/dev/null 2>&1; elif command -v yum >/dev/null 2>&1; then $T yum install -y shadow-utils >/dev/null 2>&1 || $T yum reinstall -y shadow-utils >/dev/null 2>&1; elif command -v apk >/dev/null 2>&1; then $T apk add --no-cache shadow >/dev/null 2>&1; elif command -v zypper >/dev/null 2>&1; then $T zypper --non-interactive install --force shadow >/dev/null 2>&1; fi'
  for p in useradd /usr/sbin/useradd /sbin/useradd; do if command -v "$p" >/dev/null 2>&1 || {p}sh -c "[ -x '$p' ]" >/dev/null 2>&1 || {p}sh -c "[ -e '$p' ]" >/dev/null 2>&1; then UACMD="$p"; CT=useradd; break; fi; done
  if [ -z "$CT" ]; then for p in adduser /usr/sbin/adduser /sbin/adduser; do if command -v "$p" >/dev/null 2>&1 || {p}sh -c "[ -x '$p' ]" >/dev/null 2>&1 || {p}sh -c "[ -e '$p' ]" >/dev/null 2>&1; then ADCMD="$p"; CT=adduser; break; fi; done; fi
  if [ -z "$CT" ]; then
    echo "___NO_USERADD___"
    # Diagnostic so the failure message can state the TRUTH (does the tool actually exist, and what
    # PATH did the exec see) instead of a guess — this is what tells us apart "genuinely missing" from
    # "present but PATH-hidden" on the next report.
    echo "UAD: PATH=$PATH"
    for q in /usr/sbin/useradd /sbin/useradd /usr/bin/useradd /usr/sbin/adduser; do {p}sh -c "[ -e '$q' ]" >/dev/null 2>&1 && echo "UAD: found $q" || echo "UAD: no $q"; done
    exit 1
  fi
fi
if id "$U" >/dev/null 2>&1; then echo "___USER_EXISTS___"; exit 1; fi
E="/tmp/.ctrlops_ua.$$"; i=0
while :; do
  i=$((i+1))
  if [ "$CT" = useradd ]; then {p}"$UACMD" -m -s "$SP" "$U" 2>"$E"; else {p}"$ADCMD" -D -h "/home/$U" -s "$SP" "$U" 2>"$E"; fi && break
  # ONLY genuine lock contention retries (unattended-upgrades / snapd hold /etc/*.lock). NOT a bare
  # "cannot open" — that is an access failure (SELinux, immutable, not-really-root), not a lock.
  if grep -qiE "cannot lock|\.lock|another program|temporarily unavailable|try again later" "$E"; then
    [ $i -ge 5 ] && { echo "___ACCOUNT_DB_LOCKED___"; sed 's/^/UA: /' "$E"; rm -f "$E"; exit 1; }
    sleep 2; continue
  fi
  # useradd could not read/write the account DB → needs real root (SELinux / immutable / no elevation).
  if grep -qiE "not allowed|may not run|not in the sudoers|permission denied|must be super|cannot open /etc/(passwd|shadow|gshadow)|cannot open" "$E"; then
    echo "___NEED_ROOT___"; sed 's/^/UA: /' "$E"
    # Auto-diagnose the two common hardening causes so the message is actionable, not a guess:
    {p}lsattr /etc/passwd /etc/shadow /etc/group /etc/gshadow 2>/dev/null | awk '$1 ~ /[ia]/ {print "DIAG: " $2 " is chattr-locked (" $1 ") - unlock with: chattr -ia " $2}'
    { [ "$(getenforce 2>/dev/null)" = "Enforcing" ] || { [ -r /sys/fs/selinux/enforce ] && [ "$(cat /sys/fs/selinux/enforce 2>/dev/null)" = "1" ]; }; } && echo "DIAG: SELinux is Enforcing (blocks a non-interactive useradd)"
    rm -f "$E"; exit 1
  fi
  # anything else → surface it verbatim so the operator sees the real reason, not a guess
  echo "___UA_FAIL___"; sed 's/^/UA: /' "$E"; rm -f "$E"; exit 1
done
rm -f "$E"
[ -d "/home/$U" ] || {p}mkdir -p "/home/$U"
{p}mkdir -p "/home/$U/.ssh" && {p}chmod 700 "/home/$U/.ssh" && {p}touch "/home/$U/.ssh/authorized_keys" && {p}chmod 600 "/home/$U/.ssh/authorized_keys" && {p}chown -R "$U:$(id -gn "$U" 2>/dev/null || echo "$U")" "/home/$U/.ssh"
command -v restorecon >/dev/null 2>&1 && {p}restorecon -R "/home/$U/.ssh" >/dev/null 2>&1; true
# restricted only:
{p}usermod -aG adm "$U" 2>/dev/null; {p}usermod -aG systemd-journal "$U" 2>/dev/null; true
# sudo only (2 lines):
{p}usermod -aG sudo "$U" 2>/dev/null || {p}usermod -aG wheel "$U" 2>/dev/null || {p}usermod -aG admin "$U" 2>/dev/null || true
D="/etc/sudoers.d/90-ctrlops-$U"; printf '%s ALL=(ALL) NOPASSWD:ALL\n' "$U" | {p}tee "$D" >/dev/null && {p}chmod 440 "$D" || true
# sudo only:
if {p}sudo -l -U "$U" 2>/dev/null | grep -q "(ALL"; then echo "___ROLE_OK___"; else echo "___ROLE_WARN___"; fi
# restricted only:
if id -nG "$U" 2>/dev/null | grep -qwE "sudo|wheel|admin"; then echo "___ROLE_WARN___"; else echo "___ROLE_OK___"; fi
echo "___CREATE_SUCCESS___"
```
The `# … only` annotations are not part of the real script. Standard accounts get no group changes.

Output parsing: `out = stdout + stderr`. `UA` is the `UA: ` lines joined with "; ", and `DIAG` is the `DIAG: ` lines joined the same way. Check, in this order:

| Marker | Error (code) |
|---|---|
| `___IMMUTABLE_SHADOW___:<files>` | "An account file is locked append-only/immutable (<files or /etc/shadow>), so no account can be created here. Unlock it on the box, then try again:" (`SHADOW_IMMUTABLE`, fixCommand `chattr -a -i <files>`). The **Unlock & retry** button appears. |
| `___NEED_ROOT___` | See below. (`NEED_ROOT`) |
| `___UA_FAIL___` | "User creation failed: <UA or "unknown error - check the server.">" |
| `___FS_READONLY___` | "This server's /etc is read-only, so a new Linux account can't be written here. Remount it read-write (or pick another host) and try again." |
| `___NO_USABLE_SHELL___` | "No login shell on this server can be run by a normal user (found: <SH: lines>), so the account would be created but unable to run anything. Restore the shell's permissions on the server - normally `chmod 755 /bin/bash` - then try again." (fixCommand `chmod 755 /bin/bash /bin/sh`) |
| `___NO_USERADD___` | See below. |
| `___ACCOUNT_DB_LOCKED___` | "The account database is locked right now — a package manager (unattended-upgrades / snapd) is busy. Wait a few seconds and try again." |
| `___NO_PRIVILEGE___` | With a password (`SUDO_PASSWORD_REJECTED`): "Couldn't get root to create the user — this login's sudo didn't grant it (the password may be wrong, or sudo here is limited to specific commands). Connect as root or a full sudo user." Without one (`SUDO_REQUIRED`): "Creating a user needs root, and this login can't sudo to it. Connect as root or a sudo user (or set a sudo password for this server), then try again." |
| `___USER_EXISTS___` | `USER_EXISTS`: `An account named "<u>" already exists on this server - attach the key to it as an Existing user instead.` |
| no `___CREATE_SUCCESS___` | "User creation failed: <stderr lines without ___, or "Unknown error. Check server logs.">" |
| success | `{roleWarning}` if `___ROLE_WARN___` is present. For sudo: "<u> was created and can sign in, but this server's sudoers doesn't grant the admin group any power — the Sudo role didn't actually take. Fix sudoers on the box to give them admin." Otherwise: "<u> was created, but landed in an admin group unexpectedly — double-check its access on the server." |

`___NEED_ROOT___` message:
- If there are DIAG lines: "Can't create the account - <DIAG>. Run that on the server, retry here, then re-lock if you want. (<UA or "useradd couldn't write /etc/shadow">.)"
- Otherwise: "The server wouldn't create the account: <UA or "useradd couldn't open /etc/passwd or /etc/shadow">. It needs real root and an unlocked account database - check `lsattr /etc/passwd /etc/shadow /etc/group` (an "i" or "a" flag locks it) and `getenforce` on the box, or connect as root."

`___NO_USERADD___` message:
- If a `UAD: found <path>` line exists: "The account tool is present (<path>) but the create step couldn't run it. This is an environment issue on the server, not a missing package - check that <path> is executable and that SELinux/AppArmor isn't blocking it. Diagnostic: <UAD lines>"
- Otherwise, if `___INSTALLING_USERADD___` is present: "The 'useradd' / 'adduser' binary is missing on this server and CtrlOps couldn't restore it (the package manager failed). On Debian/Ubuntu this usually means a broken dpkg state (like a crashed install or full disk)." (`USERADD_MISSING`, fixCommand `sudo dpkg --configure -a && sudo apt-get install -y --reinstall passwd adduser`)
- Otherwise: "This server has neither `useradd` nor `adduser`, so CtrlOps can't create a Linux account on it."

---

### 4.12 Local persistence

- **IndexedDB** database `CtrlOpsAccess` version 1, object store `serverAccess`, `keyPath: "serverId"`, with indexes `timestamp` (on `scanTimestamp`) and `serverName`. The whole record can optionally be encrypted with a vault key. The SSH Management panel calls the cache without a key, so it stores plaintext.
- **Written** after every successful scan (`T3`). The record:
  ```
  { ...scanResult (serverId, serverName, tag, isKeyAuth, scanTimestamp, status, elevMode, canElevate,
       elevReadOk, canManageOthers, selfSshForeignOwned, selfKeysUnreadable, limited, limitReason, sshdPolicy, userCount),
    users: [{ username, uid, homeDir, isRoot, canSudo, displayRole, loginBlocked, blockReason,
              accountLocked, accountExpired, accountExpires, keyCount,
              keys: [{ fingerprint, keyType, comment, identity, email, source, loginBlocked, blockReason,
                       accountLocked, accountExpired, publicKey: raw, raw }] }] }
  ```
- **Read on panel mount** (`D3`). If the record is under 7 days old and has users, show them immediately while the live scan runs. The generic staleness limit is 30 days (`720h`), but the panel uses 7.

  Note that cached keys use `keyType`/`comment` instead of `type`/`name`. The panel's grouping still works because `data` is absent. Rigs should cache its own native model and avoid copying this shape.
- **Sudo password**: the password typed in the banner stays in component memory only. It is not persisted by this panel; the session-level password lives in the Rust side, behind `get_session_sudo_password`.
- **Not persisted**: generated private keys ("never stored by CtrlOps") and the server timezone offset.
- **Fleet-wide registry**: an "Access" page outside this per-server tab uses the same scan (`I3`). It runs 6 servers in parallel, prompts for passwords on auth failures, and stores results in the same IndexedDB store. It is out of scope here, but Rigs can reuse 4.5 unchanged for it.

### 4.13 Implementation notes for Rigs

- Every command is a one-shot `exec` on an SSH channel. The only extra transport feature needed is stdin piping for the sudo password.
- Build each script as one string. Keep the marker names exactly as written, because the parsers depend on them. Strip ANSI escapes and `\r` before parsing.
- Serialise mutations per server, as CtrlOps does with a promise chain. Every write rewrites the whole authorized_keys from a fresh read, so concurrent writes would lose keys.
- Guard rails to keep:
  - never revoke the key that holds the current session
  - never revoke the last key of the login user on a key-auth session
  - never delete root or the login user
  - require typing the username before any account deletion


---

## 5. Alerts and Alert Channels

### 5.1 Architecture in one paragraph

CtrlOps does **not** poll metrics locally for alerts. Every per-server alert is a **managed cron job on the server** (in the SSH login user's own crontab, not root's). The job runs a self-contained check script from a built-in "Server Alerts" script catalog on a schedule; a CtrlOps-generated wrapper script runs the check, writes status/log files, and — when the result trips a trigger — **delivers the notification itself with `curl`** straight to Slack / Telegram / a webhook. Channel secrets (Slack webhook URL, Telegram bot token, webhook headers) are stored locally on the Mac and **baked into the wrapper script on the server** (file mode 700, dir mode 700) each time the alert is saved. Alerts therefore fire while the app is closed. The app only (a) installs/updates/removes the job through one remote "cron engine" shell script piped on stdin, (b) reads state back with an `inspect` action, and (c) test-sends a channel from the Mac via `invoke("alert_test_send")`. The same engine and the same delivery block also power the general **Cron Jobs** tab (any cron job can have alert channels + triggers); the Alerts tab is a curated view over managed cron jobs that carry a `templateId`, plus "Cron job fails" alerts (plain cron jobs that have channels).

Routes / entry points:
- Per-server sidebar item `{ key: "alerts", label: "Alerts", icon: "Bell", path: "alerts" }` → route `/instance/:id/alerts`. Accepts navigation state `{ alertsQuery?: string, openTemplate?: { id: templateId, values: {..} } }` (search prefill; or auto-open the Set-alert modal for a template with prefilled values — used by the Docker "domains" screen for `website-down` / `ssl-expiry`, origin `docker_domains`).
- Infra Details tab: CPU / RAM / Disk cards each have a "Set alert" button (templates `cpu-usage`, `memory-usage`, `disk-usage`).
- Global Settings → section `{ id: "alertChannels", label: "Alert Channels", icon: Bell }`.
- Cron Jobs wizard step `{ key: "alerts", label: "Alerts", title: "Who gets alerted", optional: true }` (Cron Jobs spec; shares §5.6–5.7 and §5.12).

### 5.2 Tauri invokes used

| invoke | args | returns / handling |
|---|---|---|
| `ssh_execute_private_command_with_stdin` | `{ sessionId, command, stdin, timeoutMs }` | `{ success, output, stderr, error }`. "Private" = output not echoed to the app's terminal/log. Used for every cron-engine call (§5.3). |
| `alert_test_send` | `{ method: "GET"|"POST", url, headers: [[name, value], ...], body: string|null }` | resolves to the **HTTP status code (number)**. `status >= 400` → error `"<channel name>: endpoint answered HTTP <status>."`. Rejection → toast with error message or `"Test alert to <name> failed."`. Request is made from the Mac (Rust side), not the server. |
| `ai_web_fetch` | `{ url }` → `{ text }` | Only used to poll Telegram `getUpdates` for chat auto-detection (§5.13.5). It is a plain HTTP GET; Rigs should implement it natively (URLSession), not via any AI module. |
| `export_data_to_file` | `{ path, data }` | Log drawer "Download this run" (after a native save dialog `plugin:dialog|save` with `{ title: "Download run log", defaultPath, filters: [{ name: "Log", extensions: ["log","txt"] }] }`). |

No sudo password prompt exists anywhere in the alert flows. Privileged steps (installing/starting cron, auto-restarting a service) use `id -u == 0` or **passwordless** `sudo -n`; otherwise they fail with `privilege` / a note in the alert text.

### 5.3 The remote cron engine

Every engine call is:

```
command = ["/bin/sh -s --", <action>, ...args].join(" ")
invoke("ssh_execute_private_command_with_stdin", { sessionId, command, stdin: ENGINE_SCRIPT, timeoutMs })
```

- `timeoutMs`: default `60000`; `start` uses `120000`; `install` uses `300000`.
- All string args are **base64 of UTF-8** (`btoa` over UTF-8 bytes); base64 characters are shell-safe so no extra quoting. Optional args are passed as `""` (an empty word at the end of the joined string, i.e. effectively absent).
- Failure detection: output is matched with `/^ERROR:([^\r\n]+)/m`. If the regex matches **or** `success` is false, throw `Error(code || stderr || error || "Cron command failed.")`. The engine prints `OK` on success (last line) — not checked by the client.

Actions and args (positional after the action):

| action | args | output lines |
|---|---|---|
| `inspect` | — | `HEALTH:`, `CRONTAB64:`, `META64:`*, `ALERTSTATE:`*, `STATUS64:`*, `DELIVERY64:`*, `OK` |
| `save` | `b64(id) b64(schedule) b64(metaJson) b64(taskScript) b64(wrapperScript) enabled("1"/"0") [b64(adoptSourceRaw)]` | `OK` |
| `delete` | `b64(id)` | `OK` |
| `run` | `b64(id) b64(executionId)` where executionId = `` `manual-${Date.now()}-${uuid.slice(0,8)}` `` | `RUN:<executionId>:<pid>` |
| `stop` | `b64(id)` | `OK` |
| `log` | `b64(id) (b64(executionId) | "latest") <lines>` (lines default 500) | `LOG64:<base64 of tail>` |
| `logList` | `b64(id)` | `EXECL:<executionId>:<mtimeEpoch>:<sizeBytes>:<exitCode>:<state>` per log |
| `clearLog` | `b64(id)` | `OK` |
| `start` | — | `OK` (needs root/passwordless sudo) |
| `install` | — | `OK` (needs root/passwordless sudo) |

ENGINE_SCRIPT, verbatim (this is the exact stdin; the source used `String.raw` with `\${` that is then `.replaceAll("\\${","${")` — below is the post-replacement text):

```sh
#!/bin/sh
set -u
action="${1:-inspect}"
base="${HOME}/.local/share/ctrlops/cron"
decode() { printf '%s' "$1" | base64 -d; }
encode_file() { base64 < "$1" | tr -d '\n'; }
fail() { printf 'ERROR:%s\n' "$1"; exit 1; }
valid_id() { case "$1" in ''|*[!A-Za-z0-9_-]*) return 1;; *) return 0;; esac; }
init_dirs() { mkdir -p "$base/jobs" "$base/logs" "$base/locks" "$base/runs" || fail filesystem; chmod 700 "$base" "$base/jobs" "$base/logs" "$base/locks" "$base/runs" 2>/dev/null || true; }
read_cron() {
  : > "$current"; : > "$cron_err"
  crontab -l > "$current" 2> "$cron_err" && return 0
  grep -qi 'no crontab' "$cron_err" && return 0
  fail crontabRead
}
lock_mutation() {
  init_dirs
  mutation_lock="$base/.mutation.lock"
  mkdir "$mutation_lock" 2>/dev/null || fail busy
  trap 'rm -rf "$work" "$mutation_lock"' EXIT INT TERM
}
prepare() {
  work="${TMPDIR:-/tmp}/ctrlops-cron-$$"
  mkdir -m 700 "$work" || fail temporaryDirectory
  current="$work/current"; latest="$work/latest"; next="$work/next"; cron_err="$work/error"
}
unchanged() {
  : > "$latest"
  crontab -l > "$latest" 2>/dev/null || true
  cmp -s "$current" "$latest"
}
remove_owned_row() { grep -v -F "# ctrlops-cron:$1" "$current" > "$next" || true; }
install_next() { unchanged || fail conflict; crontab "$next" || fail crontabInstall; }
restore_job_files() { for suffix in json task sh; do if [ -f "$work/old.$suffix" ]; then mv "$work/old.$suffix" "$base/jobs/$id.$suffix"; else rm -f "$base/jobs/$id.$suffix"; fi; done; }
run_root() {
  if [ "$(id -u)" -eq 0 ]; then sh -c "$1"; elif command -v sudo >/dev/null 2>&1; then sudo -n sh -c "$1"; else return 1; fi
}
# Stop must reach the whole run, not just the wrapper's process group: GNU
# timeout moves itself and the task into a new group, so a group kill alone
# leaves them alive holding the overlap lock and every later run is skipped.
# Collect the tree before killing anything, because a dead parent reparents
# its children to init and they would no longer be found.
descendants() {
  ps -e -o pid= -o ppid= 2>/dev/null | while read -r child parent; do
    [ "$parent" = "$1" ] || continue
    printf '%s ' "$child"; descendants "$child"
  done
}
any_alive() { for victim in $1; do kill -0 "$victim" 2>/dev/null && return 0; done; return 1; }
prepare
case "$action" in
  inspect)
    installed=0; running=0; command -v crontab >/dev/null 2>&1 && installed=1
    (pgrep -x cron >/dev/null 2>&1 || pgrep -x crond >/dev/null 2>&1 || pgrep -x dcron >/dev/null 2>&1) && running=1
    timezone="$(timedatectl show -p Timezone --value 2>/dev/null || true)"
    [ -n "$timezone" ] || timezone="$(readlink /etc/localtime 2>/dev/null | sed -n 's|.*/zoneinfo/||p')"
    [ -n "$timezone" ] || timezone="$(cat /etc/timezone 2>/dev/null || true)"
    [ -n "$timezone" ] || timezone="${TZ:-}"
    [ -n "$timezone" ] || timezone="$(date +%Z)"
    printf 'HEALTH:%s:%s:%s:%s:%s:%s\n' "$installed" "$running" "$(id -un)" "$timezone" "$(command -v flock >/dev/null 2>&1 && printf 1 || printf 0)" "$(command -v systemctl >/dev/null 2>&1 && printf 1 || printf 0)"
    if [ "$installed" -eq 1 ]; then read_cron; printf 'CRONTAB64:%s\n' "$(encode_file "$current")"; else printf 'CRONTAB64:\n'; fi
    if [ -d "$base/jobs" ]; then
      for meta in "$base"/jobs/*.json; do
        [ -f "$meta" ] || continue
        printf 'META64:%s\n' "$(encode_file "$meta")"
        meta_id="$(basename "$meta" .json)"
        state_file="$(ls -t "$base/state/$meta_id".* 2>/dev/null | grep -v '\.cursor$' | head -n 1)"
        [ -n "$state_file" ] && printf 'ALERTSTATE:%s %s\n' "$meta_id" "$(head -n 1 "$state_file")"
      done
      for status in "$base"/runs/*.latest.json; do
        [ -f "$status" ] || continue
        if grep -F '"state":"running"' "$status" >/dev/null 2>&1; then
          status_id="$(sed -n 's/.*"jobId":"\([A-Za-z0-9_-]*\)".*/\1/p' "$status")"; status_pid="$(sed -n 's/.*"pid":\([0-9][0-9]*\).*/\1/p' "$status")"
          if [ -z "$status_pid" ] || [ ! -r "/proc/$status_pid/cmdline" ] || ! tr '\000' ' ' < "/proc/$status_pid/cmdline" | grep -F "$base/jobs/$status_id.sh" >/dev/null; then
            sed 's/"state":"running"/"state":"interrupted"/' "$status" > "$status.tmp" && mv "$status.tmp" "$status"
          fi
        fi
        printf 'STATUS64:%s\n' "$(encode_file "$status")"
      done
      for delivery in "$base"/runs/*.delivery.json; do
        [ -f "$delivery" ] || continue
        printf 'DELIVERY64:%s\n' "$(encode_file "$delivery")"
      done
    fi
    ;;
  save)
    command -v crontab >/dev/null 2>&1 || fail cronMissing
    id="$(decode "${2:-}")"; schedule="$(decode "${3:-}")"; enabled="${7:-0}"
    valid_id "$id" || fail invalidId
    [ "$(printf '%s' "$schedule" | awk '{print NF}')" -eq 5 ] || fail invalidSchedule
    printf '%s' "$schedule" | grep -Eq '^[0-9*/, -]+$' || fail invalidSchedule
    lock_mutation; read_cron; remove_owned_row "$id"
    if [ -n "${8:-}" ]; then source_row="$(decode "${8:-}")"; grep -Fvx -- "$source_row" "$next" > "$work/adopted" || true; mv "$work/adopted" "$next"; fi
    if [ "$enabled" = 1 ]; then printf '%s "${HOME}/.local/share/ctrlops/cron/jobs/%s.sh" # ctrlops-cron:%s\n' "$schedule" "$id" "$id" >> "$next"; fi
    for suffix in json task sh; do path="$base/jobs/$id.$suffix"; if [ -f "$path" ]; then cp "$path" "$work/old.$suffix" || fail backup; fi; done
    decode "${4:-}" > "$work/new.json" || fail invalidMetadata
    decode "${5:-}" > "$work/new.task" || fail invalidTask
    decode "${6:-}" > "$work/new.sh" || fail invalidWrapper
    chmod 600 "$work/new.json"; chmod 700 "$work/new.task" "$work/new.sh"
    if ! mv "$work/new.json" "$base/jobs/$id.json" || ! mv "$work/new.task" "$base/jobs/$id.task" || ! mv "$work/new.sh" "$base/jobs/$id.sh"; then restore_job_files; fail filesystem; fi
    if ! unchanged; then
      restore_job_files
      fail conflict
    fi
    if ! crontab "$next"; then
      restore_job_files
      fail crontabInstall
    fi
    crontab -l > "$latest" 2>/dev/null || true
    verified=1
    if [ "$enabled" = 1 ]; then grep -F "# ctrlops-cron:$id" "$latest" >/dev/null || verified=0; else grep -F "# ctrlops-cron:$id" "$latest" >/dev/null && verified=0; fi
    if [ -n "${source_row:-}" ]; then grep -Fx -- "$source_row" "$latest" >/dev/null && verified=0; fi
    if [ "$verified" -ne 1 ]; then crontab "$current" >/dev/null 2>&1 || true; restore_job_files; fail verification; fi
    ;;
  delete)
    id="$(decode "${2:-}")"; valid_id "$id" || fail invalidId
    lock_mutation; read_cron; remove_owned_row "$id"; install_next
    crontab -l > "$latest" 2>/dev/null || true
    if grep -F "# ctrlops-cron:$id" "$latest" >/dev/null; then crontab "$current" >/dev/null 2>&1 || true; fail verification; fi
    rm -f "$base/jobs/$id.json" "$base/jobs/$id.task" "$base/jobs/$id.sh" "$base/runs/$id.latest.json" "$base/locks/$id.lock" "$base/state/$id".*; rm -rf "$base/logs/$id" "$base/locks/$id.lockdir"
    ;;
  run)
    id="$(decode "${2:-}")"; execution_id="$(decode "${3:-}")"; valid_id "$id" && valid_id "$execution_id" || fail invalidId
    [ -x "$base/jobs/$id.sh" ] || fail jobMissing
    if command -v setsid >/dev/null 2>&1; then nohup setsid "$base/jobs/$id.sh" "$execution_id" >/dev/null 2>&1 & else nohup "$base/jobs/$id.sh" "$execution_id" >/dev/null 2>&1 & fi
    printf 'RUN:%s:%s\n' "$execution_id" "$!"
    ;;
  stop)
    id="$(decode "${2:-}")"; valid_id "$id" || fail invalidId; status="$base/runs/$id.latest.json"; [ -f "$status" ] || fail runMissing
    pid="$(sed -n 's/.*"pid":\([0-9][0-9]*\).*/\1/p' "$status")"; case "$pid" in ''|*[!0-9]*) fail runIdentity;; esac
    [ -r "/proc/$pid/cmdline" ] || fail runFinished
    tr '\000' ' ' < "/proc/$pid/cmdline" | grep -F "$base/jobs/$id.sh" >/dev/null || fail runIdentity
    pgid="$(ps -o pgid= -p "$pid" 2>/dev/null | tr -d ' ')"; [ "$pgid" = "$pid" ] || fail runIdentity
    tree="$pid $(descendants "$pid")"
    kill -TERM "-$pid" 2>/dev/null || fail runFinished
    for victim in $tree; do kill -TERM "$victim" 2>/dev/null || true; done
    count=0; while any_alive "$tree" && [ "$count" -lt 20 ]; do sleep 0.1; count=$((count + 1)); done
    kill -0 "$pid" 2>/dev/null && kill -KILL "-$pid" 2>/dev/null || true
    for victim in $tree; do kill -0 "$victim" 2>/dev/null && kill -KILL "$victim" 2>/dev/null || true; done
    rm -rf "$base/locks/$id.lockdir"
    execution_id="$(sed -n 's/.*"executionId":"\([^"]*\)".*/\1/p' "$status")"; finished="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
    printf '{"executionId":"%s","jobId":"%s","state":"cancelled","startedAt":"","finishedAt":"%s","exitCode":143,"pid":%s}\n' "$execution_id" "$id" "$finished" "$pid" > "$status.tmp"; mv "$status.tmp" "$status"
    ;;
  log)
    id="$(decode "${2:-}")"; valid_id "$id" || fail invalidId
    lines="${4:-500}"; case "$lines" in ''|*[!0-9]*) lines=500;; esac
    log_dir="$base/logs/$id"; mkdir -p "$log_dir"; log=""
    if [ "${3:-latest}" = "latest" ]; then
      for candidate in "$log_dir"/*.log; do [ -f "$candidate" ] || continue; if [ -z "$log" ] || [ "$candidate" -nt "$log" ]; then log="$candidate"; fi; done
    else
      execution_id="$(decode "${3:-}")"; valid_id "$execution_id" || fail invalidId
      log="$log_dir/$execution_id.log"; [ -f "$log" ] || fail logMissing
    fi
    if [ -n "$log" ] && [ -f "$log" ]; then tail -n "$lines" "$log" > "$work/log"; else : > "$work/log"; fi
    printf 'LOG64:%s\n' "$(encode_file "$work/log")"
    ;;
  logList)
    id="$(decode "${2:-}")"; valid_id "$id" || fail invalidId
    log_dir="$base/logs/$id"
    if [ -d "$log_dir" ]; then
      for entry in "$log_dir"/*.log; do
        [ -f "$entry" ] || continue
        name="${entry##*/}"; name="${name%.log}"
        mtime="$(stat -c %Y "$entry" 2>/dev/null || stat -f %m "$entry" 2>/dev/null || printf 0)"
        size="$(wc -c < "$entry" | tr -d ' ')"
        result="$(tail -n 12 "$entry" | sed -n 's/.*exit \([0-9][0-9]*\)[^A-Za-z]*\([A-Za-z][A-Za-z]*\).*/\1:\2/p' | tail -n 1)"
        printf 'EXECL:%s:%s:%s:%s\n' "$name" "$mtime" "$size" "$result"
      done
    fi
    ;;
  clearLog)
    id="$(decode "${2:-}")"; valid_id "$id" || fail invalidId; init_dirs; rm -rf "$base/logs/$id"; mkdir -m 700 "$base/logs/$id"
    ;;
  start)
    run_root 'systemctl start cron 2>/dev/null || systemctl start crond 2>/dev/null || service cron start 2>/dev/null || service crond start 2>/dev/null || rc-service dcron start 2>/dev/null' || fail privilege
    ;;
  install)
    if command -v apt-get >/dev/null 2>&1; then cmd='apt-get update && apt-get install -y cron'; elif command -v dnf >/dev/null 2>&1; then cmd='dnf install -y cronie'; elif command -v yum >/dev/null 2>&1; then cmd='yum install -y cronie'; elif command -v apk >/dev/null 2>&1; then cmd='apk add --no-cache dcron'; elif command -v pacman >/dev/null 2>&1; then cmd='pacman -Sy --noconfirm cronie'; elif command -v zypper >/dev/null 2>&1; then cmd='zypper install -y cronie'; else fail packageManager; fi
    run_root "$cmd" || fail privilege
    ;;
  *) fail invalidAction;;
esac
printf 'OK\n'
rm -rf "$work"
```

Engine error codes (`ERROR:<code>`) and the user-facing text (unmapped codes are shown raw; final fallback `"Cron operation failed."`):

| code | message |
|---|---|
| `busy` | Another CtrlOps cron change is in progress. |
| `conflict` | The crontab changed on the server. Refresh and try again. |
| `privilege` | Root or passwordless sudo permission is required. |
| `cronMissing` | Cron is not installed on this server. |
| `crontabRead` | The current user's crontab could not be read. |
| `crontabInstall` | Cron rejected the proposed crontab; the previous state was retained. |
| `verification` | The installed crontab did not match the requested state, so CtrlOps rolled it back. |
| `packageManager` | No supported package manager was detected. |
| `runIdentity` | The running process no longer matches this CtrlOps job, so it was not stopped. |
| `runFinished` | This execution has already finished. |
| `running` (client-side) | A running job cannot be deleted. Stop it or wait for it to finish first. |
| `editRunning` (client-side) | A running job cannot be edited. Stop it or wait for it to finish first. |
| others (`filesystem`, `temporaryDirectory`, `invalidId`, `invalidSchedule`, `backup`, `invalidMetadata`, `invalidTask`, `invalidWrapper`, `jobMissing`, `runMissing`, `logMissing`, `invalidAction`) | shown as the raw code (log drawer maps `logMissing` → "That run's log file no longer exists on the server.") |

"Error kind" for analytics/branching = the code if it is in the table above, else `"other"`.

### 5.4 Server-side file layout (per SSH login user)

```
~/.local/share/ctrlops/cron/            (700)
  jobs/<id>.json      job metadata (600)           — §5.5
  jobs/<id>.task      the task script (700)        — §5.6.2
  jobs/<id>.sh        the wrapper script (700)     — §5.6.1 (contains channel secrets)
  logs/<id>/<executionId>.log                     — one per run, retention = last N runs
  runs/<id>.latest.json      {"executionId","jobId","state","startedAt","finishedAt","exitCode","pid"}
  runs/<id>.delivery.json    {"jobId","at","delivered":<n>,"failed":["<channelId>",...]}
  locks/<id>.lock | locks/<id>.lockdir           overlap lock (flock or mkdir fallback)
  state/<id>.<cksum>          alert state "status count since last"   — written by alert scripts
  state/<id>.<cksum>.cursor   per-check cursor (oom/reboot/ssh/units)
  .mutation.lock/             engine mutex (mkdir)
crontab line: <5-field schedule> "${HOME}/.local/share/ctrlops/cron/jobs/<id>.sh" # ctrlops-cron:<id>
```

Run states written by the wrapper: `running`, `succeeded`, `failed`, `timedOut` (exit 124), `skippedOverlap` (exit 75), plus `interrupted` (set by `inspect` when a `running` status's pid is gone / no longer runs the wrapper) and `cancelled` (set by `stop`, exit 143).

### 5.5 Inspect parsing (exact algorithm)

```
lines(out, prefix) = out.split(/\r?\n/).filter(l => l.startsWith(prefix)).map(l => l.slice(prefix.length))
b64utf8(s) = UTF-8 decode of base64 s ("" if s empty)
json64(prefix) = lines(prefix).flatMap(s => try [JSON.parse(b64utf8(s))] catch [])

health parts = (lines("HEALTH:")[0] || "").split(":")
health = {
  installed: parts[0] === "1",
  serviceRunning: parts[1] === "1",
  executeUser: parts[2] || "unknown",
  timezone: normalizeTz(parts[3]),
  flockAvailable: parts[4] === "1",
  systemd: parts[5] === undefined ? null : parts[5] === "1",
}
crontab  = b64utf8(lines("CRONTAB64:")[0] || "")
metas    = json64("META64:")
statusBy = Map(json64("STATUS64:").map(o => [o.jobId, o]))
deliverBy= Map(json64("DELIVERY64:").map(o => [o.jobId, o]))
alertState = Map(lines("ALERTSTATE:").map(l => { const [id,status,count,since,last] = l.trim().split(/\s+/);
             return [id, { status, count:+count||0, since:+since||0, last:+last||0 }] }))
rows = parseCrontab(crontab)
enabledIds = Set(rows.filter(r => r.source === "managed").map(r => r.id))
managedJobs = metas.map(m => ({ ...m,
   enabled: enabledIds.has(m.id),
   drifted: !!m.enabled !== enabledIds.has(m.id),
   lastRun: statusBy.get(m.id) || null,
   lastDelivery: deliverBy.get(m.id) || null,
   alertState: alertState.get(m.id) || null,
   nextRunAt: enabledIds.has(m.id) ? nextRun(m.schedule, timezone) : null,
   source: "managed" }))
unmanagedJobs = parseCrontab(crontab).filter(kind==="job" && source !== "managed")  (+ nextRunAt unless @macro)
```

`normalizeTz(tz)`: trim; empty → `"UTC"`; map abbreviations `{PST/PDT:"America/Los_Angeles", MST/MDT:"America/Denver", CDT:"America/Chicago", EST/EDT:"America/New_York", BST:"Europe/London", CET/CEST:"Europe/Berlin", EET/EEST:"Europe/Athens", MSK:"Europe/Moscow", SGT:"Asia/Singapore", HKT:"Asia/Hong_Kong", JST:"Asia/Tokyo", KST:"Asia/Seoul", AEST/AEDT:"Australia/Sydney", NZST/NZDT:"Pacific/Auckland", GMT/UTC:"UTC"}`; else use it if it is a valid IANA zone, else `"UTC"`.

`parseCrontab(text)` per line `n` (`id` defaults to `line-<n>`):
- blank → `kind:"empty"`; starts with `#` → `comment`; matches `/^[A-Za-z_][A-Za-z0-9_]*\s*=/` → `environment`.
- starts with `@` → `kind:"job", isMacro:true, schedule:<first token>, command:<rest>`; `source:"backup"` + `markerId` if line ends with `/#\s*job_([A-Za-z0-9_-]+)\s*$/`, else `unmanaged`.
- otherwise split on whitespace; `< 6` tokens → `kind:"invalid"`; else `schedule = first 5 tokens`, `command = rest`; `managed` if line ends with `/#\s*ctrlops-cron:([A-Za-z0-9_-]+)\s*$/` (id = capture), `backup` if `# job_<id>` (Backup feature's cron lines), else `unmanaged`.

`nextRun(expr, tz)`: validate the 5 fields (below); expand each field (`*`, `a`, `a-b`, `*/n`, `a-b/n`, `a/n`, comma lists; dow 7 → 0); iterate minute-by-minute from now+1 min in the server timezone (skipping whole hours/days when they cannot match) up to 5 years / 100000 steps; day-of-month vs day-of-week uses classic cron OR semantics when both are restricted.

Cron validation (`validateCron`): exactly 5 whitespace fields (`"Use exactly five cron fields."`); each comma part must match `/^(\*|\d+)(?:-(\d+))?(?:\/(\d+))?$/` within ranges minute 0–59, hour 0–23, day of month 1–31, month 1–12, day of week 0–7 (`"Invalid <field> field."`); range end ≥ start; step 1..max.

Schedule from presets (`buildSchedule`), fields `minute, hour, interval, weekday, monthday, customExpression`:
`minutes: "*/I * * * *"`, `hourly: "M * * * *"`, `hours: "M */I * * *"`, `daily: "M H * * *"`, `days: "M H */I * *"`, `weekly: "M H * * W"`, `monthly: "M H D * *"`, `custom: expr.trim()`; unknown → daily.

### 5.6 Job save: metadata, task script, wrapper script

`save(sessionId, job)` sends:
1. `b64(job.id)`, `b64(job.schedule)`
2. `b64(metaJson)` where metaJson is exactly:

```json
{ "schemaVersion": 1, "id", "name", "enabled": bool, "schedule", "schedulePreset", "minute", "hour", "interval",
  "weekday", "monthday", "customExpression", "taskType": "shell"|"script"|"http", "command": "", "scriptId": "",
  "scriptName": "", "scriptCategory": "", "scriptValues": {}, "httpMethod": "GET", "url": "", "requestBody": "",
  "contentType": "application/json", "executeUser", "timeoutSeconds": number, "overlapPolicy": "skip"|"allow",
  "logRetentionRuns": number (default 14), "alertChannels": [channelId...], "alertTriggers": {failure,success,timeout,match},
  "alertPattern": "", "templateId": "", "alertTitle": "", "createdAt", "updatedAt": now ISO }
```
3. `b64(taskScript)` (§5.6.2), 4. `b64(wrapperScript(job, localChannels))` (§5.6.1) — `localChannels` is read **at save time** from local storage key `cronAlertChannels`, 5. `"1"`/`"0"` enabled, 6. optional `b64(adoptSourceRaw)` (Cron Jobs "adopt" — removes the exact original unmanaged line).

Note `job.serverName` / `job.serverIp` (from the connection: `connection.serverName`, `connection.ipAddress`) are added before save only to feed the wrapper's delivery block; they are not in metaJson.

#### 5.6.1 Wrapper script generator

Inputs: `s = job.id`, `n = Number(timeoutSeconds) || 3600`, `i = Number(logRetentionRuns ?? logRetentionDays) || 14`, `r = overlapPolicy === "allow"`, `a = deliveryBlock(job, channels)` (§5.7; empty string when no alert). `v(x)` = POSIX single-quote (`'` + x with `'` → `'\''` + `'`). Template (JS template literal; the line breaks inside the two `printf` formats are literal newlines in the generated file):

```
#!/bin/sh
set -u
umask 077
PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
export PATH
CTRLOPS_JOB_ID=${v(s)}
export CTRLOPS_JOB_ID
base="${HOME}/.local/share/ctrlops/cron"
task="$base/jobs/${s}.task"
log_dir="$base/logs/${s}"
status="$base/runs/${s}.latest.json"
...  (see rendered sample below; `${n}` → timeout seconds, `tail -n +${i}` → retention,
      `if ${r ? "true" : "false"}; then` → overlap policy, `${a}` → delivery block inserted after write_status)
```

Rendered sample (job id `JOBID`, timeout 180, retention 14, overlap skip, with the alert block for a template alert and four channels — Slack, Telegram, webhook POST, webhook GET). Copy this structure exactly:

```sh
#!/bin/sh
set -u
umask 077
PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
export PATH
CTRLOPS_JOB_ID='JOBID'
export CTRLOPS_JOB_ID
base="${HOME}/.local/share/ctrlops/cron"
task="$base/jobs/JOBID.task"
log_dir="$base/logs/JOBID"
status="$base/runs/JOBID.latest.json"
execution_id="${1:-cron-$(date +%s)-$$}"
log="$log_dir/$execution_id.log"
now() { date -u +%Y-%m-%dT%H:%M:%SZ; }
write_status() {
  tmp="$status.$$"
  printf '{"executionId":"%s","jobId":"JOBID","state":"%s","startedAt":"%s","finishedAt":"%s","exitCode":%s,"pid":%s}
' "$execution_id" "$1" "$2" "$3" "$4" "$$" > "$tmp"
  mv "$tmp" "$status"
}
# The task must not inherit the overlap lock (fd 9): if Stop kills the wrapper
# but a task process lingers, an inherited fd would keep the lock held and every
# later run would be reported as skipped.
run_task() {
  if command -v timeout >/dev/null 2>&1; then timeout 180s "$task" 9>&-; else "$task" 9>&-; fi
}
mkdir -p "$log_dir" "$base/locks" "$base/runs"
ls -1t "$log_dir"/*.log 2>/dev/null | tail -n +14 | while IFS= read -r old_log; do rm -f "$old_log"; done
started_at="$(now)"
start_epoch="$(date +%s)"
write_status running "$started_at" "" null
{
  printf '
===== %s · %s =====
' "$execution_id" "$started_at"
  if false; then
    run_task
    code=$?
  elif command -v flock >/dev/null 2>&1; then
    exec 9>"$base/locks/JOBID.lock"
    if flock -n 9; then run_task; code=$?; else code=75; fi
  else
    lock_dir="$base/locks/JOBID.lockdir"
    if mkdir "$lock_dir" 2>/dev/null; then
      trap 'rmdir "$lock_dir" 2>/dev/null || true' EXIT INT TERM
      run_task
      code=$?
      rmdir "$lock_dir" 2>/dev/null || true
      trap - EXIT INT TERM
    else
      code=75
    fi
  fi
  finished_at="$(now)"
  end_epoch="$(date +%s)"
  if [ "$code" -eq 75 ]; then state=skippedOverlap; elif [ "$code" -eq 124 ]; then state=timedOut; elif [ "$code" -eq 0 ]; then state=succeeded; else state=failed; fi
  printf '===== %s · exit %s · %s =====
' "$finished_at" "$code" "$state"
  write_status "$state" "$started_at" "$finished_at" "$code"
# ---- alerts: evaluated and delivered on this server (works with the app closed) ----
a_should=0
a_matched=0
case "$state" in
  succeeded) a_should=0 ;;
  timedOut) a_should=1 ;;
  failed|interrupted) a_should=1 ;;
esac
if [ "$a_should" -eq 0 ] && grep -qE '^CTRLOPS_RECOVERED' "$log" 2>/dev/null; then a_should=1; a_matched=1; fi
if [ "$a_should" -eq 1 ]; then
  a_ok=0
  a_bad=""
  a_name='High CPU usage · 85%'
  a_tail=$(tail -n 20 "$log" 2>/dev/null)
  a_out=$(tail -n 200 "$log" 2>/dev/null)
  a_dur=$((end_epoch - start_epoch))
  a_dur_s=$(printf '%ss' "$a_dur")
  a_host=$(hostname 2>/dev/null || printf 'server')
  a_ip=$(hostname -I 2>/dev/null | awk '{print $1}')
  [ -n "$a_ip" ] || a_ip='unknown'
  a_sname='web-1'
  a_sip='203.0.113.10'
  case "$state" in
    succeeded) a_color='#35b729'; if [ "$a_matched" -eq 1 ]; then a_state='Recovered'; else a_state='Succeeded'; fi ;;
    failed) a_color='#ef4444'; a_state='Alert' ;;
    interrupted) a_color='#ef4444'; a_state='Interrupted' ;;
    timedOut) a_color='#f59e0b'; a_state='Timed out' ;;
    *) a_color='#9ca3af'; a_state="$state" ;;
  esac
  a_title='High CPU usage · 85%'": $a_state on $a_sname ($a_sip)"
  a_json() { awk 'BEGIN{ORS=""} NR>1{printf "\\n"} {gsub(/\\/,"\\\\");gsub(/"/,"\\\"");gsub(/\r/,"");gsub(/\t/,"\\t");printf "%s",$0}' ; }
  a_title_json=$(printf '%s' "$a_title" | a_json)
  a_name_json=$(printf '%s' "$a_name" | a_json)
  a_tail_json=$(printf '%s' "$a_tail" | a_json)
  a_html() { sed -e 's/&/\&amp;/g' -e 's/</\&lt;/g' -e 's/>/\&gt;/g' ; }
  a_title_html=$(printf '%s' "$a_title" | a_html)
  a_name_html=$(printf '%s' "$a_name" | a_html)
  a_tail_html=$(printf '%s' "$a_tail" | a_html)
  a_payload="{\"text\":\"<!here>\",\"attachments\":[{\"color\":\"$a_color\",\"text\":\"*$a_title_json*\\n\\n*Job Name:* $a_name_json\\n*Status:* $a_state\\n\\n*Log Details:*\\n\`\`\`$a_tail_json\`\`\`\",\"footer\":\"CtrlOps Cron\",\"ts\":$end_epoch}]}"
  if curl -fsS -m 15 -H 'Content-Type: application/json' --data "$a_payload" 'https://hooks.slack.com/services/T000/B000/XXXX' >/dev/null 2>&1; then a_ok=$((a_ok + 1)); printf '===== alert delivered - %s =====\n' 'slack #ops-alerts'; else a_bad="$a_bad,\"CH_SLACK\""; printf '===== alert failed - %s =====\n' 'slack #ops-alerts'; fi
  a_tg=$(printf '<b>%s</b>\n\n<b>Job Name:</b> %s\n<b>Status:</b> %s\n\n<b>Log Details:</b>\n<pre>%s</pre>' "$a_title_html" "$a_name_html" "$a_state" "$a_tail_html")
  if curl -fsS -m 15 --data-urlencode 'chat_id=-100294817' --data-urlencode 'parse_mode=HTML' --data-urlencode "text=$(printf '%s%s' '@devops_lead ' "$a_tg")" 'https://api.telegram.org/bot123456:ABCDEF/sendMessage' >/dev/null 2>&1; then a_ok=$((a_ok + 1)); printf '===== alert delivered - %s =====\n' 'telegram Infra war room'; else a_bad="$a_bad,\"CH_TG\""; printf '===== alert failed - %s =====\n' 'telegram Infra war room'; fi
  a_body=$(printf '%s' 'eyJ0ZXh0Ijoie3tqb2JOYW1lfX0ge3tzdGF0dXN9fSBvbiB7e3NlcnZlcn19In0=' | base64 -d | A_NAME="$a_name" A_STATUS="$state" A_EXIT="$code" A_DUR="$a_dur_s" A_HOST="$a_sname" A_SIP="$a_sip" A_STARTED="$started_at" A_TAIL="$a_tail" A_OUT="$a_out" awk 'function esc(s){gsub(/\\/,"\\\\",s);gsub(/"/,"\\\"",s);gsub(/\r/,"",s);gsub(/\t/,"\\t",s);gsub(/\n/,"\\n",s);return s}
function rep(s,t,r, i,o){o="";while(i=index(s,t)){o=o substr(s,1,i-1) r;s=substr(s,i+length(t))}return o s}
{tpl=tpl $0 "\n"}
END{
tpl=rep(tpl,"{{jobName}}",esc(ENVIRON["A_NAME"]));
tpl=rep(tpl,"{{status}}",esc(ENVIRON["A_STATUS"]));
tpl=rep(tpl,"{{exitCode}}",esc(ENVIRON["A_EXIT"]));
tpl=rep(tpl,"{{duration}}",esc(ENVIRON["A_DUR"]));
tpl=rep(tpl,"{{server}}",esc(ENVIRON["A_HOST"]));
tpl=rep(tpl,"{{serverIp}}",esc(ENVIRON["A_SIP"]));
tpl=rep(tpl,"{{startedAt}}",esc(ENVIRON["A_STARTED"]));
tpl=rep(tpl,"{{outputTail}}",esc(ENVIRON["A_TAIL"]));
tpl=rep(tpl,"{{output}}",esc(ENVIRON["A_OUT"]));
printf "%s",tpl}')
  if curl -fsS -m 20 -X POST -H "X-CtrlOps-Status: $state" -H "X-CtrlOps-Exit-Code: $code" -H "X-CtrlOps-Job: $a_name" -H "X-CtrlOps-Server-Ip: $a_sip" -H 'Content-Type: application/json' --data "$a_body" 'https://example.com/hook' >/dev/null 2>&1; then a_ok=$((a_ok + 1)); printf '===== alert delivered - %s =====\n' 'webhook PagerDuty'; else a_bad="$a_bad,\"CH_HOOK\""; printf '===== alert failed - %s =====\n' 'webhook PagerDuty'; fi
  if curl -fsS -m 15 --get -H "X-CtrlOps-Status: $state" -H "X-CtrlOps-Exit-Code: $code" -H "X-CtrlOps-Job: $a_name" -H "X-CtrlOps-Server-Ip: $a_sip" -H 'Authorization: Bearer T' --data-urlencode "jobName=$a_name" --data-urlencode "status=$state" --data-urlencode "exitCode=$code" --data-urlencode "duration=$a_dur_s" --data-urlencode "server=$a_sname" --data-urlencode "serverIp=$a_sip" --data-urlencode "startedAt=$started_at" 'https://example.com/ping' >/dev/null 2>&1; then a_ok=$((a_ok + 1)); printf '===== alert delivered - %s =====\n' 'webhook Ping'; else a_bad="$a_bad,\"CH_GET\""; printf '===== alert failed - %s =====\n' 'webhook Ping'; fi
  a_delivery="$base/runs/JOBID.delivery.json"
  printf '{"jobId":"%s","at":"%s","delivered":%s,"failed":[%s]}\n' 'JOBID' "$finished_at" "$a_ok" "${a_bad#,}" > "$a_delivery.$$" && mv "$a_delivery.$$" "$a_delivery"
fi
  exit "$code"
} >> "$log" 2>&1
```

Exit-code → state: `75` → `skippedOverlap`, `124` → `timedOut`, `0` → `succeeded`, else `failed`. Log retention: before each run deletes all but the newest `i-1` logs (`tail -n +i`).

#### 5.6.2 Task script generator

- `taskType === "http"`: `#!/bin/sh\nexec curl --fail --silent --show-error --location --max-time <timeoutSeconds> -X <GET|POST>[ -H 'Content-Type: <contentType|application/json>'][ --data-raw '<requestBody>'] -- '<url>'\n` (header and body only for POST, body only if non-empty; all quoted with `v()`). Example: `exec curl --fail --silent --show-error --location --max-time 30 -X POST -H 'Content-Type: application/json' --data-raw '{"a":1}' -- 'https://example.com/x'`.
- otherwise (`shell` / `script`): `#!/bin/sh\n` + `command` with `\r\n` → `\n` + `\n`. For alerts `command` is the rendered alert script (which itself starts with `#!/bin/sh`; the duplicate shebang line is harmless).

### 5.7 Alert delivery block (runs on the server)

`deliveryBlock(job, channels)` returns `""` unless: at least one of `job.alertChannels` resolves to a local channel **and** a trigger is on (`failure || success || timeout || (match && trimmed alertPattern)`) **and** at least one resolved channel produces a non-empty snippet (Slack needs `config.webhookUrl`; Telegram needs `botToken` and `chatId`; webhook needs `config.endpoint`). Channel ids that are not in local storage are silently dropped (the UI warns, §5.12.3).

Generator rules:
- Trigger mapping: `succeeded → a_should = success?1:0`, `timedOut → timeout?1:0`, `failed|interrupted → failure?1:0`. If `match` and pattern non-empty: `if [ "$a_should" -eq 0 ] && grep -qE '<pattern>' "$log" 2>/dev/null; then a_should=1; a_matched=1; fi`, else the line `: # no output pattern trigger`.
- `a_name = v(job.name || "Cron job")`; `a_sname = v(serverName)` if set else `"$a_host"`; `a_sip = v(serverIp)` if set else `"$a_ip"`.
- If `alertTitle` (trimmed) is set: `succeeded` branch is `if [ "$a_matched" -eq 1 ]; then a_state='Recovered'; else a_state='Succeeded'; fi`, `failed` → `a_state='Alert'`, and `a_title=v(alertTitle)": $a_state on $a_sname ($a_sip)"`. Without alertTitle: `succeeded` → `'Succeeded'`, `failed` → `'Failed'`, `a_title="Cron job $a_state on $a_sname ($a_sip)"`.
- Each channel's success/failure suffix: `then a_ok=$((a_ok + 1)); printf '===== alert delivered - %s =====\n' '<type> <name>'; else a_bad="$a_bad,\"<idSanitized>\""; printf '===== alert failed - %s =====\n' '<type> <name>'; fi` where idSanitized strips `[^A-Za-z0-9_-]`.
- **Slack**: mentions mapped `@here→<!here>`, `@channel→<!channel>`, `@everyone→<!everyone>` (case-insensitive), others verbatim, joined with spaces, JSON-escaped, put in `"text"`; attachment `{color:$a_color, text:"*$a_title_json*\n\n*Job Name:* $a_name_json\n*Status:* $a_state\n\n*Log Details:*\n<3 backticks>$a_tail_json<3 backticks>", footer:"CtrlOps Cron", ts:$end_epoch}` (see the rendered sample for exact escaping); `curl -fsS -m 15 -H 'Content-Type: application/json' --data "$a_payload" '<webhookUrl>'`.
- **Telegram**: HTML message `<b>title</b>\n\n<b>Job Name:</b> name\n<b>Status:</b> state\n\n<b>Log Details:</b>\n<pre>tail</pre>` (HTML-escaped `& < >`), prefixed by `mentions.join(" ") + " "` if any; `curl -fsS -m 15 --data-urlencode 'chat_id=<chatId>' --data-urlencode 'parse_mode=HTML' --data-urlencode "text=..." 'https://api.telegram.org/bot<token>/sendMessage'`.
- **Webhook**: always adds headers `X-CtrlOps-Status: $state`, `X-CtrlOps-Exit-Code: $code`, `X-CtrlOps-Job: $a_name`, `X-CtrlOps-Server-Ip: $a_sip`, plus user headers with non-empty keys (`-H '<key>: <value>'`). GET → `curl -fsS -m 15 --get ... --data-urlencode jobName/status/exitCode/duration/server/serverIp/startedAt`. POST (default) → body = base64 of `bodyTemplate` decoded on the server and piped through the awk templater (tokens `{{jobName}} {{status}} {{exitCode}} {{duration}} {{server}} {{serverIp}} {{startedAt}} {{outputTail}} {{output}}`, values JSON-string-escaped; `{{status}}` is the raw state e.g. `failed`, `{{server}}` is `$a_sname`), then `curl -fsS -m 20 -X POST <headers> --data "$a_body" '<endpoint>'`.
- Finally writes `runs/<id>.delivery.json` = `{"jobId","at":"$finished_at","delivered":<a_ok>,"failed":[<ids>]}`.

Plain cron job sample (no alertTitle, success trigger on, no pattern, no server name/IP) — header portion differs like this:

```sh
# ---- alerts: evaluated and delivered on this server (works with the app closed) ----
a_should=0
a_matched=0
case "$state" in
  succeeded) a_should=1 ;;
  timedOut) a_should=1 ;;
  failed|interrupted) a_should=1 ;;
esac
: # no output pattern trigger
if [ "$a_should" -eq 1 ]; then
  a_ok=0
  a_bad=""
  a_name='nightly-db'
  a_tail=$(tail -n 20 "$log" 2>/dev/null)
  a_out=$(tail -n 200 "$log" 2>/dev/null)
  a_dur=$((end_epoch - start_epoch))
  a_dur_s=$(printf '%ss' "$a_dur")
  a_host=$(hostname 2>/dev/null || printf 'server')
  a_ip=$(hostname -I 2>/dev/null | awk '{print $1}')
  [ -n "$a_ip" ] || a_ip='unknown'
  a_sname="$a_host"
  a_sip="$a_ip"
  case "$state" in
    succeeded) a_color='#35b729'; a_state='Succeeded' ;;
    failed) a_color='#ef4444'; a_state='Failed' ;;
    interrupted) a_color='#ef4444'; a_state='Interrupted' ;;
    timedOut) a_color='#f59e0b'; a_state='Timed out' ;;
    *) a_color='#9ca3af'; a_state="$state" ;;
  esac
  a_title="Cron job $a_state on $a_sname ($a_sip)"
```

### 5.8 Alert template catalog

Groups (display order): `system` "System resources", `storage` "Storage", `services` "Services", `website` "Website and SSL", `security` "Security", `cron` "Cron jobs".

| id | group | icon | name | scriptId | schedule (preset) | label | summary | needsLogAccess |
|---|---|---|---|---|---|---|---|---|
| cpu-usage | system | Cpu | High CPU usage | ctrlops-alert-cpu-usage | minutes, interval 5 | Every 5 min | CPU stays above 85% for about 10 minutes. Includes the top processes. | |
| memory-usage | system | Memory | High memory usage | ctrlops-alert-memory-usage | minutes 5 | Every 5 min | Memory stays above 90% for about 10 minutes. Includes the biggest processes. | |
| swap-usage | system | Activity | Swap usage high | ctrlops-alert-swap-usage | minutes 5 | Every 5 min | Swap stays above 80%, the early sign that RAM has run out. | |
| oom-kill | system | Zap | Out-of-memory kill | ctrlops-alert-oom-kill | minutes 5 | Every 5 min | The kernel killed a process because memory ran out. | yes |
| disk-usage | storage | HardDrive | Disk space low | ctrlops-alert-disk-usage | minutes 30 | Every 30 min | A filesystem goes above 85%. Includes the largest folders. | |
| inode-usage | storage | Layers | Inodes running out | ctrlops-alert-inode-usage | hourly, minute 7 | Hourly | Inodes above 90%. New files fail even while disk space is free. | |
| backup-late | storage | Database | Backup failed or late | ctrlops-alert-backup-late | hourly, minute 17 | Hourly | Sends an alert when a backup fails or does not run on time. | |
| service-down | services | Server | Service stopped | ctrlops-alert-service-down | minutes 2 | Every 2 min | A systemd service you name stops running. Can restart it for you. | |
| failed-units | services | AlertTriangle | Failed systemd services | ctrlops-alert-failed-units | minutes 15 | Every 15 min | Any systemd unit enters the failed state. | |
| server-reboot | services | Refresh | Server rebooted | ctrlops-alert-server-reboot | minutes 5 | Every 5 min | The server restarted, planned or not. One alert per boot. | |
| website-down | website | Globe | Website down | ctrlops-alert-website-down | minutes 2 | Every 2 min | A URL stops returning 200, after 2 retries. Run it from another server to catch this one going down. | |
| ssl-expiry | website | ShieldCheck | SSL certificate expiring | ctrlops-alert-ssl-expiry | daily, hour 9, minute 0 | Daily 09:00 | Reminders 14, 7, 3 and 1 days before a certificate expires. | |
| ssh-brute-force | security | Shield | SSH brute force | ctrlops-alert-ssh-brute-force | minutes 10 | Every 10 min | 20 or more failed SSH logins between checks. Includes the top source IPs. | yes |
| cron-job-fails (kind `jobFail`) | cron | Clock | Cron job fails | — | — | Every run of the job | One of your own cron jobs fails, times out or prints a pattern you pick. | |

Each check script lives in the built-in Script Library (category "Server Alerts", `catalogVersion: 1`) with these variables (all `shellEscape: true`, i.e. substituted as single-quoted shell words):

| scriptId | variables (name: label, default) |
|---|---|
| cpu-usage | `thresholdPercent`: "CPU limit (%)", 85 · `sustainedChecks`: "Bad checks in a row before alerting", 2 |
| memory-usage | `thresholdPercent`: "Memory limit (%)", 90 · `sustainedChecks`, 2 |
| swap-usage | `thresholdPercent`: "Swap limit (%)", 80 · `sustainedChecks`, 2 |
| oom-kill | — |
| disk-usage | `thresholdPercent`: "Disk limit (%)", 85 · `mountPath`: "Mount path (or all)", "all" |
| inode-usage | `thresholdPercent`: "Inode limit (%)", 90 |
| service-down | `serviceName`: "Service name", "" (placeholder nginx) · `autoRestart`: "Auto-restart (yes or no)", "no" |
| failed-units / server-reboot / backup-late | — |
| website-down | `url`: "", placeholder https://example.com/health · `expectedStatus`: 200 · `retries`: 2 |
| ssl-expiry | `hostname`: "", placeholder example.com · `port`: 443 · `warningDays`: 14 |
| ssh-brute-force | `maxFailures`: 20 |

Script substitution: placeholders `/\{\{\s*([a-zA-Z_][a-zA-Z0-9_]*)\s*\}\}/g`; value empty/undefined → placeholder left as-is; else `'value'` with `'` → `'\''`. Field order in the form = order of first appearance in the script content.

Form field kinds (by variable name) and units: `thresholdPercent` percent "%", `sustainedChecks` count "checks", `mountPath` mount "path" (label "Mount path, or all"), `serviceName` service (label "Service name"), `autoRestart` yesNo (label "Restart it automatically", rendered as a Switch with text Yes/No), `url` url ("Website URL"), `expectedStatus` httpStatus ("Expected HTTP status"), `retries` retries "tries" ("Retries before alerting"), `hostname` host ("Hostname"), `port` port ("TLS port"), `warningDays` days "days" ("First warning"), `maxFailures` failures "logins" ("Failed logins before alerting"). Other names → kind text, label = variable label with trailing " (%)" removed.

Validation (trimmed; empty → "Required"):
- numeric kinds must match `/^\d+$/` and range: percent 1–100 "Enter a whole number from 1 to 100."; count 1–10 "Enter a whole number from 1 to 10."; httpStatus 100–599 "Enter an HTTP status from 100 to 599."; retries 0–10 "Enter a whole number from 0 to 10."; port 1–65535 "Enter a port from 1 to 65535."; days 1–365 "Enter a whole number of days from 1 to 365."; failures 1–10000 "Enter a whole number from 1 to 10000.".
- mount: `all` or `/^\/\S*$/` — "Use all, or an absolute path like /var."; service: `/^[A-Za-z0-9@._:-]+$/` — "Use the unit name, like nginx or nginx.service."; url: `/^https?:\/\/[^\s/?#]+\S*$/i` — "Enter a full URL that starts with http:// or https://."; host: `/^[A-Za-z0-9.-]+$/` — "Enter a host name like example.com, without https:// or a path."; yesNo: yes|no — "Pick yes or no.".
- Saved values: numeric kinds normalized via `String(Number(v))` (strip leading zeros); text trimmed.

Duplicate detection (one alert per key): key fields per template — cpu/memory/swap/inode: `[thresholdPercent]`; disk: `[mountPath, thresholdPercent]`; service-down: `[serviceName]`; website-down: `[url]`; ssl-expiry: `[hostname, port]`; ssh-brute-force: `[maxFailures]`; others: none (so they are single-instance, "not repeatable"). Comparison normalization: numbers strip leading zeros; serviceName drops trailing `.service` (case-insens.); hostname lowercased; mountPath trailing slashes removed (`""`→`/`), and `all` collides with any mount; url lowercases scheme+host and strips trailing `/`. If another job (same templateId, different id) matches all key fields → the **last key field** shows an error with an inline link:
- disk: `There is already an alert for <mount> at <n>%<" (paused)"?>. Pick another limit or` + link "edit that alert";
- single numeric key: `There is already an alert at <chip><(paused)>. Pick another limit or` + "edit that alert";
- otherwise: `<chip> already has an alert<(paused)>.` + "Edit that alert". Clicking opens that job in edit mode.

Chip / display name: disk `"<mount|all> · <n>%"`; ssl `"<host>"` + `":<port>"` when port ≠ 443; ssh `"<n>+ logins"`; threshold templates `"<n>%"`; others first key field. Alert display name/label = `"<template.name> · <chip>"` (or just name when no chip). This label is also the job `name` and `alertTitle`.

"Watching for" line per template: cpu `CPU above X% for N checks`; memory `Memory above X% for N checks`; swap `Swap above X% for N checks`; oom `Any process the kernel kills for memory`; disk `Disk above X% on <mount | "every mount" when all>`; inode `Inodes above X%`; service `<svc> not running[, restarts it]`; failed-units `Any systemd unit in the failed state`; backup `Any backup that fails or does not run on time`; reboot `Every boot of this server`; website `<url> must return <status>`; ssl `<host>, first warning <d> days before`; ssh `More than <n> failed SSH logins between checks`. jobFail: `Alerts when it fails, times out or prints the pattern` built from picked triggers (`failure→fails, timeout→times out, match→prints the pattern, success→succeeds`, "a, b or c"), or `No trigger picked yet`.

"Checks" window text (shown under the fields, label = schedule label lowercased): if schedule preset is minutes and `sustainedChecks` ≥ 1 → `Alerts once it stays above the limit for about <checks*interval> minutes.`; else per template: oom `Alerts on the first check after the kernel kills a process.`; disk `Alerts on the first check above the limit.`; inode `Alerts on the first check above the limit, on any filesystem.`; service `Alerts on the first check that finds it stopped[, and tries to restart it].`; failed-units `Alerts when a unit fails, and again when another one fails.`; backup `Alerts on the first check after a backup fails or becomes late, and again when another one does.`; reboot `Alerts once after each boot.`; website `Alerts when the URL still fails after N retry|retries, 5 seconds apart.`; ssl `Warns <d> days before expiry, then at 7, 3 and 1 days, and once it has expired.`; ssh `Alerts when a check finds more than <n> failed logins since the one before.`; fallback `Alerts on the first check above the limit.` (Invalid/empty field values fall back to defaults for this preview.)

"What the message looks like" sample: first line `"<template.name>: Alert on <serverName || "this server">"`, then template lines with `level = min(100, threshold+7)`:
cpu `CPU at L% (limit T%)` / `Load average and the top processes follow.`; memory `Memory at L% used (limit T%)` / `Swap use and the biggest processes follow.`; swap `Swap at L% used (limit T%)` / `The processes using the most swap follow.`; oom `The kernel killed node (pid 4121) because memory ran out` / `The kernel log lines follow.`; disk `Disk <mount or "/" when all> at L% (limit T%), 4 GiB free` / `The largest folders follow.`; inode `Inodes on / at L% used (limit T%)` / `The folders holding the most files follow.`; service `<svc|nginx> is not running (state: failed)[, restarted automatically and now running]` / `Its last log lines follow.`; failed-units `1 systemd unit failed: backup.service` / `Its last log lines follow.`; backup `Backup pgdata failed at 2026-10-28 03:00 UTC.` / `Backup site-files is late. The last good backup is from 2026-10-26 03:00 UTC.`; reboot `The server booted 2 minutes ago` / `The previous boot's last log lines follow.`; website `<url|https://example.com/health> returned 503 (expected <status|200>)` / `Attempts: <retries+1>, 5 s apart.`; ssl `The certificate for <host|example.com> expires in <d|14> days` / `Its issuer and expiry date follow.`; ssh `<max+12> failed SSH logins since the last check (limit <max>)` / `The top source IPs follow.`. jobFail sample: `<job name | "Cron job">: Failed on <server | "this server">\nExit code and the last lines of its output follow.`

### 5.9 Alert check scripts (verbatim)

Protocol between check script and wrapper:
- exit `0` = nothing to send; exit `1` = alert (state `failed` → triggers `failure`); exit `3` = setup problem (missing tool/permission, also `failed`, sent once); a line starting `CTRLOPS_RECOVERED` with exit 0 = recovery (matched by the job's `alertPattern` `^CTRLOPS_RECOVERED`, state shown "Recovered").
- State per incident is kept in `~/.local/share/ctrlops/cron/state/<CTRLOPS_JOB_ID>.<cksum(st_key)>` as `status count since last` (`status` ∈ `ok|pending|alert|event|setup`), read back by `inspect` as `ALERTSTATE:`.
- Each script below contains the line `# @ctrlops-alert-state`, which the app replaces (string replace, first occurrence) with the shared library text (`trimEnd()`ed) **before** variable substitution. `remind_minutes` and `checks` are fixed per script (shown in each).

#### Shared state library (`# @ctrlops-alert-state` is replaced by this block, `trimEnd()`ed)

```sh
# ---- CtrlOps alert state: one alert per incident, a reminder while it lasts, one recovery ----
# The cron job alerts when this script exits non-zero, and on a line starting with
# CTRLOPS_RECOVERED. Everything else exits 0, so a problem that lasts an hour sends
# one alert (plus reminders), not one message per run.
# Expects: st_key (what is watched), checks (bad runs before alerting), remind_minutes.
st_dir="${HOME:-/tmp}/.local/share/ctrlops/cron/state"
mkdir -p "$st_dir" 2>/dev/null
st_name=$(printf '%s' "$st_key" | cksum | cut -d' ' -f1)
case "${CTRLOPS_JOB_ID:-}" in
  ''|*[!A-Za-z0-9_-]*) st_file="$st_dir/$st_name" ;;
  *) st_file="$st_dir/$CTRLOPS_JOB_ID.$st_name" ;;
esac
st_status=ok
st_count=0
st_since=0
st_last=0
[ -r "$st_file" ] && read -r st_status st_count st_since st_last < "$st_file"
is_whole() { case "$1" in ''|*[!0-9]*) return 1 ;; esac; return 0; }
is_whole "$st_count" || st_count=0
is_whole "$st_since" || st_since=0
is_whole "$st_last" || st_last=0
st_now=$(date +%s)
st_save() { printf '%s %s %s %s\n' "$1" "$2" "$3" "$4" > "$st_file"; }
cursor_get() { cat "$st_file.cursor" 2>/dev/null; }
cursor_set() { printf '%s\n' "$1" > "$st_file.cursor"; }
minutes_since() { printf '%s' "$(( (st_now - $1) / 60 ))"; }
show_details() { :; }

# A tool or permission is missing: alert once, then stay quiet until it is fixed.
setup_fail() {
  if [ "$st_status" = setup ]; then
    printf 'CTRLOPS_SETUP: %s (already alerted)\n' "$1"
    exit 0
  fi
  st_save setup 0 0 "$st_now"
  printf 'CTRLOPS_SETUP: %s\n' "$1"
  exit 3
}

# Ongoing condition is bad (CPU high, disk full, service down).
report_bad() {
  st_count=$((st_count + 1))
  case "$st_status" in pending|alert) ;; *) st_since=$st_now ;; esac
  if [ "$st_status" = alert ]; then
    if [ $((st_now - st_last)) -lt $((remind_minutes * 60)) ]; then
      st_save alert "$st_count" "$st_since" "$st_last"
      printf 'Still: %s (already alerted, next reminder after %s min)\n' "$1" "$remind_minutes"
      exit 0
    fi
    st_save alert "$st_count" "$st_since" "$st_now"
    printf 'STILL: %s for %s min\n' "$1" "$(minutes_since "$st_since")"
    show_details
    exit 1
  fi
  if [ "$st_count" -lt "$checks" ]; then
    st_save pending "$st_count" "$st_since" 0
    printf 'Watching: %s (check %s of %s before alerting)\n' "$1" "$st_count" "$checks"
    exit 0
  fi
  st_save alert "$st_count" "$st_since" "$st_now"
  printf 'ALERT: %s\n' "$1"
  show_details
  exit 1
}

# Ongoing condition is fine. Sends one recovery message if it was alerting.
report_ok() {
  if [ "$st_status" = alert ]; then
    st_save ok 0 0 0
    printf 'CTRLOPS_RECOVERED: %s (was a problem for %s min)\n' "$1" "$(minutes_since "$st_since")"
    exit 0
  fi
  st_save ok 0 0 0
  printf 'OK: %s\n' "$1"
  exit 0
}

# One-off event (OOM kill, reboot, login burst). No recovery message; repeats
# inside remind_minutes are logged but not sent again.
report_event() {
  if [ "$st_last" -gt 0 ] && [ $((st_now - st_last)) -lt $((remind_minutes * 60)) ]; then
    printf 'Again: %s (alerted %s min ago, not sending again yet)\n' "$1" "$(minutes_since "$st_last")"
    exit 0
  fi
  st_save event 0 "$st_now" "$st_now"
  printf 'ALERT: %s\n' "$1"
  show_details
  exit 1
}

# Nothing happened since the last check.
report_quiet() {
  [ "$st_status" = setup ] && st_save ok 0 0 "$st_last"
  printf 'OK: %s\n' "$1"
  exit 0
}

# journalctl exists and this user can actually read the system journal.
journal_readable() {
  command -v journalctl >/dev/null 2>&1 || return 1
  j_probe=$(journalctl -n 1 -q --no-pager "$@" 2>&1) || return 1
  case "$j_probe" in *'insufficient permissions'*|*'No journal files'*|*'not seeing messages'*) return 1 ;; esac
  return 0
}
log_access_hint="run the job as root, or add $(id -un 2>/dev/null || printf 'this user') to the adm and systemd-journal groups"
# ---- end CtrlOps alert state ----
```

#### `ctrlops-alert-cpu-usage`

```sh
#!/bin/sh
# High CPU usage: alerts when CPU stays above the limit for several checks in a row.
set -u
threshold={{thresholdPercent}}
checks={{sustainedChecks}}
remind_minutes=60
st_key="cpu-usage"
# @ctrlops-alert-state
is_whole "$threshold" || setup_fail "thresholdPercent must be a whole number, got: $threshold"
is_whole "$checks" && [ "$checks" -ge 1 ] || setup_fail "sustainedChecks must be 1 or more, got: $checks"
[ -r /proc/stat ] || setup_fail "/proc/stat is not readable. This template needs a Linux server"

cpu_sample() { awk '/^cpu / { idle = $5 + $6; total = 0; for (i = 2; i <= NF; i++) total += $i; print total, idle; exit }' /proc/stat; }
set -- $(cpu_sample)
total_a=$1
idle_a=$2
sleep 5
set -- $(cpu_sample)
total_delta=$(($1 - total_a))
idle_delta=$(($2 - idle_a))
[ "$total_delta" -gt 0 ] || setup_fail "Could not sample CPU time from /proc/stat"
usage=$(( 100 * (total_delta - idle_delta) / total_delta ))
cores=$(grep -c '^processor' /proc/cpuinfo 2>/dev/null)
load=$(cut -d' ' -f1-3 /proc/loadavg 2>/dev/null)

show_details() {
  printf 'Load average (1, 5, 15 min): %s on %s cores\n' "$load" "${cores:-?}"
  printf 'Top processes by CPU:\n'
  if ps -eo pid,pcpu,pmem,comm --sort=-pcpu >/dev/null 2>&1; then
    ps -eo pid,pcpu,pmem,comm --sort=-pcpu | head -n 6
  else
    top -b -n 1 2>/dev/null | head -n 12
  fi
}

summary="CPU at ${usage}% (limit ${threshold}%)"
[ "$usage" -ge "$threshold" ] && report_bad "$summary"
report_ok "$summary"
```

#### `ctrlops-alert-memory-usage`

```sh
#!/bin/sh
# High memory usage: alerts when used memory (excluding reclaimable cache) stays above the limit.
set -u
threshold={{thresholdPercent}}
checks={{sustainedChecks}}
remind_minutes=60
st_key="memory-usage"
# @ctrlops-alert-state
is_whole "$threshold" || setup_fail "thresholdPercent must be a whole number, got: $threshold"
is_whole "$checks" && [ "$checks" -ge 1 ] || setup_fail "sustainedChecks must be 1 or more, got: $checks"
[ -r /proc/meminfo ] || setup_fail "/proc/meminfo is not readable. This template needs a Linux server"

mem_total=$(awk '/^MemTotal:/ { print $2 }' /proc/meminfo)
mem_available=$(awk '/^MemAvailable:/ { print $2 }' /proc/meminfo)
[ -n "$mem_available" ] || mem_available=$(awk '/^(MemFree|Buffers|Cached):/ { sum += $2 } END { print sum }' /proc/meminfo)
is_whole "$mem_total" && [ "$mem_total" -gt 0 ] || setup_fail "Could not read MemTotal from /proc/meminfo"
used_kb=$((mem_total - mem_available))
usage=$(( 100 * used_kb / mem_total ))

show_details() {
  awk '/^(SwapTotal|SwapFree):/ { v[$1] = $2 } END { if (v["SwapTotal:"] > 0) printf "Swap used: %d of %d MiB\n", (v["SwapTotal:"] - v["SwapFree:"]) / 1024, v["SwapTotal:"] / 1024; else print "Swap: none configured" }' /proc/meminfo
  printf 'Top processes by memory:\n'
  if ps -eo pid,rss,pmem,comm --sort=-rss >/dev/null 2>&1; then
    ps -eo pid,rss,pmem,comm --sort=-rss | head -n 6 | awk 'NR == 1 { print "  PID   MiB %MEM COMMAND"; next } { printf "%5s %5d %4s %s\n", $1, $2 / 1024, $3, $4 }'
  else
    top -b -n 1 2>/dev/null | head -n 12
  fi
}

summary="Memory at ${usage}% used (limit ${threshold}%): $((used_kb / 1024)) of $((mem_total / 1024)) MiB"
[ "$usage" -ge "$threshold" ] && report_bad "$summary"
report_ok "$summary"
```

#### `ctrlops-alert-swap-usage`

```sh
#!/bin/sh
# Swap usage high: sustained swap use means RAM ran out and the server is slowing down.
set -u
threshold={{thresholdPercent}}
checks={{sustainedChecks}}
remind_minutes=60
st_key="swap-usage"
# @ctrlops-alert-state
is_whole "$threshold" || setup_fail "thresholdPercent must be a whole number, got: $threshold"
is_whole "$checks" && [ "$checks" -ge 1 ] || setup_fail "sustainedChecks must be 1 or more, got: $checks"
[ -r /proc/meminfo ] || setup_fail "/proc/meminfo is not readable. This template needs a Linux server"

swap_total=$(awk '/^SwapTotal:/ { print $2 }' /proc/meminfo)
swap_free=$(awk '/^SwapFree:/ { print $2 }' /proc/meminfo)
is_whole "$swap_total" && [ "$swap_total" -gt 0 ] || report_ok "No swap configured on this server"
used_kb=$((swap_total - swap_free))
usage=$(( 100 * used_kb / swap_total ))

show_details() {
  printf 'Top processes in swap:\n'
  for status_file in /proc/[0-9]*/status; do
    awk '/^Name:/ { name = $2 } /^VmSwap:/ { if ($2 > 0) print $2, name }' "$status_file" 2>/dev/null
  done | sort -rn | head -n 5 | awk '{ printf "  %6d MiB  %s\n", $1 / 1024, $2 }'
}

summary="Swap at ${usage}% used (limit ${threshold}%): $((used_kb / 1024)) of $((swap_total / 1024)) MiB"
[ "$usage" -ge "$threshold" ] && report_bad "$summary"
report_ok "$summary"
```

#### `ctrlops-alert-oom-kill`

```sh
#!/bin/sh
# Out-of-memory kill: alerts when the kernel killed a process because memory ran out.
set -u
checks=1
remind_minutes=15
st_key="oom-kill"
# @ctrlops-alert-state
last=$(cursor_get)

if journal_readable -k; then
  cursor_set "$st_now"
  is_whole "$last" || report_quiet "Watching the kernel log for out-of-memory kills from now on"
  kills=$(journalctl -k -q --no-pager --since "@$last" 2>/dev/null | grep -i 'killed process')
elif dmesg >/dev/null 2>&1; then
  all_kills=$(dmesg 2>/dev/null | grep -i 'killed process')
  count=$(printf '%s' "$all_kills" | grep -c .)
  cursor_set "d$count"
  case "$last" in d*) previous=${last#d} ;; *) report_quiet "Watching dmesg for out-of-memory kills from now on" ;; esac
  is_whole "$previous" && [ "$previous" -le "$count" ] || previous=0
  kills=$(printf '%s\n' "$all_kills" | tail -n $((count - previous)))
else
  setup_fail "Cannot read the kernel log: $log_access_hint"
fi

[ -n "$kills" ] || report_quiet "No out-of-memory kills since the last check"
kill_count=$(printf '%s\n' "$kills" | grep -c .)
victims=$(printf '%s\n' "$kills" | sed -n 's/.*[Kk]illed process [0-9]* (\([^)]*\)).*/\1/p' | sort -u | tr '\n' ' ')

show_details() {
  printf 'Kernel log:\n'
  printf '%s\n' "$kills" | tail -n 5
  if command -v free >/dev/null 2>&1; then free -m; fi
}

report_event "Out-of-memory killer stopped $kill_count process(es): ${victims:-unknown}"
```

#### `ctrlops-alert-disk-usage`

```sh
#!/bin/sh
# Disk space low: alerts when any real filesystem (or the chosen mount) crosses the limit.
set -u
threshold={{thresholdPercent}}
mount_path={{mountPath}}
checks=1
remind_minutes=360
st_key="disk-usage $mount_path"
# @ctrlops-alert-state
is_whole "$threshold" || setup_fail "thresholdPercent must be a whole number, got: $threshold"

# "percent free-KiB mount" per real filesystem; skips tmpfs, snaps, overlays and /run, /dev, /sys, /proc.
disk_rows() {
  if [ "$mount_path" = all ]; then df -P 2>/dev/null; else df -P "$mount_path" 2>/dev/null; fi | awk '
    NR > 1 && $1 !~ /^(tmpfs|devtmpfs|overlay|squashfs|udev|none|shm|efivarfs)$/ && $6 !~ /^\/(snap|run|dev|sys|proc)(\/|$)/ {
      gsub(/%/, "", $5); print $5, $4, $6
    }'
}
rows=$(disk_rows)
[ -n "$rows" ] || setup_fail "Could not read disk usage for: $mount_path"
set -- $(printf '%s\n' "$rows" | sort -rn | head -n 1)
worst_percent=$1
worst_free_kb=$2
worst_mount=$3

show_details() {
  printf 'Filesystems over %s%%:\n' "$threshold"
  printf '%s\n' "$rows" | awk -v limit="$threshold" '$1 >= limit { printf "  %s at %s%% (%.1f GiB free)\n", $3, $1, $2 / 1048576 }'
  printf 'Largest folders on %s:\n' "$worst_mount"
  limit_time=""
  command -v timeout >/dev/null 2>&1 && limit_time="timeout 30"
  $limit_time du -x -k -d 1 "$worst_mount" 2>/dev/null | sort -rn | sed -n '2,6p' | awk '{ printf "  %6.1f GiB  %s\n", $1 / 1048576, $2 }'
}

summary="Disk $worst_mount at ${worst_percent}% (limit ${threshold}%), $((worst_free_kb / 1048576)) GiB free"
[ "$worst_percent" -ge "$threshold" ] && report_bad "$summary"
report_ok "$summary"
```

#### `ctrlops-alert-inode-usage`

```sh
#!/bin/sh
# Inodes running out: new files fail once a filesystem runs out of inodes, even with space free.
set -u
threshold={{thresholdPercent}}
checks=1
remind_minutes=360
st_key="inode-usage"
# @ctrlops-alert-state
is_whole "$threshold" || setup_fail "thresholdPercent must be a whole number, got: $threshold"

# "percent mount" per real filesystem that reports inode usage (btrfs and some xfs show "-").
rows=$(df -P -i 2>/dev/null | awk '
  NR > 1 && $5 ~ /^[0-9]+%$/ && $1 !~ /^(tmpfs|devtmpfs|overlay|squashfs|udev|none|shm|efivarfs)$/ && $6 !~ /^\/(snap|run|dev|sys|proc)(\/|$)/ {
    gsub(/%/, "", $5); print $5, $6
  }')
[ -n "$rows" ] || report_ok "No filesystem reports inode usage"
set -- $(printf '%s\n' "$rows" | sort -rn | head -n 1)
worst_percent=$1
worst_mount=$2

show_details() {
  printf 'Filesystems over %s%% inodes used:\n' "$threshold"
  printf '%s\n' "$rows" | awk -v limit="$threshold" '$1 >= limit { printf "  %s at %s%%\n", $2, $1 }'
  printf 'Folders holding the most files on %s:\n' "$worst_mount"
  limit_time=""
  command -v timeout >/dev/null 2>&1 && limit_time="timeout 30"
  $limit_time find "$worst_mount" -xdev -type f 2>/dev/null | awk -F/ 'NF > 3 { print "/" $2 "/" $3 }' | sort | uniq -c | sort -rn | head -n 5
}

summary="Inodes on $worst_mount at ${worst_percent}% used (limit ${threshold}%)"
[ "$worst_percent" -ge "$threshold" ] && report_bad "$summary"
report_ok "$summary"
```

#### `ctrlops-alert-service-down`

```sh
#!/bin/sh
# Service stopped: alerts when a systemd service is not running, and can restart it.
set -u
service={{serviceName}}
auto_restart={{autoRestart}}
checks=1
remind_minutes=60
st_key="service-down $service"
# @ctrlops-alert-state
command -v systemctl >/dev/null 2>&1 || setup_fail "systemctl not found. This template needs a systemd server"
case "$auto_restart" in yes|no) ;; *) setup_fail "autoRestart must be yes or no, got: $auto_restart" ;; esac
case "$(systemctl show -p LoadState "$service" 2>/dev/null)" in
  *not-found*|'') setup_fail "No systemd service named $service on this server" ;;
esac

state=$(systemctl is-active "$service" 2>/dev/null)
[ "$state" = active ] && report_ok "$service is running"

restart_note=""
if [ "$auto_restart" = yes ]; then
  if [ "$(id -u)" = 0 ]; then
    systemctl restart "$service" >/dev/null 2>&1
  elif sudo -n true >/dev/null 2>&1; then
    sudo -n systemctl restart "$service" >/dev/null 2>&1
  else
    restart_note=", auto-restart skipped: needs root or passwordless sudo"
  fi
  if [ -z "$restart_note" ]; then
    sleep 3
    if [ "$(systemctl is-active "$service" 2>/dev/null)" = active ]; then restart_note=", restarted automatically and now running"; else restart_note=", auto-restart did not bring it back"; fi
  fi
fi

show_details() {
  printf 'Last log lines for %s:\n' "$service"
  journalctl -u "$service" -n 10 -q --no-pager 2>/dev/null || systemctl status "$service" -n 10 --no-pager 2>/dev/null | tail -n 10
}

report_bad "$service is ${state:-unknown}${restart_note}"
```

#### `ctrlops-alert-failed-units`

```sh
#!/bin/sh
# Failed systemd services: alerts when any unit enters the failed state, and again when a new one fails.
set -u
checks=1
remind_minutes=360
st_key="failed-units"
# @ctrlops-alert-state
command -v systemctl >/dev/null 2>&1 || setup_fail "systemctl not found. This template needs a systemd server"

failed=$(systemctl list-units --state=failed --no-legend --plain 2>/dev/null | awk '{ print $1 }' | grep . | sort)
previous=$(cursor_get)
cursor_set "$(printf '%s' "$failed" | tr '\n' ' ')"
[ -n "$failed" ] || report_ok "No failed systemd units"

count=$(printf '%s\n' "$failed" | grep -c .)
names=$(printf '%s' "$failed" | tr '\n' ' ')
# A different set of failed units is a new incident: alert now instead of waiting for the reminder.
[ "$st_status" = alert ] && [ "$names" != "$previous" ] && st_status=ok

show_details() {
  for unit in $failed; do
    printf '%s: %s\n' "$unit" "$(journalctl -u "$unit" -n 1 -q --no-pager 2>/dev/null | cut -c1-200)"
  done
}

report_bad "$count failed systemd unit(s): $names"
```

#### `ctrlops-alert-server-reboot`

```sh
#!/bin/sh
# Server rebooted: alerts once per boot so crashes and surprise restarts never go unnoticed.
set -u
checks=1
remind_minutes=0
st_key="server-reboot"
# @ctrlops-alert-state
boot_time=$(awk '/^btime/ { print $2 }' /proc/stat 2>/dev/null)
is_whole "$boot_time" || setup_fail "Could not read the boot time from /proc/stat. This template needs a Linux server"

previous=$(cursor_get)
cursor_set "$boot_time"
is_whole "$previous" || report_quiet "Recorded the current boot time, watching for reboots from now on"
# The kernel can report btime a second apart between reads; only a real jump is a reboot.
[ $((boot_time - previous)) -gt 60 ] || report_quiet "No reboot since the last check"

show_details() {
  printf 'Up for %s min\n' "$(( (st_now - boot_time) / 60 ))"
  if journal_readable; then
    printf 'Last lines before the reboot:\n'
    journalctl -b -1 -n 5 -q --no-pager 2>/dev/null | cut -c1-200
  fi
  return 0
}

report_event "Server rebooted at $(date -d "@$boot_time" '+%Y-%m-%d %H:%M' 2>/dev/null || printf 'boot epoch %s' "$boot_time")"
```

#### `ctrlops-alert-website-down`

```sh
#!/bin/sh
# Website down: alerts when a URL stops returning the expected status, after retries.
set -u
url={{url}}
expected={{expectedStatus}}
retries={{retries}}
checks=1
remind_minutes=30
st_key="website-down $url"
# @ctrlops-alert-state
command -v curl >/dev/null 2>&1 || setup_fail "curl is not installed on this server"
is_whole "$retries" || setup_fail "retries must be a whole number, got: $retries"

error_file=$(mktemp 2>/dev/null || printf '/tmp/ctrlops-website-%s' "$$")
attempt=0
while :; do
  attempt=$((attempt + 1))
  result=$(curl --silent --show-error --location --output /dev/null --max-time 20 --write-out '%{http_code} %{time_total}' -- "$url" 2>"$error_file")
  code=${result%% *}
  seconds=${result#* }
  [ "$code" = "$expected" ] && break
  [ "$attempt" -gt "$retries" ] && break
  sleep 5
done
error_text=$(head -c 300 "$error_file" 2>/dev/null)
rm -f "$error_file"

[ "$code" = "$expected" ] && report_ok "$url returned $code in ${seconds}s"

show_details() {
  printf 'Attempts: %s, 5 s apart\n' "$attempt"
  [ -n "$error_text" ] && printf 'Error: %s\n' "$error_text"
  return 0
}

report_bad "$url returned ${code:-no response} (expected $expected)"
```

#### `ctrlops-alert-ssl-expiry`

```sh
#!/bin/sh
# SSL certificate expiring: reminds as expiry gets closer (warning window, 7, 3, 1 days, expired).
set -u
host={{hostname}}
port={{port}}
warning_days={{warningDays}}
checks=1
remind_minutes=1380
st_key="ssl-expiry $host $port"
# @ctrlops-alert-state
command -v openssl >/dev/null 2>&1 || setup_fail "openssl is not installed on this server"
is_whole "$warning_days" || setup_fail "warningDays must be a whole number, got: $warning_days"

certificate=$(openssl s_client -connect "$host:$port" -servername "$host" </dev/null 2>/dev/null | openssl x509 -outform PEM 2>/dev/null)
[ -n "$certificate" ] || report_bad "Could not read a TLS certificate from $host:$port"
expires=$(printf '%s\n' "$certificate" | openssl x509 -noout -enddate | cut -d= -f2-)
issuer=$(printf '%s\n' "$certificate" | openssl x509 -noout -issuer | sed 's/^issuer= *//')
expires_epoch=$(date -d "$expires" +%s 2>/dev/null)
days_left=""
is_whole "$expires_epoch" && days_left=$(( (expires_epoch - st_now) / 86400 ))

# Smallest reminder stage the certificate has reached.
stage=""
for days in 0 1 3 7 "$warning_days"; do
  [ "$days" -le "$warning_days" ] || continue
  if ! printf '%s\n' "$certificate" | openssl x509 -noout -checkend $((days * 86400)) >/dev/null 2>&1; then stage=$days; break; fi
done
[ -n "$stage" ] || { cursor_set ""; report_ok "Certificate for $host valid until $expires${days_left:+ ($days_left days left)}"; }

# Each new stage alerts once; the same stage stays quiet until the daily reminder.
[ "$(cursor_get)" != "$stage" ] && st_status=ok
cursor_set "$stage"

show_details() {
  printf 'Expires: %s\nIssuer: %s\n' "$expires" "$issuer"
  printf 'Renew it (for example: certbot renew) and reload the web server.\n'
}

if [ "$stage" = 0 ]; then report_bad "Certificate for $host has EXPIRED ($expires)"; fi
report_bad "Certificate for $host expires in ${days_left:-under $stage} days"
```

#### `ctrlops-alert-backup-late`

```sh
#!/bin/sh
# Backup failed or late (Docker topic 12 12-41, 12-51, 12-52; B4, B25): reads the backups of this login and of root
# (when this login can read them). Alerts when the last run of a backup failed, or when an enabled backup had no good
# run for its lateAfter (red wins); one recovery message when they are good again. Reads files only; changes nothing.
set -u
checks=1
remind_minutes=720
st_key="backup-late"
# @ctrlops-alert-state
me=$(id -un 2>/dev/null) || me="this user"
user_root="${HOME:-/nonexistent}/.local/share/ctrlops/backups"
sys_root=/var/lib/ctrlops/backups

# A JSON file → one "path<TAB>value" line per scalar outside arrays (source.name, lateAfter …). No jq on most servers.
json_flat() {
  awk 'BEGIN { RS = "\001" }
  function emit(v,   p, j) { p = ""; for (j = 1; j <= d; j++) { if (arr[j]) return; p = p (j > 1 ? "." : "") key[j] } print p "\t" v }
  { s = $0; n = length(s); d = 0; want = 0
    for (i = 1; i <= n; i++) {
      c = substr(s, i, 1)
      if (c == "{") { d++; arr[d] = 0; key[d] = ""; want = 1; continue }
      if (c == "[") { d++; arr[d] = 1; key[d] = ""; want = 0; continue }
      if (c == "}" || c == "]") { d--; continue }
      if (c == ":") { want = 0; continue }
      if (c == ",") { if (!arr[d]) want = 1; continue }
      if (c == " " || c == "\t" || c == "\r" || c == "\n") continue
      if (c == "\"") {
        v = ""; i++
        while (i <= n) { c = substr(s, i, 1); if (c == "\\") { v = v substr(s, i + 1, 1); i += 2; continue } if (c == "\"") break; v = v c; i++ }
        if (want) key[d] = v; else emit(v)
        continue
      }
      v = c
      while (i < n) { c = substr(s, i + 1, 1); if (c == "," || c == "}" || c == "]" || c == " " || c == "\n" || c == "\r" || c == "\t") break; v = v c; i++ }
      emit(v)
    } }' "$1" 2>/dev/null
}
jval() { printf '%s\n' "$1" | awk -F '\t' -v k="$2" '$1 == k { print $2; exit }'; }

# Seconds since 1970 from epoch seconds / ms or an ISO time in UTC (2026-10-28T03:00:12Z); empty when unknown.
to_epoch() {
  case "$1" in
    ''|null) return 0 ;;
    *[!0-9]*) ;;
    *) if [ ${#1} -gt 11 ]; then printf '%s' $(($1 / 1000)); else printf '%s' "$1"; fi; return 0 ;;
  esac
  set -- $(printf '%s' "$1" | sed -n 's/^\([0-9]\{4\}\)-\([0-9]\{2\}\)-\([0-9]\{2\}\)[T ]\([0-9]\{2\}\):\([0-9]\{2\}\):\([0-9]\{2\}\).*$/\1 \2 \3 \4 \5 \6/p')
  [ $# -eq 6 ] || return 0
  y=$1; m=${2#0}; dd=${3#0}; hh=${4#0}; mi=${5#0}; ss=${6#0}
  [ "$m" -le 2 ] && y=$((y - 1))
  era=$((y / 400)); yoe=$((y - era * 400)); doy=$(((153 * ((m + 9) % 12) + 2) / 5 + dd - 1))
  printf '%s' $((((era * 146097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719468) * 86400) + hh * 3600 + mi * 60 + ss))
}
fmt_time() {
  [ -n "$1" ] || { printf 'an unknown time'; return 0; }
  date -u -d "@$1" '+%Y-%m-%d %H:%M UTC' 2>/dev/null || date -u -r "$1" '+%Y-%m-%d %H:%M UTC' 2>/dev/null || printf '%s' "$1"
}
can_list() { [ ! -e "$1" ] || { [ -r "$1" ] && [ -x "$1" ]; }; }

keys=""
lines=""
names=""
cant=0
add() { keys="$keys $1"; lines="$lines$2
"; }
for R in "$user_root" "$sys_root"; do
  [ -d "$R" ] || continue
  can_list "$R" && can_list "$R/jobs" && can_list "$R/status" || { cant=1; continue; }
  for f in "$R"/jobs/*/job.json; do
    [ -f "$f" ] || continue
    [ -r "$f" ] || { cant=1; continue; }
    j=$(json_flat "$f")
    id=$(jval "$j" id)
    case "$id" in ''|*[!0-9a-f]*) continue ;; esac
    name=$(jval "$j" name); [ -n "$name" ] || name=$(jval "$j" source.name); [ -n "$name" ] || name=$(jval "$j" source.path); [ -n "$name" ] || name=$id
    names="$names$id	$name
"
    [ "$(jval "$j" enabled)" = true ] || continue
    s="$R/status/$id.last.json"
    st=""; at=""; good=""
    if [ -e "$s" ]; then
      [ -r "$s" ] || { cant=1; continue; }
      l=$(json_flat "$s")
      st=$(jval "$l" status); at=$(jval "$l" finishedAt); [ -n "$at" ] || at=$(jval "$l" startedAt); good=$(jval "$l" lastSuccessAt)
    fi
    case "$st" in failed|partial) add "$id:failed" "Backup $name failed at $(fmt_time "$(to_epoch "$at")")."; continue ;; esac
    late=$(jval "$j" lateAfter)
    is_whole "$late" && [ "$late" -gt 0 ] || continue
    [ -e "$R/jobs/$id/current" ] && continue
    ref=$(to_epoch "$good"); since=$ref; [ -n "$since" ] || since=$(to_epoch "$(jval "$j" createdAt)")
    [ -n "$since" ] && [ $((st_now - since)) -gt "$late" ] || continue
    if [ -n "$ref" ]; then add "$id:late" "Backup $name is late. The last good backup is from $(fmt_time "$ref")."
    else add "$id:late" "Backup $name is late. There is no good backup yet."; fi
  done
done
[ "$cant" = 0 ] || setup_fail "The alert cannot read the backup status as $me."

previous=$(cursor_get)
cursor_set "$keys"
if [ -z "$keys" ]; then
  back=""
  for t in $previous; do
    n=$(printf '%s' "$names" | awk -F '\t' -v k="${t%%:*}" '$1 == k { print $2; exit }')
    [ -n "$n" ] && back="$back Backup $n is good again."
  done
  [ -n "$back" ] || back=" No backup failed or is late."
  report_ok "${back# }"
fi
# A backup that is newly bad is a new incident: alert now instead of waiting for the reminder.
for t in $keys; do case " $previous " in *" $t "*) ;; *) [ "$st_status" = alert ] && st_status=ok ;; esac; done
report_bad "$(printf '%s' "$lines" | tr '\n' ' ' | sed 's/ *$//')"
```

#### `ctrlops-alert-ssh-brute-force`

```sh
#!/bin/sh
# SSH brute force: alerts when failed SSH logins since the last check go over the limit.
set -u
max_failures={{maxFailures}}
checks=1
remind_minutes=60
st_key="ssh-brute-force"
# @ctrlops-alert-state
is_whole "$max_failures" || setup_fail "maxFailures must be a whole number, got: $max_failures"
pattern='Failed password|Failed publickey|Invalid user|authentication failure|maximum authentication attempts'
last=$(cursor_get)

if journal_readable _COMM=sshd; then
  cursor_set "j$st_now"
  case "$last" in j*) since=${last#j} ;; *) report_quiet "Watching SSH logins from now on" ;; esac
  window=$(( (st_now - since) / 60 ))
  failures=$(journalctl _COMM=sshd -q --no-pager --since "@$since" 2>/dev/null | grep -E "$pattern")
else
  log_file=""
  for candidate in /var/log/auth.log /var/log/secure; do [ -r "$candidate" ] && log_file=$candidate && break; done
  [ -n "$log_file" ] || setup_fail "Cannot read SSH logs: $log_access_hint"
  lines=$(wc -l < "$log_file" | tr -d ' ')
  cursor_set "f$lines $st_now"
  case "$last" in f*) set -- ${last#f} ;; *) report_quiet "Watching $log_file from now on" ;; esac
  previous=${1:-0}
  window=$(( (st_now - ${2:-$st_now}) / 60 ))
  # The log rotated: count the new file from the top.
  [ "$previous" -le "$lines" ] || previous=0
  failures=$(tail -n $((lines - previous)) "$log_file" | grep -E "$pattern")
fi

count=$(printf '%s' "$failures" | grep -c .)
[ "$count" -ge "$max_failures" ] || report_quiet "$count failed SSH logins in the last $window min (limit $max_failures)"

show_details() {
  printf 'Top source IPs:\n'
  printf '%s\n' "$failures" | grep -oE 'from [0-9a-fA-F:.]+' | awk '{ print $2 }' | sort | uniq -c | sort -rn | head -n 5
  if command -v fail2ban-client >/dev/null 2>&1; then printf 'fail2ban is installed\n'; else printf 'fail2ban is not installed. Consider it to ban repeat offenders automatically.\n'; fi
}

report_event "$count failed SSH logins in the last $window min (limit $max_failures)"
```


### 5.10 Building / saving an alert job

**New template alert baseline** (before user values):

```js
{ id: uuid(), name: template.name, templateId: template.id, alertTitle: template.name,
  taskType: "script", scriptId: template.scriptId, ...template.schedule,   // e.g. {schedulePreset:"minutes", interval:5}
  timeoutSeconds: 180, overlapPolicy: "skip", alertChannels: [],
  alertTriggers: { failure: true, success: false, timeout: true, match: true },
  alertPattern: "^CTRLOPS_RECOVERED" }
```

Global job defaults merged underneath (Cron defaults): `{ name:"", enabled:true, schedulePreset:"daily", minute:0, hour:2, interval:5, weekday:1, monthday:1, customExpression:"0 2 * * *", taskType:"shell", command:"", scriptId:"", scriptName:"", scriptCategory:"", scriptValues:{}, httpMethod:"GET", url:"", requestBody:"", contentType:"application/json", timeoutSeconds:3600, overlapPolicy:"skip", logRetentionRuns:14, alertChannels:[], alertTriggers:{failure:true, success:false, timeout:true, match:false}, alertPattern:"" }`.

**Save (template alert)**: `label = alertLabel(template, values)`; `enabled = editing ? baseJob.enabled : true`; build job = `{...defaults, ...baseJob, scriptValues: values, alertChannels: picked, enabled, name: label, alertTitle: label}`; compute `schedule = buildSchedule({...job, preset: job.schedulePreset})`, validate (throw validation error); script must exist in the library (else `"The selected Script Library entry is no longer available."` unless editing a job that already has `command`); every script variable must be non-empty (else `"Enter <label>."`); `command = renderScript(script, scriptValues)`; set `scriptName`, `scriptCategory` ("Server Alerts"), `executeUser = health.executeUser`, `schemaVersion:1`, `createdAt` (kept), `updatedAt = now`, `source:"managed"`. Then add `serverName/serverIp` from the connection and call engine `save` (§5.6). Toast `"<label> alert is on."` (create) / `"<label> alert updated."` (edit). Then refresh (`inspect`).

**Save ("Cron job fails" alert)**: find the picked cron job in `managedJobs` (error `"That cron job is no longer on this server. Refresh and pick another."`), then save `{...job, alertChannels: picked, alertTriggers: {failure, timeout, match, success} (booleans), alertPattern: match ? trimmed pattern : previous pattern}` — the cron job's own wrapper is regenerated with the delivery block. Label `"Cron job fails · <job name>"`. Candidate jobs = managed jobs with no `templateId`; a job that already has channels is "has an alert" (blocked as duplicate unless it is the one being edited). Defaults for a new jobFail form: `{ jobId:"", failure:true, timeout:true, match:false, success:false, alertPattern:"" }`. Problems: `jobMissing`, `noTrigger` ("Pick at least one."), `patternMissing` (Required), `duplicate` ("<name> already has an alert." + "Edit that alert" link).

**Guards**: if the target job's `lastRun.state === "running"` → refuse save/turn-off/remove with `editRunning` (remove of template alert: `running`).

**Turn off** (from modal secondary action "Turn off"): confirm dialog (warning tone, Bell icon) title `Turn off <label>?`, body "The check stops running on this server and its channels stop hearing from it. Its settings are kept, so turning it back on takes one click.", buttons "Keep it on" / "Turn off" (loading). Action: engine `save` with `{...job, enabled:false}` (crontab line removed, files kept). Toast `"<label> alert turned off."`.

**Pause / resume / restore** (Alerts tab switch): `save` with `enabled:false|true`. Toasts `"<label> paused."`, `"<label> is on again."`. "Restore" = same as resume for a job whose crontab line vanished (`drifted && !enabled`).

**Remove** (Alerts tab menu): template alert → engine `delete` (removes crontab line, job files, status, locks, state, logs). jobFail alert → `save` with `alertChannels: []` (the cron job keeps running). Toast `"<label> removed."`.

### 5.11 Row status / health derivation

```
health(job, {channelsById, jobFail}):
  !job                         → notSetUp
  !jobFail && drifted && !enabled → missing   "Its crontab line is gone, so it no longer runs."  (issue)
  !enabled                     → jobFail ? jobPaused "Paused in Cron Jobs" : paused
  failedDeliveries = job.lastDelivery?.failed || []
  template alert:
    problem = alertState.status==="setup" || (lastRun.state==="failed" && exitCode===3) → "A tool or permission it needs is missing on the server."
            | lastRun.state==="timedOut" → "It ran longer than its time limit."
            | lastRun.state==="interrupted" → "It stopped before it finished."
            | lastRun.state==="failed" && exitCode!==1 → "It exited with code <n>."
    problem → checkFailed (issue)
    failedDeliveries.length → deliveryFailed "<names|'A channel'> could not be reached." (issue)
    alertState.status==="alert" → alerting "Started <relative(since)>"
    lastRun?.state==="failed" → fired "<relative(finishedAt||startedAt)>"
    !lastRun → pending
  jobFail alert:
    failedDeliveries → deliveryFailed; lastRun.state in [failed,timedOut,interrupted] → fired "Job failed <relative>"; !lastRun → pending
  else → watching, detail lastDelivery?.at ? "Last alert <relative>" : ""
```

Status labels/colors: notSetUp "Not set up" #8a909b · paused "Paused" #8a909b · pending "First check soon" #93c5fd · watching "Watching" #7ee578 · fired "Fired" #fbbf24 · alerting "Alerting" #fbbf24 · checkFailed "Check failed" #fca5a5 · deliveryFailed "Delivery failed" #fca5a5 · missing "Not on the server" #fca5a5 · jobPaused "Job paused" #8a909b. Issue statuses pulse.

Row model: `{ key: job ? job.id : "template:"+id, on: !!job, live: job && !paused && status!=="missing", paused: !enabled && !drifted, tone: on ? (issue?"issue":paused?"paused":"on") : "off", repeatable: jobFail || has key fields, chip, line, health, channels: [{id,name,type,unknown}], sortKey }`. Rows = for each template: its jobs (sorted by key fields, numbers zero-padded to 6) or one "not set up" placeholder row. Counts: `all`, `on` (live), `paused`, `notSetUp` (!on), `issues`.

### 5.12 UI

#### 5.12.1 Alerts tab (`/instance/:id/alerts`)

Data: on mount/refresh run `inspect` (only when connection status is `connected`; auto-refresh hook re-runs on reconnect). Error text = mapped engine error.

States:
- connecting → skeleton (header placeholders, a 54px banner, filter bar, 6 card placeholders).
- not connected → empty state (Plug icon) "Server is not connected" / "Reconnect the server to see and change its alerts."
- load error with nothing loaded → (AlertTriangle) "Couldn't load this server's alerts" / "<error> Nothing on the server was changed." + "Retry" button (loading while refetching).
- loaded → main view.

Header: Bell icon, title "Alerts", pill `"<n> on"` or "Nothing on yet", red pill `"<n> needs/need attention"` when issues > 0, muted `"runs as <executeUser>"`, info tooltip ("Each alert is a check that runs on this server on a schedule and messages your channels when it trips, even while CtrlOps is closed. Behind the scenes every alert is a cron job, so it is listed in Cron Jobs too."). Right: "Refresh" (loading while inspecting), primary "Add alert" (disabled when cron is missing/stopped).

Banner: if cron missing/stopped (`!installed` → missing; `!serviceRunning` → stopped): role=alert box, title "Cron is not installed on this server" / "Cron is not running on this server", body "Alerts run on the server through cron, so they keep working while CtrlOps is closed. Install and start it from Cron Jobs, then come back and turn this alert on.", button "Open Cron Jobs" (navigates to the Cron tab, which owns install/start via engine `install` / `start`). Otherwise an intro line: "**Switch on what you want to hear about.** Each alert runs on this server on a schedule and messages your channels when it trips, even while CtrlOps is closed. Use Add alert to add more, like a second CPU alert at 90% or another service." + link button "Runs as cron jobs" (→ Cron tab).

Filter bar: search ("Search alerts"; matches template name, chip, line, summary, group label), category multi-select tag filter ("Filter by category", empty "No categories found"; tags = group labels), pills All / On / Paused (hidden when 0 unless active) / Not set up / Issues (danger tone, hidden when 0 unless active) with counts, view toggle Cards/Table (persisted `ctrlops.alertsView`, default "cards"). Rows that matched when the filter signature last changed stay visible after they change state (sticky set), so toggling a switch doesn't make the row vanish.

Empty-result states: query → `No alerts match “<q>”` / "Try a shorter word, like disk, ssl, nginx or memory. Search looks at the alert name, what it watches and its group." + "Clear search"; pill only → pill-specific (On: "No alerts are switched on yet" / "Switch one on, or use Add alert, and it will show up here."; Paused: "Nothing is paused" / "Switch an alert off to pause it. Its settings are kept."; Not set up: "Every alert is set up" / "There is nothing left to switch on. Use Add alert to add another service, site, disk or limit."; Issues: "Nothing needs attention" / "Every alert that is on is healthy.") + "Show all alerts"; otherwise "No alerts match these filters" / "Nothing in the chosen categories has that status. Widen the filter to see more." + "Clear filters".

Cards view: sections per group ("<label>" + count of all rows in group). Card: template icon, clickable title block (template name + chip; second line = "watching for" line or summary) → opens edit (if on) or create; on/off Switch (busy spinner while saving; disabled with tooltip "Connect to the server to change alerts." when offline, or "This server has no systemd, so this alert cannot run here." for not-yet-set-up `service-down`/`failed-units` when `health.systemd === false`). Footer: channel badges (first 2 icons, `+N` with names tooltip, "Unknown channel" pill for ids not stored locally, "No channels") and schedule label; status dot+label+detail; "View log" link for statuses checkFailed/deliveryFailed/fired/alerting; "Turn back on" for missing; "+ Add another" for on & repeatable; "⋮" menu (on rows only). Switch behavior: off row → opens Set-alert modal (create); on jobFail row → remove confirmation; missing → restore; paused → resume; else pause.

Table view columns: On · Alert · Group · Watching for ("—" if off) · Send to · Status · Actions.

Row "⋮" menu (title = label): Edit (or "Edit (check running)" disabled while running); for repeatable: Duplicate, Add another; separator; Remove (danger; "Remove (check running)" disabled while running). Duplicate opens the modal in `duplicate` mode with the same values except the last key field cleared and a fresh id. Add another opens create mode with defaults.

Remove confirmation (danger): template alert — title `Remove <label>?`, body "The check and its delivery are removed from this server[, and <channel names> stop hearing from it]. Switching it off instead keeps its settings.", buttons "Keep it" / "Remove"; jobFail — title `Stop alerting for <job name>?`, body "The cron job keeps running on its schedule. Only its alert settings are removed.", confirm "Stop alerting". On failure the dialog stays with an error box "Couldn't remove this alert" + message and confirm becomes "Try again".

"Add alert" picker modal (max width 820, Esc closes): intro "Pick what to watch. Most alerts can be added again, for another service, site or disk, or at another limit (CPU at 75% and at 90%). The three with nothing to set show On once they run.", search "Search alerts to add" (matches name, summary, group label), groups with count; each entry button: icon, name, badge, "Needs root" chip (for needsLogAccess templates when executeUser ≠ root, tooltip "Reads the system log. Run the job as root, or add the user to the adm and systemd-journal groups."), summary, hint or schedule label. Already-on entries: repeatable → badge "<n> on", hint "Can add another"; non-repeatable → disabled, badge "On". No match: `No alerts match “<q>”` / "Try cpu, disk, service, ssl or cron." + "Clear search". Picking closes the picker and opens the Set-alert modal with a Back button that returns to the picker.

Log drawer ("View log"; shared Cron Jobs component, width 980): title = job name, subtitle `<schedule> · <human schedule> · keeps last N runs`; header actions "Run now" (engine `run`, then refresh) or, while running, "Stop" (Popconfirm "Stop this Run Now execution?" → engine `stop`), Edit (disabled while running: "A run is in progress. Stop it or wait for it to finish before editing."; opens the Set-alert modal in edit mode), Close. Left list "Executions" from engine `logList` (sorted newest first; each: time in server tz (or executionId), size (`B`/`KB`), `· exit N` or `· running…`, state label: Running/Succeeded/Failed/Timed out/Skipped/Cancelled/Interrupted/Never run/Not tracked); empty "No runs recorded yet."; error "Run history could not be read.". Right: output from engine `log` for the selected execution (default newest) with line limit select 200/500/1000/5000 (default 500), search ("Search output…", "No line matches that search." / "No output for this run yet."), Follow/Live toggle (polls logList + log every 2500 ms while the tab is active), wrap toggle, Refresh, Copy, Download (save dialog → `export_data_to_file`, toast "Log saved to <path>"), Clear (Popconfirm "Clear this job's logs on the server?" → engine `clearLog`; disabled while a run is in progress).

#### 5.12.2 Infra Details "Set alert" buttons

On CPU Usage (template `cpu-usage`), RAM Status (`memory-usage`), Root Disk (`disk-usage`) cards: a small button with Bell icon (AlertTriangle in warn tone). The Infra tab runs `inspect` itself and filters `managedJobs` by `templateId`.

| state | label | tone | extra | tooltip | click |
|---|---|---|---|---|---|
| not connected | Set alert | idle | disabled | Connect to the server to set alerts. | — |
| loading | Set alert | idle | spinner | Checking this server's alerts… | — |
| inspect error | Retry | warn | | Couldn't check this server's alerts: <err> | re-run inspect |
| cron missing/stopped | Set alert | off (red) | | template summary | opens modal (shows cron banner) |
| > 1 job for template | `<n> alerts` | on (green) | | This server has <n> <template name> alerts. Manage them in Alerts. | navigate to Alerts tab with `alertsQuery = template.name` |
| 1 job, enabled | Alert on | on | | `Alerting above <thresholdPercent>%. Click to edit or turn it off.` (or "Click to edit or turn off this alert.") | open modal in edit mode |
| 1 job, disabled | Set alert | off | | This alert is turned off. Turn it back on with its saved settings. | open modal (create mode, reuses job → re-enables on save) |
| none | Set alert | off | | template summary | open modal create |

#### 5.12.3 Set-alert modal (create / edit / duplicate)

Modal width 660, close X (disabled while busy), not dismissed by backdrop, Esc closes only when not busy and no nested dialog. Header: success-tone icon tile with template icon, eyebrow "Turn on alert" / "Edit alert" / "Duplicate alert", title = template name (create) or alert label (edit; jobFail: "Cron job fails · <job name>"), description = script description (fallback template summary).

If cron is missing/stopped: show only the warning box (title "Cron is not installed on this server" / "Cron is not running on this server", body as in §5.12.1) and footer "Cancel" + primary "Open Cron Jobs" (closes modal, navigates).

Otherwise a 2-step stepper "Configure" → "Channels" (numbered circles: done = solid green, current = green outline, upcoming = grey).

Step 1 (template alert): optional warn box "Reads the system log. Run the job as root, or add the user to the adm and systemd-journal groups." (needsLogAccess && executeUser ≠ "root"); fields (labels, unit suffix, placeholder = default; error / "Required" / duplicate note under field); if no fields: plain note "Nothing to tune for this one. Pick where it should be sent."; "Checks" row (Clock icon, "Checks" + schedule label lowercased, window text); "What the message looks like" box with the sample text. Footer: Cancel (or "Back" when opened from picker) · [secondary "Turn off" when editing an enabled non-jobFail alert] · primary "Continue" (disabled while any field empty/invalid or duplicate).

Step 1 (jobFail): "Cron job" searchable select (placeholder "Pick one of your cron jobs", options sorted by name, suffix " · has an alert"; locked in edit mode with note "To watch another job, add another alert."); if no candidate jobs: warn "There are no cron jobs of your own on this server yet. Create one in Cron Jobs, then come back."; fieldset "Alert when" with checkboxes "The job fails" (non-zero exit code), "The job succeeds" (every clean run), "The job times out" (exceeds the timeout), "Output matches a pattern" (grep the job output) — note "Pick at least one." when none; when pattern is checked: text field "Output pattern", placeholder `ERROR|FATAL` (extended regex matched against the job's output); sample box.

Step 2 "Channels": heading "Where should this alert go?" + `"<picked> of <total> selected"`; if no channels: empty card (Send icon) "No channels yet" / "An alert needs somewhere to go. Connect Slack, Telegram or a webhook once and every server can reuse it." + "Add your first channel"; else a search box when ≥ 7 channels ("Search channels"; matches name and type label; no match: `No channels match “<q>”` + "Clear search"), list of toggle buttons (channel icon 34px, name, type label, check mark when picked; picked ones listed first), dashed "+ Add a channel" button (opens the channel editor modal §5.13.3 on top; on save the new channel is stored and auto-picked). Warnings: `"<n> channel(s) on this alert is/are not saved on this device. Saving here stops sending to it/them."` when the job references unknown ids; "Pick at least one channel. An alert with nowhere to go never reaches anyone." when channels exist but none picked; error box (title "Couldn't turn this alert on" / "Couldn't save this alert", message, hint "Your settings are still here. Try again updates this same alert and never adds a second one."); footnote "Turning this on installs the check and its delivery on the server, so it keeps firing while CtrlOps is closed." Footer: "Back" · [Turn off] · primary "Turn on alert" / "Save changes" (→ "Turning on…" / "Saving…" while saving, "Try again" after an error), disabled when 0 known channels picked.

Dirty guard: closing with changes → dialog (AlertTriangle) create: "Discard this alert?" / "Nothing is installed on the server until you turn it on."; edit: "Discard these changes?" / "The alert keeps its saved settings."; buttons "Keep editing" / "Discard changes".

### 5.13 Alert Channels

#### 5.13.1 Data model and persistence

Local storage key **`cronAlertChannels`** = JSON array (invalid / non-array → `[]`). Channel:

```ts
{ id: string /* uuid */, type: "slack" | "telegram" | "webhook", name: string /* trimmed */,
  config: { webhookUrl?: string }                                  // slack
        | { botToken?: string, chatId?: string, chatLabel?: string } // telegram
        | { endpoint?: string, method?: "POST" | "GET" },           // webhook
  mentions: string[],                // slack/telegram only
  headers: { key: string, value: string }[],   // webhook only (empty-key rows dropped on save)
  bodyTemplate: string,              // webhook only ("" otherwise)
  createdAt: ISO string }
```

Secrets are stored in plain local storage (fields are labelled "stored locally"). Rigs should store channel secrets in the macOS Keychain, but they still must be embedded into each job's wrapper on the server at save time (that is how delivery works with the app closed).

Important behavior (shown as a warning on the settings page when ≥1 channel): "Channel changes reach a cron job only when that job is saved — Every job bakes its channels' delivery details into its own wrapper script on the server, so alerts keep firing with CtrlOps closed. If you edit or remove a channel, jobs that are already scheduled keep pointing at the old target until you open each one and save it again."

Save: upsert by id; toast `"<Slack|Telegram|Webhook> channel saved."`. Remove: filter out; toast "Alert channel removed." (jobs keep the dangling id → shown as "Unknown channel").

Type metadata: slack — label "Slack", icon Message, color #c4b5fd, name placeholder "#ops-alerts"; telegram — "Telegram", Send, #7dd3fc, "Infra war room"; webhook — "Webhook", Zap, #7ee578, "PagerDuty Events v2". "Target" text: slack → `config.channel || "Incoming webhook"`; telegram → `chatLabel || "chat <chatId|…>"`; webhook → `"<method|POST> <endpoint|…>"`.

#### 5.13.2 Settings → Alert Channels page

Header "Saved alert channels" + "Add an account once, reuse it on every cron job and every server. CtrlOps stores the details locally and builds the request for you — jobs only pick a channel."; Cards/Table toggle (persisted `ctrlops.channelView`, default "cards"); "Add channel" button.
- Cards: per channel card (type icon + name + type label; edit icon "Edit channel"; delete icon "Remove channel" with popconfirm "Remove this channel?" / "Jobs pointing at it simply stop listing it." / "Remove" (danger)); target line (mono); usage text "Used by N job(s)" / "Not used yet" (only shown where a job list is available — on the global page usage is not shown); "Send test" button (loading while testing). Last card is a dashed add tile "Slack · Telegram · Webhook".
- Table: columns Channel · Target · [Used by] · Actions (Send test, Edit, Remove); empty → "No alert channels yet" / "Add a Slack, Telegram or webhook target once and every cron job on every server can route its alerts to it." + "Add channel".
- Below: the warning above (if any channels) and a "What CtrlOps sends" box: "Every alert is built from the job's run result. These tokens are available in any custom webhook body or message template." + token chips: `{{jobName}}` job name · `{{status}}` succeeded / failed · `{{exitCode}}` exit code · `{{output}}` stdout + stderr · `{{outputTail}}` last 20 lines · `{{duration}}` run time · `{{server}}` server name · `{{serverIp}}` server IP · `{{startedAt}}` ISO timestamp.

#### 5.13.3 Add / edit channel modal

Title "Add alert channel" / "Edit alert channel", width 660, close X, no backdrop dismiss, body scrolls (max 72vh/640px). Intro: "Saved locally — every job and server can reuse it. Saving a job installs this channel's delivery with it on the server."
1. Type picker: three tiles Slack / Telegram / Webhook (switching type clears errors and collapses help).
2. "Channel name" (required) with type-specific placeholder.
3. Type fields: Slack "Incoming webhook URL" (required, secret/password input, placeholder `https://hooks.slack.com/services/T…/B…/…`); Telegram "Bot token" (required, secret, placeholder `6742…:AAEhs…`) + chat detector (§5.13.5); Webhook "Endpoint" (required, placeholder `https://events.pagerduty.com/v2/enqueue`) + "Method" select POST/GET (default POST).
4. Collapsible help "How do I get a Slack webhook URL?" / "How do I get a Telegram bot token?" / "How do custom webhooks work?" with numbered steps and an external link (Slack: https://api.slack.com/messaging/webhooks; Telegram: https://core.telegram.org/bots/features#botfather; Webhook: https://developer.mozilla.org/en-US/docs/Web/HTTP/Methods). Steps text — Slack: 'In Slack, open Settings & administration → Manage apps and add the "Incoming Webhooks" app.' / 'Choose the workspace and the channel the alerts should land in.' / 'Slack generates a URL starting with hooks.slack.com/services/ — copy it.' / 'Paste it above and hit "Send test alert" to confirm the channel receives it.'; Telegram: 'Message @BotFather in Telegram and send /newbot, then follow the prompts.' / 'BotFather replies with a token like 6742…:AAE… — paste it in the token field.' / 'Open your new bot in Telegram and send it any message (a simple hi works).' / 'CtrlOps detects the chat automatically — no chat ID to copy.'; Webhook: 'Paste the endpoint your service exposes and pick the HTTP method it expects.' / 'Add any headers it needs — auth tokens, content type, signing headers.' / 'Write the body once using the tokens below; CtrlOps substitutes real run values.' / 'Send a test alert — the response code comes back so you can confirm the contract.'
5. Mentions (Slack/Telegram only): label "Mention on alert", hint "Add one or more — press Enter or comma", chip input (Enter or "," commits, Backspace on empty removes last, blur commits, duplicates ignored), placeholder Slack `@oncall, @platform-team…` / Telegram `@devops_lead…`; suggestion buttons Slack `@here @channel @oncall`, Telegram `@all` (shown as `+ @x` or `@x ✓`).
6. Webhook box: "Headers" key/value rows (placeholders `Content-Type` / `application/json`, remove X) + "+ Add header" (default one row `Content-Type: application/json`); for POST a "Body template" textarea (5 rows, mono) with token buttons that append the token, default:
```json
{
  "text": "{{jobName}} {{status}} on {{server}}",
  "jobName": "{{jobName}}",
  "status": "{{status}}",
  "server": "{{server}}",
  "serverIp": "{{serverIp}}",
  "exitCode": "{{exitCode}}",
  "duration": "{{duration}}",
  "output": "{{outputTail}}"
}
```
   hint "Click a token to insert it. CtrlOps substitutes real run values when dispatch ships."; for GET instead: "GET requests carry no body. CtrlOps appends the run result as query parameters — status, exit code, duration and job name."
7. Footer: "Send test alert" (left, loading) · "Cancel" · primary "Save channel". Both test and save run validation first.

Validation (errors shown under fields, first error used for test): name empty → "Give the channel a name."; slack `webhookUrl.trim()` must start with `https://hooks.slack.com/services/` → "Paste the Slack incoming webhook URL (hooks.slack.com/services/...)."; telegram token must match `/^\d{5,}:[A-Za-z0-9_-]{30,}$/` → "Paste the full bot token from @BotFather.", chatId required → "Message your bot in Telegram so the chat is detected, or enter the chat ID manually."; webhook endpoint must parse as an http/https URL → "Enter a valid http(s) endpoint."; unknown type → "Pick a channel type.".

Dirty guard on close: "Discard this channel?" / "Everything you entered here will be erased — the channel is only kept once you save it." (Keep editing / Discard changes).

#### 5.13.4 Test send (`alert_test_send`)

Built on the Mac from the draft or saved channel (validation must pass, else throw first error):
- **Slack**: `POST webhookUrl`, headers `[["Content-Type","application/json"]]`, body `JSON.stringify({ text: <mapped mentions>, attachments: [{ color: "#35b729", text: "*Cron job Test on CtrlOps (app)*\n\n*Job Name:* <channel name>\n*Status:* Test\n\n*Log Details:*\nThis is a test delivery — the channel is connected correctly.", footer: "CtrlOps Cron", ts: <unix seconds> }] })`.
- **Telegram**: `POST https://api.telegram.org/bot<token>/sendMessage`, headers Content-Type JSON, body `{ chat_id, parse_mode: "HTML", text: "[<escaped mentions> ]<b>Cron job Test on CtrlOps (app)</b>\n\n<b>Job Name:</b> <escaped name>\n<b>Status:</b> Test\n\n<b>Log Details:</b>\n<pre>This is a test delivery — the channel is connected correctly.</pre>" }`.
- **Webhook GET**: `GET endpoint + ("?" or "&") + URLSearchParams{ jobName:"CtrlOps test", status:"succeeded", exitCode:"0", duration:"1s", server:"test", serverIp:"127.0.0.1", startedAt:<now ISO> }`, body `null`.
- **Webhook POST**: `POST endpoint`, body = bodyTemplate with each token replaced by the JSON-string-escaped sample value (`{{jobName}}` "CtrlOps test", `{{status}}` "succeeded", `{{exitCode}}` "0", `{{duration}}` "1s", `{{server}}` "test", `{{serverIp}}` "127.0.0.1", `{{output}}`/`{{outputTail}}` "This is a CtrlOps test alert.", `{{startedAt}}` now ISO).
- Webhook headers (both methods): `X-CtrlOps-Status: test`, `X-CtrlOps-Exit-Code: 0`, `X-CtrlOps-Job: CtrlOps test`, `X-CtrlOps-Server-Ip: 127.0.0.1`, then user headers.

Result: status < 400 → toast `"Test alert delivered to <name>."`; else/exception → error toast. Only one test at a time is tracked (`testingId` = channel id or "draft").

#### 5.13.5 Telegram chat auto-detection

When the token matches the token regex and no chatId is set: status `waiting`; every **3 s** GET `https://api.telegram.org/bot<token>/getUpdates` (via `ai_web_fetch` → `{text}`; Rigs: plain HTTP). Parse JSON: `ok:false` with `error_code` 401/404 → `invalid`, other → keep `waiting`; on success take `result` reversed, chat = `message.chat || edited_message.chat || channel_post.chat`, de-dupe by id, label = `title || "first_name last_name"` + `" · @username"`; if any → `detected`, auto-set `chatId`/`chatLabel` to the newest. Network error → `error` (keeps retrying). Messages: idle "Paste the bot token — CtrlOps finds your chat automatically."; waiting (spinner) "Waiting for a message… open your bot in Telegram and say hi."; invalid "Telegram rejected this token — double-check it with @BotFather." (+manual); error (spinner) "Could not reach Telegram — still retrying…" (+manual). Manual: link "Enter chat ID manually" → small input (placeholder `-100294817`) + "Use this ID". Detected: green box "Chat detected: <label> <id>" (or a "Chat:" select when several chats) + "Re-detect" (clears chatId/chatLabel). Stops polling once chatId is set or the modal closes.

### 5.14 Local persistence summary

| key | shape | purpose |
|---|---|---|
| `cronAlertChannels` | `Channel[]` (§5.13.1) | all alert channels (global, not per server) |
| `ctrlops.alertsView` | `"cards"` \| `"table"` | Alerts tab view |
| `ctrlops.channelView` | `"cards"` \| `"table"` | Alert Channels page view |

Alerts themselves are **not** stored locally — the server's `~/.local/share/ctrlops/cron/jobs/*.json` is the source of truth, re-read with `inspect`.

### 5.15 Things deliberately skipped / notes for Rigs

- Plan gating (`alerts.active` limit, `infra.setAlert` feature lock icon, upsell modals) and all analytics events (`SERVER_ALERT.*`, `ALERT_CHANNEL.*`, `CRON.LOG_DOWNLOAD`) — omit.
- `ai_web_fetch` is only an HTTP GET helper used by Telegram detection; implement natively.
- The general Cron Jobs tab (wizard with Schedule/Task/Alerts/Review steps, adopt existing crontab lines, install/start cron via engine `install`/`start` which need root or passwordless sudo) uses the same engine and delivery block; it is specified with the Cron Jobs feature, not here.
- Delivery happens from the server, so the server needs outbound HTTPS and `curl`; the checks need `/proc`, `df`, `systemctl`/`journalctl` (service/unit/oom/ssh checks), `openssl` (ssl-expiry). Missing tools surface as "Check failed" via exit code 3 / `CTRLOPS_SETUP:` lines.


---

