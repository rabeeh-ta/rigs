# Rigs spec: App shell, connections, terminal, SSH setup, settings

Source: static analysis of the CtrlOps frontend bundles (Tauri + React + antd + Tailwind with `tw-` prefix + xterm.js).
Bundle names are cited so details can be re-checked: `index-CdPzdaog.js` (shell, SSH socket proxy, reconnect, health), `index-D36gYiAP.js` (Home, All Servers, connection dialog, SSH Setup, Settings), `InstanceDetailsPage-BYSULllB.js` (server workspace, terminal tabs), `useBackupTracking-Cid1uwNq.js` (xterm component), `serverOs-CkSc3Cr7.js`, `os-CdPB6KHl.js`, `useSudoPassword-Cx790_OL.js`, `inputValidators-D2Ynem8Y.js`, CSS `index-BiwAcssx.css` / `index-DgQharUk.css`.

Rigs is a native macOS app. "Invoke `x`" below names the CtrlOps Rust command. Rigs needs an equivalent native service call; the command names and argument shapes are given so the behaviour can be matched one to one. Strings in quotes are the exact UI copy. Replace "CtrlOps" with "Rigs" in all copy.

**Out of scope (do not build):** everything AI (AI Terminal chat, Ask AI, AI Keys, MCP, AI notifications, AI notch), Favorites, Access, Port Forwarding, Credential Vault, Script Directory and the terminal "Scripts" panel, Audit Report, Cron Jobs, Alerts/Alert Channels, Docker, File Manager/SFTP, Logs, Deployments, PM2, Infra Details, OS Updates, Backup, SSH Management, Resources/feedback, trial/billing/sign-in/plan gates, Termius import, analytics/telemetry.

---

## 0. Glossary and IDs

| Thing | Format | Notes |
|---|---|---|
| Top tab id | UUID v4 | `tabId` |
| Connection id | `Date.now()` number at creation | IndexedDB key; also sort key for "newest" |
| Main SSH session id | `instance-${tabId}` | one SSH connection per top tab |
| Other session ids (dropped features) | `instance-${tabId}_sftp`, `_aux`, `_docker`, `_backup`, `_updates` | Rigs only needs the main one |
| Shell (PTY channel) key | `instance-${tabId}::terminal` for shellIndex <= 1, else `instance-${tabId}::terminal-${shellIndex}` | one per terminal tab |
| Test sessions (dialog) | `test-ssh-connection-modal`, `test-ssh-pem-connection` | always disconnected after test |

---

## 1. App shell

### 1.1 Window layout

```
+--------------------------------------------------------------+
| Top tab bar (38 px, #060607)  [Home][srv-a][srv-b] [+]       |
+-----------+--------------------------------------------------+
| Sidebar   | Page content                                     |
| (Home or  |                                                  |
| server    |                                                  |
| workspace)|                                                  |
+-----------+--------------------------------------------------+
```

Each top tab has its own independent router (memory router). Routes per tab:
- `/` : Home (sidebar + selected Home page)
- `/instance/:connectionId` : server workspace (Rigs only keeps the Terminal sub-page; other sub-routes `/alerts|cron|forwarding|docker|os-updates` are dropped)

Navigating to `/instance/:id` passes route state `{connection, firstConnect}`.

### 1.2 Top tab model

Tab object:
```
{
  tabId: uuid,
  title: "Home" | <serverName>,      // custom title if renamed
  serverId: null | connectionId,
  attention: null | "reconnect",       // "approval" is AI-only; drop
  route: "/" | "/instance/<id>",
  nav: null | <home nav key>,          // last selected Home sidebar item, default "all"
  panel: null | <workspace panel>,
  terminals: [ {id, shellIndex, name, nameIsCustom} ],   // persisted terminal tabs
  splitTerminal: false
}
```

Rules:
- Max 50 tabs. Over the limit: error toast "You can have at most 50 tabs open." The "+" button is disabled with tooltip "Tab limit reached (50)".
- "+" button: aria/tooltip "New tab". Creates a Home tab and activates it.
- A server can be open in only one tab. Opening a server that is already open in another tab switches to that tab instead.
- Opening a server from a Home tab "claims" the current tab (`claimServer(serverId, tabId)`): sets `serverId`, title = serverName, route `/instance/<id>`.
- Leaving a server ("Back to servers" or disconnect) "releases" it: `serverId=null`, `title="Home"`, `route="/"`, `splitTerminal=false`.
- The last remaining tab cannot be closed.
- After closing a tab, activate the previous tab (left neighbour; if none, the new first tab).
- Closed tabs are kept in a "recently closed" stack of 10 for reopen.

Tab bar UI:
- Height 38 px, background `#060607`.
- Each tab: icon (Home glyph for Home tabs, Server glyph for server tabs), title (ellipsized), close "x".
- Attention dot on a server tab when it was disconnected: amber `#e0a82e`, title "This server was disconnected".
- Double-click a tab title: inline rename. Empty name resets to default.
- Drag to reorder.
- Context menu: "Rename", "Reset name", "Close", "Close other tabs", "Close tabs to the right".

Close confirmation (only if the tab, or any of the tabs being closed, is connected):
- Title: "Disconnect from this server?" (one) or "Disconnect from N servers?" (many).
- Body: "You are about to leave <name> (user@ip). Closing this tab will close this connection and any open terminals. You can reconnect anytime from the server list."
- Buttons: "Stay connected" (default/cancel), "Yes, disconnect" (danger).
- On confirm: close all shells of the tab, `ssh_disconnect {sessionId: "instance-<tabId>"}`, remove the tab.

### 1.3 Tab persistence

localStorage key `ctrlops.tabs.session` (Rigs: use UserDefaults key `rigs.tabs.session`):
```
{
  version: 2,
  activeTabId: "<uuid>",
  tabs: [ { tabId, serverId, route, nav, panel, terminals, splitTerminal, title? } ]
}
```
- Write debounced 300 ms after any tab change, and flush on app quit.
- Restore: cap at 200 tabs; if two tabs have the same serverId, keep the first and null the others (they become Home tabs).
- On restore, server tabs are NOT auto-connected silently: any leftover session for each tab is disconnected first (`ssh_disconnect` main and `_sftp`, `ssh_close_shell` for each shell key). The tab then shows the workspace in "connecting" state and dials again (section 4).

### 1.4 Keyboard shortcuts (global)

| Shortcut | Action |
|---|---|
| Ctrl+Tab | Next tab (wraps) |
| Ctrl+Shift+Tab | Previous tab (wraps) |
| Cmd+T | New tab |
| Cmd+Shift+T | Reopen last closed tab |
| Cmd+W | Close current tab (with confirm if connected) |
| Cmd+N (on Home) | New connection dialog |
| Cmd+K (on Home) | Focus server search |
| Cmd+R (on Home) | Reload server list (ignored when focus is in a text input other than search) |
| Cmd+F (in terminal) | Toggle terminal search |

### 1.5 Offline overlay

When the OS reports no network: full-window overlay "No Internet Connection". Connect actions show the toast "No internet connection…" and stop.

### 1.6 Home sidebar

- Width 248 px expanded, 68 px collapsed (icons only, labels as tooltips). Width animates.
- Collapsed state: localStorage `ctrlops.sidebar.collapsed` ("true"/"false"; default false). This same key is shared with the server workspace sidebar.
- Section open/closed state: localStorage `ctrlops.sidebar.sections` (object of section -> bool).
- Top: app logo; then primary button "New connection" (opens dialog, section 3).
- Rigs sections and items (others dropped):
  - Workspace: "All Servers" (badge = server count). Default selected item, nav key `all`.
  - Tools: "SSH Setup", "Settings".
- Bottom: collapse toggle button, label "Collapse sidebar" / "Expand sidebar".
- The selected item is stored per tab (`setTabNav(tabId, key)`), so each Home tab remembers its page.

### 1.7 Server workspace (route `/instance/:id`)

Layout: header bar across the top; left workspace sidebar; content = Terminal.

Workspace sidebar:
- Width 220 px expanded, 64 px collapsed; background `#0a0a0a`, right border `rgba(255,255,255,0.06)`; width transition 200 ms.
- Collapsed state persists in `ctrlops.sidebar.collapsed` (shared key). When the window is narrower than 1280 px (`(max-width: 1279px)`), the sidebar is collapsed by default and the toggle is a temporary, non-persisted override that resets when the width class changes.
- CtrlOps items: AI Terminal, Docker, File Manager, Logs, Deployments, PM2, Infra Details, OS Updates, Backup, SSH Management, Audit Report, Alerts, Cron Jobs, Port Forwarding. **Rigs keeps one item: "Terminal"** (the non-AI part of "AI Terminal"). Rigs may hide the sidebar entirely until more features exist; keep the collapse toggle if shown.
- Restricted role (section 4.6): in CtrlOps only the Logs item stays enabled for role `restricted`, with reason "This login can only read logs on this server - ask an admin for full access." Rigs: the Terminal stays enabled for all roles.

Header (left to right):
1. Back button, title "Back to servers". Runs the leave flow (1.8).
2. App/server icon.
3. Server name (bold) and `user@ip` beneath, with a copy button (copies `user@ip`).
4. Role badge (section 4.6).
5. Type pill (Production/Staging/Development/custom; colours in 2.4).
6. Server date/time and timezone. Fetched after connect with:
   ```
   tz=$(timedatectl show -p Timezone --value 2>/dev/null); [ -n "$tz" ] || tz=$(date +%Z); printf '%s|%s' "$(date '+%Y-%m-%dT%H:%M:%S')" "$tz"
   ```
   Parse `<local ISO>|<tz>`; then tick locally each second from that offset.
7. Session duration (time since `connectedAt`, ticks each second, format like `1h 02m`).
8. Latency in ms, title "Round-trip latency". Measured by timing `ssh_execute_command {sessionId, command: "true"}` immediately on connect and every 30 s while connected.
9. Status pill:

   | Status | Text | Colour |
   |---|---|---|
   | connected | "CONNECTED" | `#35b729` |
   | connecting | "CONNECTING" | `#3b82f6`, pulsing |
   | reconnecting | "RECONNECTING" | `#f59e0b` |
   | disconnected / error | "DISCONNECTED" / "ERROR" | `#ef4444` |
   | not responding (health timeouts) | "NOT RESPONDING" | `#ef4444` |

10. "Reconnect" button, shown when not connected and not currently dialling.

(CtrlOps also runs `grep -c '^ssh-\|^ecdsa-\|^sk-' ~/.ssh/authorized_keys 2>/dev/null || echo 0` for an SSH-key count; it feeds SSH Management only. Rigs can skip.)

### 1.8 Leaving a server

- Back button or route change away from `/instance/<id>`:
  - If connected: show the same disconnect confirm as 1.2 ("Disconnect from this server?"...). Confirm: `ssh_disconnect {sessionId}`, then release the tab to Home.
  - If not connected: release immediately.
- Release = mark intentional leave (suppresses reconnect/error UI), stop health monitor, close shells, reset tab to Home, navigate `/`.
- Mounting the Home page emits a global "disconnect all" for sessions owned by that tab (safety net).

---

## 2. All Servers page

### 2.1 Header row

- Title "All Servers" (22 px, weight 700, letter-spacing -0.3 px) with a count chip "N servers" (11 px, `#6b7280`, 1 px border `rgba(255,255,255,0.08)`, radius 6, tabular numerals).
- Search box: placeholder "Search servers" (Cmd+K focuses). Debounced 300 ms. Match rule (case-insensitive substring): `serverName`, `username`, `type`; `ipAddress` substring.
- Tag filter button (38x38):
  - Tags = distinct values of `connection.type || connection.tag`. Records with neither are "Untagged" (internal key `__untagged__`).
  - Popover 260 px wide: search input "Search in filters"; a select-all row "Select all items" (or "Select all matches" when the search has text); one checkbox row per tag with a colour dot (type colour); "Untagged" row; "Reset" link.
  - Empty selection = no filter. When filtering, the button shows a green badge with the number of selected tags.
- Sort menu, title "Sort by"; persisted in localStorage `ctrlops.sortMode` (default `newest`):

  | Key | Label | Sub-label | Order |
  |---|---|---|---|
  | `newest` | "Newest first" | "Recently added on top" | id desc |
  | `oldest` | "Oldest first" | "First added on top" | id asc |
  | `lastConnected` | "Last connected" | "Most recently opened on top" | lastConnected desc (null last), then id desc |
  | `mostConnected` | "Most connected" | "Servers you open most on top" | connectCount desc, then lastConnected desc |

- View toggle (segmented), persisted in `ctrlops.viewMode` (default `comfortable`): `comfortable` = "Cards", `dense` = "Compact", `table` = "Table".
- "More actions" menu (kebab):
  - Group "Server list": "Import servers", "Export servers" (2.6).
  - Group "Migrate": "Import from Termius" - drop in Rigs.

### 2.2 Empty and no-result states

- No servers at all: heading "Welcome to CtrlOps" (Rigs: "Welcome to Rigs"), primary button "Add your first connection", note with lock icon "Your keys and passwords stay on this device."
- Search has no hits: `No results for "<query>"` / "Try a different name, IP, or tag".
- Tag filter has no hits: "No servers match your filters" / "Try clearing your tag filters".

### 2.3 Server card (Cards view)

Grid: `repeat(auto-fill, minmax(320px, 1fr))`, gap 14 px.

Card style: radius 14, background `rgba(255,255,255,0.04)`, border 1 px `rgba(255,255,255,0.08)`, subtle top radial highlight; hover raises border/shadow.

Contents:
- Top row: name (15 px, 700, white; `serverName`, fallback `ipAddress`) + type pill; below it `user@ip` (12.5 px, `#9ca3af`, monospace).
- Right: Connect button (38x38, radius 12, green gradient `#35b7292e -> #35b7291a`, border `rgba(53,183,41,0.35)`, icon colour `#7ee578`). Play icon; spinner while connecting; aria-label "Testing connection..." while busy.
- Auth label (11 px, `#6b7280`, icon + text):
  - pem -> "PEM key"
  - agent -> "SSH agent"
  - password with saved password -> "Password"
  - password without saved password -> "Password - not saved" with a tooltip explaining it will be asked on connect.
  - Auth classification: `pem` if `connectionType==="pem"` or `pemKeyPath` set; `password` if `authMethod==="password"` or a saved password exists; else `agent`.
- While connecting from this card, the auth label is replaced by a 3-node progress widget (2.5) labelled "Connecting" or "Connection failed".
- Footer: "Last connected <relative time>" or "Never" (tabular numerals); Edit (pencil) and Delete (trash) icon buttons. (CtrlOps has a favourite star: drop.)
- Single click: after 280 ms with no second click, show hint "Double-click to connect" for 2.2 s. Double-click: connect (2.5).
- Corrupt record (no name and no IP after decryption): card shows "Decryption Failed" / "Data error — please restore keys"; only Delete is available.

Compact view: one dense row per server with the same data (name, type pill, `user@ip`, auth label, last connected, actions).

Table view columns: "Server" (name + type pill), "Connection" (`user@ip:port`), "Type", "Last Seen" (relative), "Actions" (Connect, Edit, Delete).

### 2.4 Type colours

| type value (case-insensitive) | Colour |
|---|---|
| `production`, `prod` | green `#35b729` |
| `staging` | purple `#a855f7` |
| `development`, `dev` | gray `#9ca3af` |
| anything else | sky `#38bdf8` |

Pills: text in the colour, background the colour at ~12% alpha, border at ~30% alpha, 11 px, radius 6.

### 2.5 Connect from a card

Sequence:
1. If offline: toast "No internet connection…", stop.
2. If the server is already open in another tab: switch to that tab, stop.
3. If the auth class is `password` (or `passwordProtected`) and no password is saved:
   - Invoke `probe_host_reachable {host, port}` -> `{reachable, kind, message}`.
   - If `kind` is `ConnectionRefused` or `HostNotFound`: show the failure modal with that error, stop.
   - Else open the password prompt (below), then continue with the typed password.
4. If the key is encrypted and its passphrase is not saved or cached (`inspect_key_file {path}` returns `encrypted && supported`): prompt for the key password.
5. Preflight dial (same as the dialog test, 3.7) on the tab's session id. Progress widget nodes: "This machine" -> "SSH link" -> "Server".
6. Success: `recordConnect(id)` = set `lastConnected = new Date().toISOString()`, `connectCount += 1`, save; claim the tab; navigate to `/instance/<id>` with `{connection (with typed password in memory), firstConnect: true}`.
7. Auth failure where a password is possible (see rule below): open the password prompt again.
8. Other failure: failure modal with message (4.3), "Retry" and "Close". If a saved password was rejected, the message is "The saved password for this server was rejected — open Edit to update it."

Password-possible rule: not a key-file error; error is `errorType==="auth"` or the message contains one of "incorrect password", "permission denied", "authentication failed", "all authentication methods failed"; the record has no saved password and no pemKeyPath; and the server's `availableMethods` includes `password`/`keyboard-interactive`, or the auth class is `password`, or `availableMethods` is empty.

Password prompt modal:
- Title "Connect to <name>".
- Intro "This server requires password authentication."
- Password field; checkbox "Remember password" (saves to the record if the connect succeeds).
- Primary button "Connect"; while testing shows "Testing Connection...".

### 2.6 Import / export servers

- Export: choose servers; JSON file `ctrlops_backup_<YYYY-MM-DD>.ctrlops` (Rigs: `rigs_backup_<date>.rigsbackup` or keep `.ctrlops` for compatibility):
  ```
  { version: "2.0", data: { servers: [ <connection records> ] } }
  ```
  Optional password: file is wrapped as `{salt, iv, ciphertext, v}` (AES-GCM-256 with a PBKDF2-SHA256 key from the password). Without a password CtrlOps still encrypts with the static passphrase `ctrlops_secure_static_export_key_v1`. Toast "<N> items exported!" or "Nothing selected to export".
- Import: open `.ctrlops`/`.json`. If encrypted, first try the static passphrase silently; on failure show a password modal. Validate that `data` is an object, else "Invalid backup file format. Expected a CtrlOps backup with version and data fields." Show a preview with counts and checkboxes.
- Merge rule per server: existing record matches if same `id`, or same trimmed lowercase `ipAddress` + same `port` (default 22) + same trimmed lowercase `username`. Match -> overwrite fields, keep existing id ("N servers updated"). No match -> insert (id = imported id or `Date.now()+random`) ("N new servers").
- Rigs note: passwords inside the file are secrets; on import store them in the Keychain (3.9).

### 2.7 Delete

- Modal title "Delete <name>?".
- Body: "This action cannot be undone. To confirm deletion, please type <name> below." Input; the Delete button enables only when the input equals the name (trimmed, case-insensitive). Enter confirms.
- If the record has no name and no IP, the user types `delete` instead.
- If the server is open in another tab: warning "“<name>” is open in another tab. Deleting will close that tab…" and the button reads "Close tab & delete" (closes that tab with disconnect, no further confirm).
- On delete: remove the record and its secrets; toast "Connection deleted successfully!".

---

## 3. New / Edit connection dialog

### 3.1 Frame

- Modal width 540, radius 16. Title "Connect to Server" (new) or "Edit Connection" (edit).
- Header link "Need help?" opens the SSH Setup page in the current Home tab.
- Lock note under the title: "Your keys and passwords stay on this device."

### 3.2 Paste-SSH-command box (top of the form)

- Label "Paste your SSH command". Placeholder `ssh -i ~/.ssh/mykey.pem user@192.168.1.1 -p 2222`.
- Helper "Fills in the fields below automatically."
- Link "Import from ~/.ssh/config" (3.3).
- Divider "or fill in manually".
- Parsing runs on paste and on change (debounced) of the box.

Parser (exact rules, in order):
1. Trim. Empty -> do nothing.
2. If the text matches `/-----BEGIN[\s\S]*PRIVATE KEY|MII[A-Za-z0-9+/]{40,}/` -> error (keyMaterial): "That looks like a key's contents, not an SSH command. Add the key on the .pem tab, or paste e.g. ssh -i ~/.ssh/key.pem user@host -p 22". Stop.
3. Port: first match of `/(?:-p|--port)\s+(\d{1,5})\b/`. If found and not in 1..65535 -> error "Port N is out of range (1–65535)." Stop.
4. Identity: first match of `/-i\s+(?:"([^"]+)"|'([^']+)'|(\S+))/`; value = whichever group matched. It is a valid key path when ALL hold:
   - does not start with `-----BEGIN`;
   - is not a bare base64-like blob (32+ chars of `[A-Za-z0-9+/=]` with no `/` path separator);
   - and ANY of: contains `/` or `\`; starts with `~`; matches `/\.(pem|key|ppk|pub|cer|crt)$/i`; matches `/(^|[\\/])id_(rsa|ed25519|ecdsa|dsa)$/`.
   Valid -> `keyPath`. Present but invalid -> set `ignoredKey = true`.
5. Target: split on whitespace; take the first token that does not start with `-` and has `@` at index > 0. Split at the last `@` into `user` and `host`. If `host` has `:<digits>` suffix, strip it; use that port only if step 3 found none.
   Accept only if `user` matches `/^[a-zA-Z0-9._-]+$/` and `host` matches the host regex (3.5).
6. If neither a target nor a port nor a key was found -> error "Couldn't read a connection from that. Expected: ssh -i ~/.ssh/key.pem user@host -p 22".
7. Apply: set `username`, `ipAddress`, `port` (default 22 when absent). If `keyPath` -> switch to the pem tab, set the key path, run `verify_pem_key {path}`. Else switch to the ssh tab. If `ignoredKey` -> info note "Filled IP/Username, but ignored the -i value because it isn't a key file path. Choose the key on the .pem tab if needed."
   (Server Name is not set from the paste; it defaults on save, 3.8.)

Test vectors:
| Input | Result |
|---|---|
| `ssh root@10.0.0.5` | user root, host 10.0.0.5, port 22, ssh tab |
| `ssh -i ~/.ssh/a.pem ubuntu@ec2.example.com -p 2222` | pem tab, key `~/.ssh/a.pem`, port 2222 |
| `ssh deploy@host:2200` | port 2200 |
| `ssh -p 70000 a@b` | error out of range |
| `ssh -i AAAAB3NzaC1yc2EAAAADAQABAAABAQ a@b` | fields filled, ignoredKey note |
| `-----BEGIN OPENSSH PRIVATE KEY-----...` | keyMaterial error |

### 3.3 Import from ~/.ssh/config

- Invoke `read_ssh_config_hosts` -> 
  ```
  { found: bool, path: string, hosts: [ {alias, hostName, port, user, identityFile, proxyJump, proxyCommand} ],
    includeCount: number, skippedPatterns: [string], truncated: bool }
  ```
  Errors carry kind `permission_denied` | `read_failed` | `not_available`.
- Backend behaviour to implement natively: parse `~/.ssh/config` and its `Include`s; skip wildcard `Host` patterns (`*`, `?`, `!`) into `skippedPatterns`; one entry per concrete alias; expand `~` in IdentityFile.
- Status line: "Found N hosts in ~/.ssh/config" / "No hosts in <path>" / "No ~/.ssh/config on this computer".
- List: show a search box when there are more than 8 hosts. Each row: alias, `user@host:port`, and an "Added" chip if a saved connection has the same host+user+port.
- Pick a row -> fill the form:
  - serverName = alias (first 50 chars)
  - ipAddress = hostName || alias
  - port = port || 22
  - username = user
  - proxyCommand = proxyCommand, else if proxyJump: `ssh` + (` -J <hops except last>` if more than one hop) + (` -p <port>` if the last hop has a port) + ` -W %h:%p <last hop host>`
  - identityFile -> switch to pem tab, set key path, verify.
  - Status: "Imported “<alias>” from <path>".

### 3.4 Tabs

- "SSH-based Connection" (`connectionType: "ssh"`): uses ssh-agent / default keys, or a password.
- ".pem Key-based Connection" (`connectionType: "pem"`): uses a chosen private key file, optionally plus a password.

### 3.5 Fields and validation

| Field | Rules | Copy |
|---|---|---|
| Server Name | required; not whitespace-only; max 50 with live counter `n/50` | placeholder "My Development Server" |
| IP Address or Host | required; IPv4 `^(25[0-5]\|2[0-4]\d\|1?\d?\d)(\.(25[0-5]\|2[0-4]\d\|1?\d?\d)){3}$` or hostname `^(?=.{1,253}$)([a-zA-Z0-9]([a-zA-Z0-9-]{0,61}[a-zA-Z0-9])?)(\.[a-zA-Z0-9]([a-zA-Z0-9-]{0,61}[a-zA-Z0-9])?)*$` | placeholder `192.168.1.1` |
| Port | required; whole number 1..65535; default 22 | "Please enter a port." / "Port must be a whole number between 1 and 65535." |
| Username | required; `^[a-zA-Z0-9._-]+$`; max 50 | If it contains uppercase: amber note with action button "Use “<lowercase>”" that lowercases it |
| Type (Optional) | select: Production (`production`, `#35b729`), Staging (`staging`, `#a855f7`), Development (`development`, `#9ca3af`); clearable | |
| Key file (pem tab only) | required on pem tab; must verify | see below |
| Key password | shown only when the key is encrypted and supported | see below |
| "Server is password protected" toggle | | tooltip differs per tab (ssh: server asks for a password; pem: server asks for a password in addition to the key) |
| Password | required when toggle on and no saved password | |
| Advanced options > Proxy Command | optional; max 300; no line breaks or control chars ("Cannot contain line breaks or control characters.") | placeholder `ssh -W %h:%p user@bastion`; collapsed section header shows "· proxy set" when non-empty |

The exact IP/hostname regexes above are the intent (IPv4 dotted quad or RFC-1123 hostname); CtrlOps uses an equivalent combined regex.

Key file (pem tab):
- Button "Browse Key" -> native open panel (`pick_private_key_file`, no extension filter; default dir `~/.ssh`) -> path.
- Also a manual path text input.
- After a path is set: `verify_pem_key {path}` -> bool. False -> error "Invalid or corrupted PEM file detected." True -> show the selected file card (file name + full path, "x" to clear).
- Then `inspect_key_file {path}` -> `{exists, format, keyType, encrypted, supported}`. If `encrypted && supported`: show "Key password" field with "Remember on this device". If `!supported`: show the unsupported hint (4.3, keyFile hints).
- Key passwords typed but not remembered are cached in memory for the app session in a map keyed by key path.

Password block (toggle on):
- Password input; checkbox "Remember password on this device" (default on).
- Edit mode with a saved password: placeholder "••••••••••••" and helper "Password saved & hidden — leave blank to keep it…". Blank keeps it.

### 3.6 Submit and duplicates

On "Connect" (new) / "Update Connection" (edit):
1. Trim all text fields. Run validation; show inline errors.
2. Duplicate checks against other saved records:
   - same `username` + `ipAddress` + `port` -> blocking error "You already have a connection to this exact server (IP, Port, and Username)."
   - same `serverName` (case-insensitive) -> non-blocking warning `A server named "<name>" already exists…`.
3. Edit mode where no connection-relevant field changed (host, port, username, connectionType, key path, password, key password, proxy) -> save without testing, close.
4. Otherwise run the connection test (3.7).

### 3.7 Connection test (dialog)

New connection: the test dials on the current tab's main session id, so a passing test can open the server without a second dial.

Phases and footer:
| Phase | Body | Footer |
|---|---|---|
| form | form | "Cancel", primary "Connect" / "Update Connection" |
| connecting | 3-step progress | "Cancel" (aborts, disconnects) |
| passed | success tick | "Opening server" (new; auto-navigates) / "Connected" (edit) |
| failed | diagnosis | "Back to edit", "Retry", "Save anyway" (danger; saves without a passing test) |

Progress steps (nodes "This machine" -> "SSH link" -> "Server"):
- DIAL: "Reaching <host>:<port>…" (from start)
- LINK: "Signing in as <user>…" (on the first `ssh:log` event for this session with `stage` in `handshake|auth|ready`)
- SERVER: "Opening the server…" (after `ssh_connect` resolves, run `ssh_execute_command {sessionId, command: "pwd"}`; success = pass)
- After 5 s: subtitle "Taking longer than usual…". Hard timeout 45 s -> fail with errorKind `PreflightTimeout`.
- Elapsed seconds shown next to the label.

Edit mode test uses a throwaway session (`test-ssh-connection-modal` for ssh, `test-ssh-pem-connection` for pem) and always `ssh_disconnect`s it afterwards.

Failure screen:
- Title, cause, and fix from the error mapping (4.3).
- "Copy report" copies a plain-text report:
  ```
  CtrlOps — connection failure report

  Server      <serverName or ip>
  Address     <user>@<ip>:<port>
  Auth        PEM key + password | PEM key | Password | SSH agent / key
  Key         <key line, if any>
  Proxy       <proxyCommand, if any>
  Failed at   <step name>
  Duration    <s.s>s
  Error       <errorType>/<errorKind>
  Message     <message>
  Server offers  <availableMethods joined by ", ">
  Tried          <attemptedMethods joined by ", ">
  ```

On pass (new): save the record (3.8) with `lastConnected=now`, `connectCount=1`, toast "Connection added successfully!", claim tab, navigate to the workspace (`firstConnect: true`).
On pass (edit): save, toast "Connection updated successfully!".
Edit save when the server is open in another tab: modal "“<name>” is open in another tab" with button "Close tab & update" (closes that tab with disconnect, then saves). Saving an edit always disconnects any existing session for that server.

### 3.8 Stored connection record

```
{
  id: number,                     // Date.now() at creation
  serverName: string,             // default "<username>@<ipAddress>" if empty at save
  ipAddress: string,
  port: number,                   // default 22
  username: string,
  type: "production"|"staging"|"development"|string|null,
  connectionType: "ssh" | "pem",
  proxyCommand: string | null,
  pemKeyPath: string | null,      // pem only
  pemKeyName: string | null,      // file name for display
  authMethod: "key" | "password",
  password: string | null,        // secret
  savePassword: boolean,
  passwordProtected: boolean,     // toggle state
  keyPassword: string | null,     // secret
  saveKeyPassword: boolean,
  sudoPassword?: string,          // secret, section 4.6
  lastConnected: ISO string | null,
  connectCount: number
}
```

Auth rule on save:
- toggle off -> `authMethod: "key", password: null, savePassword: false`
- toggle on and remember on -> `authMethod: "password", password: <pw>, savePassword: true`
- toggle on and remember off -> `authMethod: "password", password: null, savePassword: false` (password kept only in memory for this connect)
- Same pattern for `keyPassword` / `saveKeyPassword`.

### 3.9 Storage (CtrlOps and Rigs)

CtrlOps:
- IndexedDB database `DevOpsFlow` (version 21), object store `connections`, keyPath `id`.
- Every record is encrypted whole: stored as `{id, iv, ciphertext, v: 1}`, AES-GCM-256, 12-byte random IV, base64 fields; plaintext is the JSON record.
- Master key: random 256-bit raw key, base64, stored in the OS keychain via `vault_get_master_key` / `vault_set_master_key` (localStorage fallback). A record that fails to decrypt renders as "Decryption Failed".

Rigs recommendation:
- Store non-secret fields (everything except `password`, `keyPassword`, `sudoPassword`) in a local store (SwiftData/SQLite/JSON in Application Support).
- Store each secret as its own Keychain generic-password item: service `rigs.connection`, account `<id>.password` / `<id>.keyPassword` / `<id>.sudoPassword`, accessibility `kSecAttrAccessibleWhenUnlockedThisDeviceOnly`.
- Delete secrets when the record is deleted or when "remember" is turned off.
- UI copy "Your keys and passwords stay on this device." stays true.

---

## 4. Connection lifecycle

### 4.1 Backend commands and events

| Invoke | Args | Returns |
|---|---|---|
| `ssh_connect` | `{sessionId, config:{host, username, privateKey, keyPassword, password, port, proxyCommand}}` | `{serverBanner, detectedOS}` |
| `ssh_disconnect` | `{sessionId}` | - |
| `ssh_execute_command` | `{sessionId, command, timeoutMs?}` | `{stdout, stderr, exitCode}` (older paths return a string) |
| `ssh_execute_command_with_stdin` | `{sessionId, command, stdin}` | same |
| `ssh_session_health` | `{sessionId}` | `{state, errorKind, message, ms}` |
| `ssh_open_shell` | `{sessionId: shellKey, cols, rows, onData: Channel}` | - |
| `ssh_write` | `{sessionId: shellKey, data}` | - |
| `ssh_resize` | `{sessionId: shellKey, cols, rows}` | - |
| `ssh_close_shell` | `{sessionId: shellKey}` | - |
| `probe_host_reachable` | `{host, port}` | `{reachable, kind, message}` |
| `get_session_sudo_password` | `{sessionId}` | string or null |

Config builder: `host = ipAddress || host`, `username`, `port = parseInt(port) || 22`, `privateKey = pemKeyPath || path || null` (a file path; backend reads it), `keyPassword = typed || saved || cached || null`, `password = typed || saved || null`, `proxyCommand || null`.

Events from backend:
- `ssh:log` payload `{sessionId, stage: "handshake"|"auth"|"ready", message}` - progress.
- `ssh:terminal-close` payload `{sessionId (shellKey), reason, error, exitCode, exitSignal}` - a shell ended.
- Shell output arrives on the `onData` channel (CtrlOps also re-emits as `${shellKey}-shell-output`).

Backend expectations for Rigs (native SSH; libssh2 or similar, or spawn `/usr/bin/ssh`): support password, keyboard-interactive (single password prompt), public key from file (OpenSSH, PEM RSA/EC/Ed25519; encrypted with passphrase), ssh-agent (`SSH_AUTH_SOCK`) and default keys (`~/.ssh/id_ed25519`, `id_ecdsa`, `id_rsa`) for the "ssh" type, and `ProxyCommand` (run via `/bin/sh -c` with `%h`, `%p`, `%r` substituted; use its stdio as the transport).

### 4.2 Connect flow (workspace mount)

1. Load the record by id. Not found: toast "Connection not found" and go back to Home. Storage error: toast "Failed to load connection details".
2. Merge any in-memory password from route state.
3. Status `connecting`. Dial with `ssh_connect` (client-side timeout 130 s).
4. Windows check: if `detectedOS === "windows"` -> blocked. Else if the banner contains "OpenSSH" and not "windows"/"win32" (case-insensitive) -> OK. Else run `uname -s`: `linux` or `darwin` -> OK; `mingw`/`msys`/`cygwin`/`windows_nt` or a non-zero exit -> blocked.
   Blocked screen: title "Windows servers are not supported", details "This server is running Windows, which is not supported.", the server banner, and a list of supported OSes (Linux distributions, macOS). Disconnect.
5. Connected: status `connected`, `connectedAt = now`, start the health monitor (4.5), fetch server time (1.7), run the role probe (4.6), open the first terminal (5).
6. Error: map (4.3). If the error means "a password/key password is needed", go to the reconnect-needs-password state (4.4) instead of a hard error. Otherwise show the error panel: title "Connection Failed", message, details, "Reconnect" button.

### 4.3 Error model and messages

Error object: `{errorType, errorKind, message, friendlyMessage, attemptedMethods, availableMethods, details?}`.
- `errorType`: `auth` | `network` | `keyFile` | `protocol` | `validation` | `unsupported`.
- `errorKind` examples: `HostNotFound`, `ConnectionRefused`, `Timeout`, `PreflightTimeout`, `CodeRequired`, `PasswordChangeRequired`, `PasswordRequired`, `WrongPassword`, `NotFound`, `WindowsServer`.

Message mapping (use `friendlyMessage` if present, else):
| Condition | Message |
|---|---|
| network / HostNotFound | "Cannot reach server. Please check the IP address." |
| network / ConnectionRefused | "Nothing is listening on that port - SSH may be stopped, running on a different port, or blocked by a firewall." |
| network / Timeout | "Connection timed out - the server may be offline, or a firewall may be dropping the connection." |
| network / other | "Network error. Please check your connection." |
| auth, password tried | "The server rejected this login. Check the password - and that the account "<user>" still exists…" |
| auth / other | "Authentication failed. Please check your credentials." |
| string error | the string |
| fallback | "Connection failed" |

keyFile / auth hints (shown as the "fix" line):
- `CodeRequired`: the server wants a one-time code (2FA) which is not supported; use a key or disable the code for this user.
- `PasswordChangeRequired`: the password has expired; log in once with a regular terminal and change it.
- Server password needed with a key: turn on "Server is password protected".
- Unsupported key: chacha20-encrypted keys and `sk-` (security key) types are not supported; `.ppk` files must be converted to OpenSSH; re-encrypt with `ssh-keygen -p -Z aes256-ctr -f <key file>`.
- `NotFound`: the key file was moved or deleted; choose it again in Edit.
- `PasswordRequired` / `WrongPassword` (keyFile): prompt for the key password; on wrong password, forget the cached/saved key password.

### 4.4 Reconnect

Triggers: session lost (health monitor), shell write fails with `/not found|disconnected/`, command error that health confirms, wake from sleep, network back online.

Policy:
- Backoff gaps 2 s, 5 s, 10 s, 20 s (then repeat 20 s); max 5 tries; total budget 180 s; each gap jittered ±20%.
- Do not dial while offline; wait for the `online` event (phase `waitingNetwork`).
- Phases: `idle`, `waitingNetwork`, `retrying`, `needsPassword`, `stopped`, `gaveUp`.
- Auto-reconnect only if the session had connected at least once in this tab and the loss did not need credentials.

Banner (top of workspace content) copy:
- retrying: "Connection to <name> was lost. Reconnecting… (try i of 5)" plus "Next try in N s." and a "Reconnect now" button.
- waitingNetwork: "It reconnects when the network is back."
- needsPassword: "Enter the password to reconnect." with button opening the prompt.
- gaveUp: "Could not reconnect to <name>." with "Reconnect".
- stopped / never connected: "Not connected to <name>." with "Reconnect".

Reconnect dial:
1. Resolve credentials: password = saved; if none and auth class is password (or passwordProtected or a previous attempt asked): prompt "Password required to reconnect". Key password = saved or cached; if none and the key is encrypted: prompt "Key password required to reconnect". Cancel -> stop.
2. Status `connecting` (`reconnecting` in the pill while in the auto loop). Reset latency.
3. `ssh_connect` with same session id.
4. Success: status `connected`, toast "Reconnected successfully" (skip toast if quiet), cache the typed key password, reopen shells (terminals show their reconnect overlay until reopened), dispatch "session restored".
5. Failure: if key password error -> forget it. Non-quiet: status `error`, panel title "Reconnection Failed", toast "Couldn't reconnect to <name>".
6. Ignore the result if the user left the tab meanwhile (disconnect the fresh session).

Top-tab attention: while the server tab is disconnected (and not active), show the amber dot.

### 4.5 Health monitor (keepalive)

- `ssh_session_health {sessionId}` -> `state`: `alive` | `busy` | `dead` | `missing` | `timeout` | `error`. Client-side timeout 15 s counts as `timeout`.
- Heartbeat every 45 s while connected.
- On `timeout`: recheck after 5 s.
- `dead` or `missing` -> lost immediately. 3 consecutive `timeout`s or 3 consecutive `error`s -> lost. Any `alive`/`busy` resets counters. While timeouts are accumulating, the pill shows "NOT RESPONDING".
- Sleep detection: a 10 s ticker; if the gap between ticks is > 90 s, run a check immediately (reason `afterSleep`).
- Also check on window becoming visible/active (throttled to once per 10 s) and on the network `online` event.
- Lost -> emit `${sessionId}-session-lost` with `{reason, afterSleep, errorKind}` -> status `disconnected` -> reconnect policy (4.4).
- Backend should additionally set SSH-level keepalive (e.g. ServerAliveInterval-equivalent ~30 s) so idle sessions survive NAT timeouts.

### 4.6 Role and sudo detection

Run once after connect via `ssh_execute_command` (with stdin variant when a sudo password is known):

```
sh -c 'export PATH="$PATH:/usr/sbin:/sbin:/usr/local/sbin"
echo "##ROLEGRP|$(id -nG)"
if [ "$(id -u)" = "0" ]; then echo "##AUDITELEV|root|uid0"; exit 0; fi
f=/etc/shadow; [ -e "$f" ] || f=/etc/master.passwd; [ -e "$f" ] || f=/etc/sudoers
if sudo -n head -c1 "$f" >/dev/null 2>&1; then echo "##AUDITELEV|sudo|nopass"; exit 0; fi
# only when a password is available (sent on stdin, read into a var, never on the command line):
IFS= read -r PW; if printf "%s\n" "$PW" | sudo -S -p "" head -c1 "$f" >/dev/null 2>&1; then echo "##AUDITELEV|sudo|password"; else echo "##AUDITELEV|none|rejected"; fi
# without password: echo "##AUDITELEV|none|needpw"
'
```
Parse lines starting with `##ROLEGRP|` (space-separated groups) and `##AUDITELEV|<level>|<how>`.

Role mapping:
| Evidence | role | verified |
|---|---|---|
| elevation `root` or `sudo` | `sudo` | yes |
| groups include `sudo`, `wheel`, or `admin` | `sudo` | no |
| groups include both `adm` and `systemd-journal` | `restricted` | - |
| otherwise | `standard` | - |

Role badge in the header: "sudo" / "root" / "standard" / "restricted". Hints:
- verified sudo: "Admin - this login can run any command with sudo. Proven on connect."
- standard: "A normal login - no admin…" (cannot run sudo commands).

Sudo password:
- Resolution order: `connection.sudoPassword` (saved), then `connection.password` (the login password often equals the sudo password), then `get_session_sudo_password {sessionId}` (in-memory, per tab).
- Prompt UI (inline warning block): prompt text (or rejected text "The sudo password is not correct."), password input placeholder "Sudo password" (Enter submits), checkbox "Remember password on this device" (saves `sudoPassword` to the record/Keychain), scope note "Kept in memory for this tab only. Never written to disk or into a command."
- If a saved sudo password is rejected: delete it and show "The saved sudo password did not work. CtrlOps deleted it."
- Running a privileged command:
  - with password: command `IFS= read -r __AUDIT_PW; sudo() { printf '%s\n' "$__AUDIT_PW" | command sudo -S -p '' "$@"; }; sudo sh -c '<cmd>'`, password passed as stdin via `ssh_execute_command_with_stdin`.
  - without: `sudo -n sh -c '<cmd>'`.
- Rigs only needs this for the role badge in v1 (the terminal itself is interactive; the user types sudo there).

### 4.7 Server OS detection

Probe (one `ssh_execute_command`):
```
echo "---OS---"
ID=; VERSION_ID=; ID_LIKE=; PRETTY_NAME=; UBUNTU_CODENAME=; VERSION_CODENAME=; DEBIAN_CODENAME=
[ -r /etc/os-release ] && . /etc/os-release
printf 'id=%s\nversionId=%s\nidLike=%s\nname=%s\n' "$ID" "$VERSION_ID" "$ID_LIKE" "$PRETTY_NAME"
printf 'ubuntuCodename=%s\nversionCodename=%s\ndebianCodename=%s\n' "$UBUNTU_CODENAME" "$VERSION_CODENAME" "$DEBIAN_CODENAME"
printf 'arch=%s\n' "$(uname -m)"
echo "---PKG---"
for m in apt-get dnf yum zypper apk pacman; do command -v $m >/dev/null 2>&1 && { echo "pm=$m"; break; }; done
command -v sudo >/dev/null 2>&1 && echo "sudo=yes" || echo "sudo=no"
echo "---ACCESS---"
echo "uid=$(id -u)"
# sudo=root if uid 0; else run `sudo -n true`: ok -> nopass; error text contains
# "not in the sudoers" | "may not run sudo" | "not allowed to" -> none; other error -> password;
# no sudo binary -> missing. Also print sudoMsg=<first line of sudo stderr>
```
Parse: split on lines `---NAME---`; inside each section parse `key=value` lines.

OS family mapping (`id`, `idLike`):
- `ubuntu`, `debian`, `rocky`, `almalinux`, `fedora`, `amzn`, `rhel` -> itself.
- `centos`, `ol`, or idLike contains `rhel` -> `rhel`.
- else idLike contains `ubuntu` -> `ubuntu`; contains `debian` -> `debian`; else `other`.

Fallback detection (simpler): `cat /etc/os-release` and print `OS_DETECTED: ID=<id> ID_LIKE=<like>`, else `uname -a`.

Install-command builder (used by features that install packages; keep as a utility):
- debian-like: `DEBIAN_FRONTEND=noninteractive NEEDRESTART_MODE=a NEEDRESTART_SUSPEND=1 apt update && DEBIAN_FRONTEND=noninteractive NEEDRESTART_MODE=a NEEDRESTART_SUSPEND=1 apt install -y <pkg>`
- fedora: `dnf install -y <pkg>`
- rhel / amzn / centos: `yum install -y <pkg> || dnf install -y <pkg>`

Rigs v1 use: show `name` (PRETTY_NAME) and `arch` in the terminal info popover or header tooltip.

---

## 5. Terminal (non-AI)

### 5.1 Terminal tabs bar

Shown above the terminal area, inline variant.
- One terminal tab = one PTY channel (shell key, section 0).
- Terminal object: `{id: uuid, shellIndex, name: "Terminal N", nameIsCustom: false}`. Persisted into the top tab's `terminals` (1.3) as `{id, shellIndex, name, nameIsCustom}`.
- Initial: one terminal, shellIndex 1, "Terminal 1".
- "+" button, label "New terminal". New terminal gets `shellIndex = max+1` and name "Terminal N" with the lowest free N. It becomes active.
- Limit: 6 live terminals per server (CtrlOps cap `6`). At the cap "+" is disabled, tooltip "Terminal limit reached (6)", and attempting shows "6 live connections are open. Close one to open another." A warning toast appears when reaching 4 open terminals (soft cap; the server's `MaxSessions` default is 10 and each terminal is one channel).
- Rename: double-click or context menu. Trimmed, max 50 chars. Empty or matching `^Terminal (\d+)$` resets to an auto name.
- Context menu: "Rename", "Reset name", "Close", "Close other terminals", "Close terminals to the right". Drag to reorder.
- Close confirm: title "Close <name>?" or "Close N terminals?", body "Any command still running in it will be stopped.", confirm "Close". On confirm: `ssh_close_shell {sessionId: shellKey}` for each; activate the left neighbour.
- Terminals are rendered ordered by shellIndex but displayed in tab order; inactive terminals stay mounted (hidden) so their buffers persist.

Right side of the bar (Rigs keeps):
- Info (i) icon with tooltip. Rigs copy: "Terminal - a secure, fast terminal on this server. Use it like your local terminal. Each tab is its own shell." (CtrlOps copy mentions AI; drop those parts.)
- View toggle "Terminal" / "Block view" (5.7). Optional for v1.
- "Suggestions" switch with a gear "Suggestion settings" (5.6).
- "Split" button, title "Split terminal side by side" (5.8).
- Dropped: "Ask AI", "Scripts" (Scripts runs saved Script Directory entries, which is out of scope).

### 5.2 xterm options (match in SwiftTerm or equivalent)

```
cursorBlink: true
cursorStyle: "bar"
cursorWidth: 2
smoothScrollDuration: 0
scrollSensitivity: 2
fastScrollSensitivity: 10
scrollback: 5000
convertEol: true
fontFamily: "'JetBrains Mono', 'Fira Code', 'Consolas', monospace"
fontSize: 14
fontWeight: 500
fontWeightBold: 700
theme: { background: "#1e1e1e", foreground: "#d4d4d4", selectionBackground: "rgba(255,255,255,0.3)" }
```
- Container: rounded 12 px (`rounded-xl`), background `#1e1e1e`, padding 16 px.
- Scrollbar: 8 px, transparent track, thumb `rgba(255,255,255,0.25)`, hover `rgba(255,255,255,0.4)`, radius 8.
- Fonts are preloaded (400/500/700 JetBrains Mono 14 px) before the first terminal opens so cell metrics are right.
- Addons: Fit (auto cols/rows to container), Search.
- The terminal is focused when its tab becomes active.

### 5.3 Shell I/O

- Open: `ssh_open_shell {sessionId: shellKey, cols, rows, onData}` after the main session is connected and the terminal has been fitted (so the first size is right). Request a PTY with `TERM=xterm-256color`.
- Output: write bytes from `onData` to the terminal (UTF-8 streaming decoder).
- Input: every keystroke/paste goes to `ssh_write {sessionId: shellKey, data}`. Writes are serialised per shell key (queue; one in flight). Input typed during a resize is queued and flushed after it.
- Write error whose message matches `/not found|disconnected/i` -> mark this shell closed and show the overlay (5.5).
- `ssh:terminal-close` for this key -> mark closed, show "Session ended (exit <code>)." / "Session closed." in the overlay.

### 5.4 Copy and paste

- Cmd+C: copy the selection if any (Mac). On non-Mac: Ctrl+C copies only when there is a selection, otherwise it is sent to the shell as `\x03`.
- Cmd+V (Mac): paste. Ctrl+V on non-Mac.
- Clipboard access via native pasteboard (CtrlOps: `clipboard_read_text`, `clipboard_write_text {text}`). Empty/unavailable clipboard: toast "Paste failed — clipboard is empty or unavailable".
- Paste respects bracketed paste mode if the shell enabled it.
- Right-click context menu: "Copy" (disabled without selection), "Paste", "Clear Buffer" (clear scrollback and screen locally), "Reset Session" (close and reopen the PTY for this terminal).
- Cmd+F: toggle the search box (placeholder "Search...", Enter = find next, Shift+Enter = previous, Esc closes).

### 5.5 Disconnected overlay

Covers the terminal when its shell is not open:
- Main session disconnected: alert "Disconnected" + "Reconnect" button (runs 4.4 reconnect).
- Never connected in this terminal: "Not connected" + "Press Reconnect to open a shell here." + "Reconnect".
- Reconnecting: spinner, "Reconnecting…".
- Shell open error: show the error message.
After the main session reconnects, each terminal reopens its shell automatically (`autoOpen`), keeping the old buffer above.

### 5.6 Resize protocol

- ResizeObserver on the container, debounced 150 ms; compute cols/rows with Fit; skip if unchanged.
- To keep the user's half-typed command line intact (readline redraw issues), CtrlOps does:
  1. If the terminal is on the normal buffer (not alternate screen, i.e. not inside vim/htop): send `\x05` (Ctrl-E, move to end of line) as a probe and watch output.
     - If the echo contains literal `^E` the shell is not readline: send `\x7f` (erase that echo) and just resize.
     - Else send `\x15` (Ctrl-U, cut line), resize, then `\x19` (Ctrl-Y, yank it back).
  2. Resize = local terminal resize + `ssh_resize {sessionId: shellKey, cols, rows}`.
  3. Wait for output to go quiet: 120 ms with no output, max 1200 ms.
- Alternate buffer: just resize.
- Show overlay "Resizing terminal…" if the sequence takes longer than 200 ms.
- Rigs may implement only steps 2 (plain resize + SIGWINCH via channel window-change) for v1; the probe trick is optional polish.

### 5.7 History, suggestions, block view (optional, non-AI)

Command history (local, per server+terminal key):
- localStorage `ctrlops.termhist.<key>`: ordered list of executed commands, max 500.
- localStorage `ctrlops.termfreq.<key>`: command -> count, max 2000 entries.

Suggestions (autocomplete) - toggle persisted `ctrlops.terminal.autocomplete` (default off); prefs `ctrlops.terminal.autocomplete.prefs` default:
```
{ tabBehavior: "completions", openWhileTyping: true, autosuggestions: true, showHint: true }
```
Settings menu items: "Tab key behavior" (options "Open completions menu" = `completions`, "Accept auto suggestion" = `accept`); "Open completions menu as you type"; "Auto suggestions" (inline grey ghost text from history); "Show auto suggestion keybinding hint".
Generators (each via `ssh_execute_command {sessionId, command, timeoutMs}`):
- Commands on PATH (cache 24 h in `ctrlops.hostcmds.<key>`):
  `echo "$PATH" | tr ':' '\n' | while IFS= read -r d; do [ -d "$d" ] && ls -1 "$d" 2>/dev/null; done | sort -u | head -6000`
- Files/dirs for path arguments: `ls -1ap <dir> | head -400`
- Also: systemd units, docker containers, ssh hosts from `~/.ssh/config`, git refs, npm scripts, pm2 names (contextual).

Block view - toggle persisted `ctrlops.terminal.blocks` (default off). Needs bash or zsh ("Block view needs bash or zsh. This session runs <shell>."). On enable, inject OSC 133 shell integration by writing to the shell:
```
eval "$(printf %s '<base64 script>' | base64 -d)" # ctrlops-blocks
```
The script defines `__co_pre`/`__co_exec` hooks (zsh precmd/preexec; bash PROMPT_COMMAND + DEBUG trap) that emit OSC 133 A/B/C/D marks, appends the 133;B mark to PS1, and sets `__CO_BLOCKS=2`. The UI groups output into command blocks using those marks. Defer to a later version in Rigs.

### 5.8 Split

- Per top tab flag `splitTerminal` (persisted, 1.2). Toggle button "Split" / "Close split".
- When on, the workspace shows two panes side by side; the right pane is a terminal (in CtrlOps the left is the File Manager and the right is a terminal; the right pane `cd`s to the current file-manager directory on open). Divider is draggable; ratio persisted in localStorage `ctrlops_fm_split_ratio` (default 0.5, clamped 0.25..0.75).
- Rigs (no file manager): split shows two terminal panes side by side, each bound to its own terminal tab (left = active terminal, right = next terminal or a new one). Same ratio persistence and clamps. Releasing the server resets `splitTerminal=false`.

---

## 6. SSH Setup page

Home sidebar item "SSH Setup". Completion flag localStorage `ctrlops.sshSetupCompleted` = "true" after "Complete setup".

Header: "SSH Setup" - "Get your machine ready to connect - install SSH, pick a key, add it to your servers."
Stepper with 3 steps; footer buttons "Previous", "Next", and on the last step "Complete setup" (returns to All Servers).

### Step 1 - SSH Installation
- Invoke `check_ssh_installation` -> `{installed, version, error}` (native: run `ssh -V`, read stderr, e.g. `OpenSSH_9.6p1, LibreSSL 3.3.6`).
- Installed: success card "OpenSSH is installed" - "Detected <version>…". Auto-advance to step 2.
- Not installed: "OpenSSH not found" - "Please install SSH using one of the methods below." with copyable commands:
  - macOS: `brew install openssh`
  - Ubuntu: `sudo apt install openssh-client openssh-server`
  - Windows: `Add-WindowsCapability -Online -Name OpenSSH.Client` (drop in Rigs)
- Footer note: "Verify your version anytime with ssh -V".

### Step 2 - SSH Keys
- Invoke `check_ssh_keys` -> `{hasKeys, keys: [{name, privateKeyPath, type|keyType, bits|size, value|publicKeyContent}]}`. Native: scan `~/.ssh/*.pub` that have a matching private key; read the public key line; get type/bits via `ssh-keygen -l -f <pub>`.
- List title "Your SSH keys", count "N keys found". Each key card: name (file name), bits badge (e.g. "256 bits"), "Public key" read-only value (monospace, truncated), "Copy Key" button.
- Generator section: heading "Generate another key" (when keys exist) or "Don't have a key? Generate one"; note "Ed25519 is recommended - smaller and more secure than RSA."; buttons "Generate Ed25519 Key", "Generate RSA Key".
- Invoke `generate_ssh_key {keyType: "ed25519" | "rsa"}` -> `{success, error}`. Native equivalent: `ssh-keygen -t ed25519 -f ~/.ssh/id_ed25519 -N ""` (RSA: `-t rsa -b 4096 -f ~/.ssh/id_rsa`); never overwrite an existing file (pick a new name such as `id_ed25519_rigs` if taken). Success: toast "Generated <TYPE> key successfully!", refresh list, go to step 3. Failure: toast with `error`.

### Step 3 - Server Setup
- Public key list (same cards) with a "Refresh" button.
- "How to add your public key to the server":
  - "Method 1 · Recommended": `ssh-copy-id username@server-ip`
  - "Method 2": append the key to `~/.ssh/authorized_keys` on the server
  - "Method 3": paste the key in your cloud provider's dashboard (SSH keys section)
- Accordion "Detailed setup instructions":
  - `ssh-copy-id username@your-server-ip` with Copy
  - Manual steps:
    1. Copy the public key
    2. `ssh username@your-server-ip`
    3. `mkdir -p ~/.ssh`
    4. `echo "YOUR_PUBLIC_KEY" >> ~/.ssh/authorized_keys`
    5. `chmod 600 ~/.ssh/authorized_keys`
    6. `chmod 700 ~/.ssh`

---

## 7. Settings page

Title "Settings". Info line (Rigs copy): "App preferences that stay on this device."

CtrlOps Settings contains only two sections: Notifications (mostly AI) and Privacy (crash reports). Everything else in this spec is configured in place (sort, view, sidebar, terminal toggles). For Rigs:

### 7.1 Notifications (keep the non-AI part)

Storage: localStorage booleans (string "true"/"false"), defaults all `true`:
| Key | Label | Hint | Rigs |
|---|---|---|---|
| `ctrlops.notify.enabled` | "Desktop notifications" | "Only while CtrlOps is in the background. Inside the app the green dot on the tab shows it." | keep |
| `ctrlops.notify.aiApproval` | "AI needs your approval" | | drop |
| `ctrlops.notify.aiFinished` | "AI finished or stopped with an error" | | drop |
| `ctrlops.notify.serverNeedsYou` | "Server needs you" | "The connection dropped and reconnecting needs you." | keep |
| `ctrlops.notify.sound` | "Play a sound" | "The system's default notification sound." | keep |
| `ctrlops.notify.notch` | "AI answers in the notch" | | drop |

- Sub-toggles are disabled when the master is off, with reason "Turn on Desktop notifications first".
- Send rule: notify only if master on, kind on, and the app is not focused.
- "Server needs you" notification: title "<server name> needs you"; body "The connection dropped. Reconnecting needs your password" (reconnect needs password) or "The connection dropped and could not come back by itself" (gave up). Fallback name "Your server".
- System permission card ("System"): badge Allowed / Quiet / Blocked / Not asked / Unknown / Off; line "macOS decides if CtrlOps can show notifications."; path "System Settings › Notifications"; button "Allow notifications" (request authorization) or "Open settings" (URL `x-apple.systempreferences:com.apple.Notifications-Settings.extension`). Permission state texts:
  - authorized: "Allowed by macOS."
  - provisional: "Allowed quietly by macOS: they go to Notification Center without a banner."
  - denied: "Blocked by macOS. Allow CtrlOps in System Settings → Notifications."
  - notDetermined: "macOS has not asked yet. Allow it here, or macOS asks with the first notification."
  - unknown: "macOS did not say. If the test does not appear, check System Settings → Notifications."
  - "Could not open the system settings. Open them from the system menu." on failure.
- Test card: "Send a test notification" - "Sent 5 seconds after you press it. Switch to another app to see it the way a real one shows."; button "Send test"; countdown "Sending in N s…"; then "Sent. If nothing appeared, check the system permission above." or "Could not send the test notification." Test notification: title "Notifications are on", body adapted ("This is how Rigs tells you when a server needs you while you are in another app.").
- Permission consent memory: localStorage `ctrlops.notify.permission` = `{consent: "granted"|null, declines: 0..2, lastDeclineAt}`.

### 7.2 Privacy

CtrlOps: "Send crash reports" toggle (`crash_reports_get` / `crash_reports_set {enabled}`), a "What is sent" list, and "Open crash log folder" (`crash_log_folder_open`). Rigs: drop unless Rigs ships a crash reporter; if kept, default off and include "Open crash log folder" (reveal `~/Library/Logs/Rigs` in Finder).

### 7.3 Other persisted preferences (not on the Settings page)

| Key | Default | Section |
|---|---|---|
| `ctrlops.sortMode` | `newest` | 2.1 |
| `ctrlops.viewMode` | `comfortable` | 2.1 |
| `ctrlops.sidebar.collapsed` | `false` | 1.6 / 1.7 |
| `ctrlops.sidebar.sections` | all open | 1.6 |
| `ctrlops.tabs.session` | - | 1.3 |
| `ctrlops.terminal.autocomplete` | `false` | 5.7 |
| `ctrlops.terminal.autocomplete.prefs` | see 5.7 | 5.7 |
| `ctrlops.terminal.blocks` | `false` | 5.7 |
| `ctrlops.termhist.<key>` / `ctrlops.termfreq.<key>` | - | 5.7 |
| `ctrlops.hostcmds.<key>` | - (24 h cache) | 5.7 |
| `ctrlops_fm_split_ratio` | `0.5` | 5.8 |
| `ctrlops.sshSetupCompleted` | unset | 6 |

Rename the prefix to `rigs.` in Rigs.

---

## 8. Theme

Dark only.

Colour tokens:
| Token | Value | Use |
|---|---|---|
| primary / accent | `#35b729` | buttons, focus borders, CONNECTED, Production |
| primary hover border | `#35b72980` (50%) | input hover |
| accent light | `#7ee578` | connect icon |
| app background | `#020202` | body |
| base surface | `#0a0a0a` | antd colorBgBase, workspace sidebar |
| tab bar | `#060607` | top tab bar |
| card surface | `rgba(255,255,255,0.04)` with border `rgba(255,255,255,0.08)` | cards, chips |
| text primary | `#ffffff` / `rgba(255,255,255,0.85)` | |
| text secondary | `#9ca3af` | host line, placeholders |
| text muted | `#6b7280` | auth label, count chip |
| input border | `rgba(255,255,255,0.2)` | glass input; focus `#35b729` |
| danger | `#ef4444` (hover bg `#ef44441f`) | errors, delete, DISCONNECTED |
| warning | `#f59e0b` (RECONNECTING), `#e0a82e` (tab attention dot) | |
| info | `#3b82f6` | CONNECTING |
| staging | `#a855f7`, dev `#9ca3af`, custom `#38bdf8` | type pills |
| terminal bg / fg | `#1e1e1e` / `#d4d4d4` | xterm |
| Home background glow | radial `rgba(53,183,41,0.05)` at 10% 0%, `rgba(53,183,41,0.03)` at 90% 10% | Home page |

Radii: base 8; buttons 12; inputs 12; cards 14-16; modals 16; terminal container 12. Shadow: `0 8px 32px rgba(0,0,0,0.3)`. Focus ring: `rgba(53,183,41,0.2)`. Glass inputs use a 12 px backdrop blur on a transparent background.

Fonts:
- UI: system sans (`ui-sans-serif, system-ui` -> SF Pro on macOS); some headings use Inter.
- Monospace (hosts, commands, terminal, code): JetBrains Mono 400/500/700 (bundled, `font-display: swap`), fallbacks Fira Code, Consolas, `ui-monospace`, SF Mono, Menlo.
- Text selection is disabled app-wide except in inputs and the terminal (`user-select: none` on body).

---

## 9. Implementation checklist (order)

1. Connection store + Keychain secrets (3.8, 3.9).
2. All Servers page with cards/compact/table, search, tag filter, sort, delete (2).
3. Connection dialog with paste parser, ssh config import, validation, test (3).
4. Native SSH session service: connect, exec, health, shells, resize, proxy command, auth methods, errors (4.1-4.3).
5. Top tabs + persistence + shortcuts (1.2-1.4).
6. Workspace header, reconnect banner and policy, health monitor (1.7, 4.4, 4.5).
7. Terminal tabs, terminal view, copy/paste, search, resize, overlays (5.1-5.6).
8. Role probe + badge (4.6), OS probe (4.7).
9. SSH Setup (6), Settings notifications (7.1).
10. Optional: split (5.8), suggestions/history/block view (5.7), import/export (2.6).
