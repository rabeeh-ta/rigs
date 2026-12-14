//! SSH Access: who can sign in to this server with a key. Reads every login
//! account's authorized_keys (through sudo), groups identical keys across
//! accounts, flags the key this Mac connects with, and lets you add keys
//! (pasted or generated on the Mac), add users, revoke keys and delete
//! accounts, with guards against locking yourself out.

use super::{Ctx, sudo_exec};
use crate::overlay;
use crate::ssh::sh_quote;
use crate::theme::{MONO, Theme, alpha};
use crate::ui::{self, Tone};
use base64::Engine;
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_base::input::{InputEvent, InputState};
use gpui_base::{h_flex, v_flex};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::rc::Rc;

const KEY_TYPES: [&str; 7] = ["ssh-ed25519", "ssh-rsa", "ecdsa-sha2-nistp256", "ecdsa-sha2-nistp384", "ecdsa-sha2-nistp521", "sk-ssh-ed25519@openssh.com", "sk-ecdsa-sha2-nistp256@openssh.com"];

pub(crate) const SCAN: &str = r#"getent passwd | while IFS=: read -r u _ uid gid _ home shell; do
  case "$shell" in */nologin|*/false|*/sync|"") continue;; esac
  [ "$uid" -eq 0 ] || [ "$uid" -ge 1000 ] || continue
  [ "$u" = nobody ] && continue
  g=$(id -nG "$u" 2>/dev/null | tr ' ' ',')
  st=$(passwd -S "$u" 2>/dev/null | awk '{print $2}')
  sd=0; [ "$(id -u)" -eq 0 ] && sudo -n -l -U "$u" 2>/dev/null | grep -q '(ALL' && sd=1
  echo "@@USER|$u|$uid|$home|$shell|$g|$st|$sd"
  f="$home/.ssh/authorized_keys"
  if [ -f "$f" ]; then
    if [ -r "$f" ]; then echo "@@FILE|$(stat -c '%U|%a' "$f" 2>/dev/null)"; grep -v '^[[:space:]]*#' "$f" | grep -v '^[[:space:]]*$' | sed 's/^/@@KEY|/'; else echo "@@UNREADABLE"; fi
  fi
done
echo "@@ME|${SUDO_USER:-$(id -un)}"
echo "@@SSHD|$(sshd -T 2>/dev/null | grep -Ei '^(passwordauthentication|permitrootlogin|pubkeyauthentication|kbdinteractiveauthentication) ' | tr '\n' ';')"
who 2>/dev/null | awk '{print "@@WHO|" $1 "|" $NF}'
"#;

#[derive(Clone, Debug, Default)]
pub(crate) struct Account {
    pub name: String,
    pub uid: u32,
    pub home: String,
    pub shell: String,
    pub groups: Vec<String>,
    pub locked: bool,
    pub unreadable: bool,
    pub file_owner: String,
    pub keys: Vec<Key>,
    /// sudo rules give this account root (from `sudo -l`, root scans only).
    pub sudoer: bool,
}

impl Account {
    pub fn admin(&self) -> bool {
        self.uid == 0 || self.sudoer || self.groups.iter().any(|g| g == "sudo" || g == "wheel" || g == "admin")
    }
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Key {
    pub options: String,
    pub kind: String,
    pub data: String,
    pub comment: String,
}

impl Key {
    pub fn parse(line: &str) -> Option<Key> {
        let toks: Vec<&str> = line.split_whitespace().collect();
        let i = toks.iter().position(|t| KEY_TYPES.contains(t))?;
        let data = toks.get(i + 1)?.to_string();
        if data.len() < 50 {
            return None;
        }
        Some(Key { options: toks[..i].join(" "), kind: toks[i].to_owned(), data, comment: toks[i + 2..].join(" ") })
    }
    pub fn fingerprint(&self) -> String {
        match base64::engine::general_purpose::STANDARD.decode(&self.data) {
            Ok(blob) => format!("SHA256:{}", base64::engine::general_purpose::STANDARD_NO_PAD.encode(Sha256::digest(&blob))),
            Err(_) => "invalid key".into(),
        }
    }
    pub fn label(&self) -> &'static str {
        match self.kind.as_str() {
            "ssh-ed25519" => "ED25519",
            "ssh-rsa" => "RSA",
            k if k.starts_with("ecdsa") => "ECDSA",
            k if k.starts_with("sk-") => "SECURITY KEY",
            _ => "KEY",
        }
    }
    pub fn tone(&self) -> Tone {
        match self.kind.as_str() {
            "ssh-ed25519" => Tone::Success,
            "ssh-rsa" => Tone::Accent,
            k if k.starts_with("sk-") => Tone::Warn,
            _ => Tone::Muted,
        }
    }
    pub fn expiry(&self) -> Option<String> {
        let i = self.options.find("expiry-time=\"")? + 13;
        let s = &self.options[i..];
        let v: String = s.chars().take_while(|c| *c != '"').collect();
        (v.len() >= 8).then(|| format!("{}-{}-{}", &v[0..4], &v[4..6], &v[6..8]))
    }
    pub fn restricted(&self) -> bool {
        self.options.contains("no-port-forwarding") || self.options.contains("restrict")
    }
    pub fn line(&self) -> String {
        [self.options.as_str(), &self.kind, &self.data, &self.comment].iter().filter(|s| !s.is_empty()).cloned().collect::<Vec<_>>().join(" ")
    }
}

#[derive(Default)]
pub(crate) struct Scan {
    pub accounts: Vec<Account>,
    pub me: String,
    pub sshd: BTreeMap<String, String>,
    pub online: Vec<(String, String)>,
}

/// Root script: removes the key with this base64 `data` from each account.
pub(crate) fn revoke_script(data: &str, users: &[String]) -> String {
    let mut script = String::from("set -e\n");
    for u in users {
        script.push_str(&format!(
            "h=$(getent passwd {u} | cut -d: -f6); f=\"$h/.ssh/authorized_keys\"; if [ -f \"$f\" ]; then t=$(mktemp); grep -vF {d} \"$f\" > \"$t\" || true; cat \"$t\" > \"$f\"; rm -f \"$t\"; fi\n",
            u = sh_quote(u),
            d = sh_quote(data)
        ));
    }
    script
}

/// Script that appends `key` to an existing account's authorized_keys (root,
/// or the account itself), creating ~/.ssh with the right owner and modes.
pub(crate) fn add_key_script(user: &str, key: &Key) -> String {
    let u = sh_quote(user);
    format!(
        "h=$(getent passwd {u} | cut -d: -f6); [ -n \"$h\" ] || {{ echo 'No such account.'; exit 1; }}; g=$(id -gn {u}); install -d -m 700 -o {u} -g \"$g\" \"$h/.ssh\"; f=\"$h/.ssh/authorized_keys\"; touch \"$f\"\nif grep -qF {d} \"$f\"; then echo 'This key is already there.'; else printf '%s\\n' {line} >> \"$f\"; fi\nchown {u}:\"$g\" \"$f\"; chmod 600 \"$f\"\n",
        d = sh_quote(&key.data),
        line = sh_quote(&key.line())
    )
}

/// The public key this Mac signs in to `server` with, if it uses a key file.
pub(crate) fn mac_key(server: &crate::store::Server) -> Option<String> {
    match &server.auth {
        crate::store::Auth::Key { path } => {
            let p = crate::ssh::expand_tilde(path);
            std::fs::read_to_string(format!("{p}.pub")).ok().and_then(|s| Key::parse(s.trim())).map(|k| k.data)
        }
        _ => None,
    }
}

pub(crate) fn parse_scan(out: &str) -> Scan {
    let mut s = Scan::default();
    for line in out.lines() {
        let parts: Vec<&str> = line.splitn(8, '|').collect();
        match parts[0] {
            "@@USER" if parts.len() >= 7 => s.accounts.push(Account {
                name: parts[1].into(),
                uid: parts[2].parse().unwrap_or(0),
                home: parts[3].into(),
                shell: parts[4].into(),
                groups: parts[5].split(',').filter(|g| !g.is_empty()).map(String::from).collect(),
                locked: parts[6].trim() == "L",
                sudoer: parts.get(7).is_some_and(|v| v.trim() == "1"),
                ..Default::default()
            }),
            "@@FILE" => {
                if let Some(a) = s.accounts.last_mut() {
                    a.file_owner = parts.get(1).unwrap_or(&"").to_string();
                }
            }
            "@@UNREADABLE" => {
                if let Some(a) = s.accounts.last_mut() {
                    a.unreadable = true;
                }
            }
            "@@KEY" => {
                if let (Some(a), Some(k)) = (s.accounts.last_mut(), Key::parse(&line[6..])) {
                    a.keys.push(k);
                }
            }
            "@@ME" => s.me = parts.get(1).unwrap_or(&"").trim().to_owned(),
            "@@SSHD" => {
                for kv in line[7..].split(';') {
                    if let Some((k, v)) = kv.trim().split_once(' ') {
                        s.sshd.insert(k.to_lowercase(), v.to_owned());
                    }
                }
            }
            "@@WHO" if parts.len() >= 3 => s.online.push((parts[1].into(), parts[2].trim_matches(|c| c == '(' || c == ')').into())),
            _ => {}
        }
    }
    s
}

pub struct SshKeysView {
    ctx: Ctx,
    scan: Option<Scan>,
    loading: bool,
    error: Option<String>,
    elevated: bool,
    my_key: Option<String>,
    busy: HashSet<String>,
    query: Entity<InputState>,
    _sub: Subscription,
}

impl SshKeysView {
    pub fn new(ctx: Ctx, window: &mut Window, cx: &mut Context<Self>) -> Self {
        // The key this Mac signs in with: the server's identity file's .pub.
        let my_key = mac_key(&ctx.server);
        let query = ui::input(window, cx, "Filter keys and accounts…", "");
        let sub = cx.subscribe(&query, |_: &mut Self, _, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Change) {
                cx.notify();
            }
        });
        let mut v = SshKeysView { ctx, scan: None, loading: false, error: None, elevated: true, my_key, busy: HashSet::new(), query, _sub: sub };
        v.load(cx);
        v
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        self.loading = true;
        cx.notify();
        // Root sees every account; without sudo, fall back to the login user's own view.
        let can_sudo = self.ctx.info.sudo != "no";
        if can_sudo {
            sudo_exec(cx, &self.ctx.session.clone(), SCAN, |v: &mut Self, out, cx| match out {
                Ok(o) if o.ok() || o.stdout.contains("@@ME|") => v.loaded(o.stdout, true, cx),
                _ => v.load_plain(cx),
            });
        } else {
            self.load_plain(cx);
        }
    }

    fn load_plain(&mut self, cx: &mut Context<Self>) {
        let s = self.ctx.session.clone();
        crate::remote::run(cx, move || s.exec(SCAN), |v: &mut Self, out, cx| match out {
            Ok(o) => v.loaded(o.stdout, false, cx),
            Err(e) => {
                v.loading = false;
                v.error = Some(format!("{e:#}"));
                cx.notify();
            }
        })
        .detach();
    }

    fn loaded(&mut self, out: String, elevated: bool, cx: &mut Context<Self>) {
        self.loading = false;
        self.error = None;
        self.elevated = elevated;
        self.scan = Some(parse_scan(&out));
        cx.notify();
    }

    fn me(&self) -> String {
        self.scan.as_ref().map(|s| s.me.clone()).filter(|m| !m.is_empty()).unwrap_or_else(|| self.ctx.server.user.clone())
    }

    /// Runs a root script that ends in `echo __RESULT__:$?`, then reloads.
    fn mutate(&mut self, key: String, script: String, ok_msg: String, cx: &mut Context<Self>) {
        if !self.busy.insert(key.clone()) {
            return;
        }
        cx.notify();
        sudo_exec(cx, &self.ctx.session.clone(), script, move |v: &mut Self, out, cx| {
            v.busy.remove(&key);
            match out {
                Ok(o) if o.ok() => overlay::ok(cx, ok_msg),
                Ok(o) => {
                    let msg = o.stderr.trim().lines().last().unwrap_or("").to_owned();
                    let msg = if msg.is_empty() { o.stdout.trim().lines().last().unwrap_or("").to_owned() } else { msg };
                    overlay::err(cx, if msg.contains("Operation not permitted") { format!("{msg}. The file may be locked with chattr +i.") } else if msg.is_empty() { format!("Failed (exit {})", o.code) } else { msg });
                }
                Err(e) => overlay::err(cx, format!("{e:#}")),
            }
            v.load(cx);
        });
    }

    fn revoke(&mut self, key: Key, users: Vec<String>, cx: &mut Context<Self>) {
        let me = self.me();
        let mine = self.my_key.as_deref() == Some(key.data.as_str()) && users.contains(&me);
        let who = if users.len() == 1 { users[0].clone() } else { format!("{} accounts", users.len()) };
        let body = if mine {
            format!("This is the key Rigs uses to connect as {me}. If no other key or password works for {me}, you will be locked out of this server. Only continue if you have another way in.")
        } else {
            format!("Removes this key from {who}. Anyone using it can't start new sessions; sessions already open stay open until they disconnect.")
        };
        let script = revoke_script(&key.data, &users);
        let weak = cx.entity().downgrade();
        let label = if key.comment.is_empty() { key.label().to_owned() } else { key.comment.clone() };
        overlay::confirm(cx, format!("Revoke {label}?"), body, None, if mine { "Revoke anyway" } else { "Revoke" }, true, move |_, cx| {
            let (s, l, w) = (script.clone(), label.clone(), who.clone());
            let _ = weak.update(cx, |v, cx| v.mutate(format!("revoke:{}", &l), s, format!("Revoked {l} from {w}"), cx));
        });
    }

    fn remove_all(&mut self, user: String, cx: &mut Context<Self>) {
        let me = self.me();
        let script = format!("h=$(getent passwd {u} | cut -d: -f6); f=\"$h/.ssh/authorized_keys\"; [ -f \"$f\" ] && : > \"$f\"; true", u = sh_quote(&user));
        let weak = cx.entity().downgrade();
        let body = if user == me {
            format!("{user} is the account Rigs signs in with. Removing every key will lock you out unless a password login works.")
        } else {
            format!("Empties {user}'s authorized_keys. The account and its files stay; it just can't sign in with a key.")
        };
        overlay::confirm(cx, format!("Remove all keys from {user}?"), body, None, "Remove keys", true, move |_, cx| {
            let (s, u) = (script.clone(), user.clone());
            let _ = weak.update(cx, |v, cx| v.mutate(format!("clear:{u}"), s, format!("Removed every key from {u}"), cx));
        });
    }

    fn delete_user(&mut self, a: Account, cx: &mut Context<Self>) {
        let u = a.name.clone();
        let weak = cx.entity().downgrade();
        let script = format!(
            "u={q}; pkill -KILL -u \"$u\" 2>/dev/null; sleep 1; h=$(getent passwd \"$u\" | cut -d: -f6); b=/root/rigs-home-$u-$(date +%Y%m%d%H%M%S).tar.gz; [ -d \"$h\" ] && tar czf \"$b\" -C \"$(dirname \"$h\")\" \"$(basename \"$h\")\" 2>/dev/null && echo \"Home backed up to $b\"; userdel -r \"$u\" 2>&1 | grep -v 'mail spool' ; rm -f /etc/sudoers.d/90-rigs-\"$u\"; ! id \"$u\" >/dev/null 2>&1",
            q = sh_quote(&u)
        );
        overlay::confirm(
            cx,
            format!("Delete the account {u}?"),
            format!("Signs {u} out, backs up {} to /root as a .tar.gz, then deletes the account and its home folder. Processes running as {u} are stopped.", a.home),
            None,
            "Delete account",
            true,
            move |_, cx| {
                let (s, u2) = (script.clone(), u.clone());
                let _ = weak.update(cx, |v, cx| v.mutate(format!("del:{u2}"), s, format!("Deleted {u2}"), cx));
            },
        );
    }

    fn open_add(&mut self, user: Option<String>, new_user: bool, window: &mut Window, cx: &mut Context<Self>) {
        let accounts: Vec<String> = self.scan.as_ref().map(|s| s.accounts.iter().map(|a| a.name.clone()).collect()).unwrap_or_default();
        let weak = cx.entity().downgrade();
        let server = self.ctx.server.name.clone();
        let d = cx.new(|cx| {
            AddDialog::new(accounts, user, new_user, server, Rc::new(move |req: AddRequest, _, cx: &mut App| {
                let _ = weak.update(cx, |v, cx| v.apply_add(req, cx));
            }), window, cx)
        });
        overlay::open_modal(cx, d.into());
    }

    fn apply_add(&mut self, r: AddRequest, cx: &mut Context<Self>) {
        let u = sh_quote(&r.user);
        let mut script = String::from("set -e\n");
        if r.create {
            script.push_str(&format!("id {u} >/dev/null 2>&1 && {{ echo 'That account already exists.'; exit 1; }}\nuseradd -m -s /bin/bash {u}\npasswd -l {u} >/dev/null 2>&1 || true\n"));
            if r.admin {
                script.push_str(&format!(
                    "(getent group sudo >/dev/null && usermod -aG sudo {u}) || usermod -aG wheel {u}\nprintf '%s ALL=(ALL) NOPASSWD:ALL\\n' {u} > /etc/sudoers.d/90-rigs-{plain}\nchmod 440 /etc/sudoers.d/90-rigs-{plain}\nvisudo -cf /etc/sudoers.d/90-rigs-{plain} >/dev/null || {{ rm -f /etc/sudoers.d/90-rigs-{plain}; echo 'sudoers check failed'; exit 1; }}\n",
                    plain = r.user
                ));
            }
        }
        script.push_str(&add_key_script(&r.user, &r.key));
        let msg = if r.create { format!("Created {} with SSH access", r.user) } else { format!("Added the key to {}", r.user) };
        let saved = r.saved_to.clone();
        overlay::close_modal(cx);
        self.mutate(format!("add:{}", r.user), script, msg, cx);
        if let Some(p) = saved {
            overlay::ok(cx, format!("Private key saved on this Mac: {p}"));
        }
    }

    // ---- render ----

    fn render_keys(&self, t: &Theme, scan: &Scan, q: &str, cx: &mut Context<Self>) -> AnyElement {
        // One row per distinct key, listing every account that holds it.
        let mut keys: Vec<(Key, Vec<String>, bool)> = vec![];
        for a in &scan.accounts {
            for k in &a.keys {
                match keys.iter_mut().find(|(x, _, _)| x.data == k.data) {
                    Some((_, us, r)) => {
                        us.push(a.name.clone());
                        *r &= k.restricted();
                    }
                    None => keys.push((k.clone(), vec![a.name.clone()], k.restricted())),
                }
            }
        }
        keys.retain(|(k, us, _)| q.is_empty() || k.comment.to_lowercase().contains(q) || us.iter().any(|u| u.contains(q)) || k.fingerprint().to_lowercase().contains(q));
        if keys.is_empty() {
            return ui::card(t, vec![div().p(px(18.)).text_size(px(12.5)).text_color(t.muted).child(if q.is_empty() { "No SSH keys found on this server." } else { "No keys match." }).into_any_element()]).into_any_element();
        }
        let rows = keys
            .into_iter()
            .enumerate()
            .map(|(i, (k, users, restricted))| {
                let mine = self.my_key.as_deref() == Some(k.data.as_str());
                let fp = k.fingerprint();
                let weak = cx.entity().downgrade();
                let mut items: Vec<(&'static str, String, bool, Rc<dyn Fn(&mut Window, &mut App)>)> = vec![];
                let line = k.line();
                items.push(("clipboard-copy", "Copy public key".into(), false, Rc::new(move |_, cx: &mut App| {
                    cx.write_to_clipboard(ClipboardItem::new_string(line.clone()));
                    overlay::ok(cx, "Public key copied");
                })));
                if users.len() > 1 {
                    let (w, k2, us) = (weak.clone(), k.clone(), users.clone());
                    items.push(("user-x", "Revoke from all accounts".into(), true, Rc::new(move |_, cx: &mut App| {
                        let _ = w.update(cx, |v, cx| v.revoke(k2.clone(), us.clone(), cx));
                    })));
                }
                for u in &users {
                    let (w, k2, u2) = (weak.clone(), k.clone(), u.clone());
                    items.push(("user-x", format!("Revoke from {u}"), true, Rc::new(move |_, cx: &mut App| {
                        let _ = w.update(cx, |v, cx| v.revoke(k2.clone(), vec![u2.clone()], cx));
                    })));
                }
                let tt = t.clone();
                let busy = self.busy.iter().any(|b| b.starts_with("revoke:"));
                h_flex()
                    .px(px(14.))
                    .py(px(10.))
                    .gap(px(12.))
                    .items_center()
                    .child(div().w(px(92.)).flex().child(ui::pill(t, k.label(), k.tone())))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap(px(2.))
                            .child(
                                h_flex()
                                    .gap(px(8.))
                                    .items_center()
                                    .child(div().truncate().text_size(px(13.)).font_weight(FontWeight::MEDIUM).child(if k.comment.is_empty() { "(no comment)".to_owned() } else { k.comment.clone() }))
                                    .when(mine, |d| d.child(h_flex().gap(px(4.)).items_center().child(ui::icon("link-2", 11., t.accent)).child(div().text_size(px(11.)).text_color(t.accent).child("This Mac"))))
                                    .when_some(k.expiry(), |d, e| d.child(ui::pill(t, format!("expires {e}"), Tone::Warn)))
                                    .when(restricted, |d| d.child(ui::pill(t, "restricted", Tone::Muted))),
                            )
                            .child(div().truncate().text_size(px(11.)).font_family(MONO).text_color(t.dim).child(fp)),
                    )
                    .child(h_flex().gap(px(4.)).flex_wrap().max_w(px(260.)).children(users.iter().map(|u| div().px(px(7.)).py(px(1.)).rounded(px(5.)).bg(t.control).border_1().border_color(t.subtle_border).text_size(px(11.5)).font_family(MONO).child(u.clone()))))
                    .child(if busy { ui::spinner(SharedString::from(format!("kb-{i}")), 13., t.dim).into_any_element() } else { ui::menu(t, format!("kmenu-{i}"), move |open| ui::icon_trigger(&tt, "ellipsis", open).into_any_element(), items).into_any_element() })
                    .into_any_element()
            })
            .collect();
        ui::card(t, rows).into_any_element()
    }

    fn render_accounts(&self, t: &Theme, scan: &Scan, q: &str, cx: &mut Context<Self>) -> AnyElement {
        let me = self.me();
        let rows = scan
            .accounts
            .iter()
            .filter(|a| q.is_empty() || a.name.contains(q))
            .enumerate()
            .map(|(i, a)| {
                let online = scan.online.iter().filter(|(u, _)| *u == a.name).count();
                let role = if a.uid == 0 { ("root", Tone::Danger) } else if a.admin() { ("sudo", Tone::Warn) } else { ("standard", Tone::Muted) };
                let weak = cx.entity().downgrade();
                let mut items: Vec<(&'static str, String, bool, Rc<dyn Fn(&mut Window, &mut App)>)> = vec![];
                {
                    let (w, u) = (weak.clone(), a.name.clone());
                    items.push(("key-round", "Add a key".into(), false, Rc::new(move |window, cx: &mut App| {
                        let _ = w.update(cx, |v, cx| v.open_add(Some(u.clone()), false, window, cx));
                    })));
                }
                if !a.keys.is_empty() {
                    let (w, u) = (weak.clone(), a.name.clone());
                    items.push(("eraser", "Remove all keys".into(), true, Rc::new(move |_, cx: &mut App| {
                        let _ = w.update(cx, |v, cx| v.remove_all(u.clone(), cx));
                    })));
                }
                let protected = a.uid < 1000 || a.name == me;
                if !protected {
                    let (w, acc) = (weak.clone(), a.clone());
                    items.push(("trash-2", "Delete account…".into(), true, Rc::new(move |_, cx: &mut App| {
                        let _ = w.update(cx, |v, cx| v.delete_user(acc.clone(), cx));
                    })));
                }
                let tt = t.clone();
                let busy = self.busy.iter().any(|b| b.ends_with(&format!(":{}", a.name)));
                h_flex()
                    .px(px(14.))
                    .py(px(9.))
                    .gap(px(12.))
                    .items_center()
                    .child(div().size(px(28.)).rounded_full().bg(alpha(ui::tone_color(t, role.1), 0.14)).flex().items_center().justify_center().text_size(px(12.)).font_weight(FontWeight::SEMIBOLD).text_color(ui::tone_color(t, role.1)).child(a.name.chars().next().unwrap_or('?').to_uppercase().to_string()))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(
                                h_flex()
                                    .gap(px(8.))
                                    .items_center()
                                    .child(div().text_size(px(13.)).font_weight(FontWeight::MEDIUM).child(a.name.clone()))
                                    .child(ui::pill(t, role.0, role.1))
                                    .when(a.name == me, |d| d.child(div().text_size(px(11.)).text_color(t.accent).child("you")))
                                    .when(online > 0, |d| d.child(h_flex().gap(px(4.)).items_center().child(ui::dot(t.success, 6.)).child(div().text_size(px(11.)).text_color(t.success).child(if online == 1 { "signed in".to_owned() } else { format!("{online} sessions") }))))
                                    .when(a.locked && a.keys.is_empty(), |d| d.child(div().text_size(px(11.)).text_color(t.dim).child("password locked"))),
                            )
                            .child(div().truncate().text_size(px(11.)).font_family(MONO).text_color(t.dim).child(format!("uid {} · {} · {}", a.uid, a.home, a.shell))),
                    )
                    .child(div().w(px(90.)).text_size(px(12.)).text_color(if a.unreadable { t.warn } else { t.muted }).child(if a.unreadable { "unreadable".to_owned() } else if a.keys.is_empty() { "no keys".to_owned() } else { format!("{} key{}", a.keys.len(), if a.keys.len() == 1 { "" } else { "s" }) }))
                    .child(if busy { ui::spinner(SharedString::from(format!("ab-{i}")), 13., t.dim).into_any_element() } else { ui::menu(t, format!("amenu-{i}"), move |open| ui::icon_trigger(&tt, "ellipsis", open).into_any_element(), items).into_any_element() })
                    .into_any_element()
            })
            .collect();
        ui::card(t, rows).into_any_element()
    }
}

impl Render for SshKeysView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        let header = ui::page_header(
            &t,
            "SSH Access",
            Some("Who can sign in to this server with a key.".into()),
            vec![
                ui::button("reload", "Reload").icon("refresh-cw").loading(self.loading).on_click(cx.listener(|v, _, _, cx| v.load(cx))).render(&t).into_any_element(),
                ui::button("add-user", "Add user").icon("user-plus").disabled(!self.elevated).tooltip(if self.elevated { "Create an account and give it a key" } else { "Needs sudo" }).on_click(cx.listener(|v, _, window, cx| v.open_add(None, true, window, cx))).render(&t).into_any_element(),
                ui::primary("add-key", "Add key").icon("key-round").on_click(cx.listener(|v, _, window, cx| v.open_add(None, false, window, cx))).render(&t).into_any_element(),
            ],
        );
        let Some(scan) = self.scan.as_ref() else {
            let body: AnyElement = match &self.error {
                Some(e) => ui::empty_state(&t, "triangle-alert", "Couldn't read SSH access", e.clone(), vec![ui::button("retry", "Try again").on_click(cx.listener(|v, _, _, cx| v.load(cx))).render(&t).into_any_element()]).into_any_element(),
                None => v_flex().gap(px(8.)).children((0..5).map(|_| ui::skeleton(&t, relative(1.).into(), 44.))).into_any_element(),
            };
            return super::page("ssh").child(v_flex().gap(px(18.)).child(header).child(body)).into_any_element();
        };
        let q = ui::value(&self.query, cx).to_lowercase();
        let n_keys: HashSet<&str> = scan.accounts.iter().flat_map(|a| a.keys.iter().map(|k| k.data.as_str())).collect();
        let with_keys = scan.accounts.iter().filter(|a| !a.keys.is_empty()).count();
        let pw = scan.sshd.get("passwordauthentication").cloned();
        let root = scan.sshd.get("permitrootlogin").cloned();
        let stat = |label: &str, value: String, color: Hsla, hint: &str, icon: &str| ui::tile(&t, icon, color, label, value, hint.to_owned());
        let pw_on = pw.as_deref() == Some("yes");
        let root_on = root.as_deref().is_some_and(|r| r == "yes");
        let summary = h_flex()
            .gap(px(10.))
            .flex_wrap()
            .child(stat("Keys", n_keys.len().to_string(), t.accent, &format!("on {with_keys} account{}", if with_keys == 1 { "" } else { "s" }), "key-round"))
            .child(stat("Signed in now", scan.online.len().to_string(), if scan.online.is_empty() { t.dim } else { t.success }, &if scan.online.is_empty() { "nobody right now".to_owned() } else { let mut u: Vec<&str> = scan.online.iter().map(|o| o.0.as_str()).collect(); u.sort(); u.dedup(); u.join(", ") }, "users"))
            .child(stat("Password login", pw.clone().map(|p| if p == "yes" { "On".to_owned() } else { "Off".to_owned() }).unwrap_or("Unknown".into()), if pw_on { t.warn } else { t.success }, if pw_on { "keys are safer" } else { "a key is required" }, "lock"))
            .child(stat("Root login", root.clone().map(|r| match r.as_str() { "yes" => "Allowed".to_owned(), "no" => "Off".to_owned(), "prohibit-password" | "without-password" => "Keys only".to_owned(), o => o.to_owned() }).unwrap_or("Unknown".into()), if root_on { t.warn } else { t.success }, "as root over SSH", "shield"));
        let page = v_flex()
            .gap(px(18.))
            .child(header)
            .child(summary)
            .when(!self.elevated, |d| d.child(ui::notice(&t, Tone::Warn, "lock", format!("Without sudo, Rigs can only read {}'s own keys. Other accounts are listed but their keys aren't visible.", self.me()), None)))
            .child(h_flex().items_center().child(div().text_size(px(13.)).font_weight(FontWeight::SEMIBOLD).child("Keys")).child(div().flex_1()).child(div().w(px(260.)).child(ui::text_field(&t, "ssh-q", &self.query))))
            .child(self.render_keys(&t, scan, &q, cx))
            .child(div().text_size(px(13.)).font_weight(FontWeight::SEMIBOLD).child("Accounts that can sign in"))
            .child(self.render_accounts(&t, scan, &q, cx))
            .child(div().text_size(px(11.5)).text_color(t.dim).child("Accounts with a login shell and uid 0 or ≥ 1000. System accounts are hidden. Rigs never edits sshd_config."));
        super::page("ssh").child(page).into_any_element()
    }
}

// ---- add key / add user dialog ----

struct AddRequest {
    user: String,
    create: bool,
    admin: bool,
    key: Key,
    saved_to: Option<String>,
}

type OnAdd = Rc<dyn Fn(AddRequest, &mut Window, &mut App)>;

#[derive(Clone, Copy, PartialEq)]
enum Source {
    Paste,
    Generate,
}

struct AddDialog {
    accounts: Vec<String>,
    create: bool,
    user: String,
    new_user: Entity<InputState>,
    admin: bool,
    source: Source,
    key: Entity<InputState>,
    gen_type: String,
    restrict: bool,
    expiry: u32,
    server: String,
    error: Option<String>,
    on_add: OnAdd,
    _sub: Subscription,
}

impl AddDialog {
    fn new(accounts: Vec<String>, user: Option<String>, create: bool, server: String, on_add: OnAdd, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let key = ui::input(window, cx, "ssh-ed25519 AAAA… name@laptop", "");
        let new_user = ui::input(window, cx, "deploy", "");
        let sub = cx.subscribe(&key, |d: &mut Self, _, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Change) {
                d.error = None;
                cx.notify();
            }
        });
        if create { new_user.update(cx, |s, cx| s.focus(window, cx)) } else { key.update(cx, |s, cx| s.focus(window, cx)) }
        let user = user.or_else(|| accounts.iter().find(|a| *a != "root").cloned()).or_else(|| accounts.first().cloned()).unwrap_or_default();
        AddDialog { accounts, create, user, new_user, admin: false, source: Source::Paste, key, gen_type: "ed25519".into(), restrict: false, expiry: 0, server, error: None, on_add, _sub: sub }
    }

    fn validate_key(text: &str) -> Result<Key, String> {
        let t = text.trim();
        if t.is_empty() {
            return Err("Paste a public key (the one line in a .pub file).".into());
        }
        if t.contains("PRIVATE KEY") {
            return Err("That's a PRIVATE key. Never share it; paste the matching .pub line instead.".into());
        }
        if t.lines().count() > 1 {
            return Err("Add one key at a time: paste a single .pub line.".into());
        }
        let k = Key::parse(t).ok_or("That doesn't look like a public key (it should start with ssh-ed25519, ssh-rsa or ecdsa-…).")?;
        if base64::engine::general_purpose::STANDARD.decode(&k.data).is_err() {
            return Err("The key data isn't valid base64. Check it was copied completely.".into());
        }
        Ok(k)
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let user = if self.create { ui::value(&self.new_user, cx).trim().to_owned() } else { self.user.clone() };
        let valid_name = regex::Regex::new(r"^[a-z_][a-z0-9_-]{0,31}$").unwrap();
        if user.is_empty() || !valid_name.is_match(&user) {
            self.error = Some("Username: lowercase letters, digits, - and _, starting with a letter (max 32).".into());
            cx.notify();
            return;
        }
        if self.create && self.accounts.contains(&user) {
            self.error = Some(format!("{user} already exists. Use Add key instead."));
            cx.notify();
            return;
        }
        let (mut key, saved_to) = match self.source {
            Source::Paste => match Self::validate_key(&ui::value(&self.key, cx)) {
                Ok(k) => (k, None),
                Err(e) => {
                    self.error = Some(e);
                    cx.notify();
                    return;
                }
            },
            Source::Generate => match generate(&self.server, &user, &self.gen_type) {
                Ok((k, p)) => (k, Some(p)),
                Err(e) => {
                    self.error = Some(e);
                    cx.notify();
                    return;
                }
            },
        };
        let mut opts: Vec<String> = vec![];
        if self.restrict {
            opts.push("no-port-forwarding,no-agent-forwarding,no-X11-forwarding".into());
        }
        if self.expiry > 0 {
            let at = jiff::Timestamp::now() + jiff::SignedDuration::from_hours(24 * self.expiry as i64);
            opts.push(format!("expiry-time=\"{}Z\"", at.strftime("%Y%m%d%H%M")));
        }
        if !opts.is_empty() {
            key.options = opts.join(",");
        }
        (self.on_add)(AddRequest { user, create: self.create, admin: self.admin, key, saved_to }, window, cx);
    }
}

/// Makes a keypair on this Mac with ssh-keygen; the private key never leaves it.
fn generate(server: &str, user: &str, kind: &str) -> Result<(Key, String), String> {
    let dir = dirs::home_dir().ok_or("No home folder")?.join(".ssh").join("rigs");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let safe: String = format!("{server}-{user}-{kind}").chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '-' }).collect();
    let mut path = dir.join(&safe);
    let mut n = 2;
    while path.exists() {
        path = dir.join(format!("{safe}-{n}"));
        n += 1;
    }
    let mut cmd = std::process::Command::new("ssh-keygen");
    cmd.args(["-q", "-t", kind, "-N", "", "-C", &format!("{user}@{server}"), "-f"]).arg(&path);
    if kind == "rsa" {
        cmd.args(["-b", "4096"]);
    }
    let out = cmd.output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_owned());
    }
    let pubkey = std::fs::read_to_string(path.with_extension("pub")).or_else(|_| std::fs::read_to_string(format!("{}.pub", path.display()))).map_err(|e| e.to_string())?;
    let key = Key::parse(pubkey.trim()).ok_or("ssh-keygen wrote an unreadable key")?;
    Ok((key, path.display().to_string().replace(&dirs::home_dir().unwrap_or_default().display().to_string(), "~")))
}

impl Render for AddDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        let weak = cx.entity().downgrade();
        let account: AnyElement = if self.create {
            v_flex()
                .gap(px(10.))
                .child(ui::field(&t, "Username", true, ui::mono_field(&t, "au-name", &self.new_user)))
                .child(ui::field(&t, "Role", false, ui::segmented(&t, "au-role", &[(false, "Standard user"), (true, "Admin (passwordless sudo)")], &self.admin, {
                    let w = weak.clone();
                    move |v, _, cx| {
                        let _ = w.update(cx, |d, cx| {
                            d.admin = v;
                            cx.notify();
                        });
                    }
                })))
                .child(div().text_size(px(11.5)).text_color(t.dim).child(if self.admin { "Joins the sudo group and gets a sudoers rule (checked with visudo). The account has no password; it signs in with this key only." } else { "A normal account with its own home folder. No password; it signs in with this key only." }))
                .into_any_element()
        } else {
            ui::field(&t, "Account", true, ui::dropdown(&t, "au-acct", None, self.accounts.iter().map(|a| (a.clone(), a.clone())).collect(), &self.user, {
                let w = weak.clone();
                move |v, _, cx| {
                    let _ = w.update(cx, |d, cx| {
                        d.user = v;
                        cx.notify();
                    });
                }
            }))
            .into_any_element()
        };
        let source = ui::segmented(&t, "au-src", &[(Source::Paste, "Paste a public key"), (Source::Generate, "Generate a new key")], &self.source, {
            let w = weak.clone();
            move |v, _, cx| {
                let _ = w.update(cx, |d, cx| {
                    d.source = v;
                    d.error = None;
                    cx.notify();
                });
            }
        });
        let key_body: AnyElement = match self.source {
            Source::Paste => {
                let status = match Self::validate_key(&ui::value(&self.key, cx)) {
                    Ok(k) => Some((true, format!("{} · {}", k.label(), k.fingerprint()))),
                    Err(_) if ui::value(&self.key, cx).trim().is_empty() => None,
                    Err(e) => Some((false, e)),
                };
                v_flex()
                    .gap(px(6.))
                    .child(ui::mono_field(&t, "au-key", &self.key))
                    .when_some(status, |d, (ok, msg)| d.child(h_flex().gap(px(6.)).items_center().child(ui::icon(if ok { "circle-check" } else { "circle-alert" }, 12., if ok { t.success } else { t.danger })).child(div().text_size(px(11.5)).font_family(MONO).text_color(if ok { t.success } else { t.danger }).child(msg))))
                    .into_any_element()
            }
            Source::Generate => v_flex()
                .gap(px(8.))
                .child(ui::segmented(&t, "au-gtype", &[("ed25519".to_string(), "Ed25519 (recommended)"), ("rsa".to_string(), "RSA 4096")], &self.gen_type, {
                    let w = weak.clone();
                    move |v, _, cx| {
                        let _ = w.update(cx, |d, cx| {
                            d.gen_type = v;
                            cx.notify();
                        });
                    }
                }))
                .child(div().text_size(px(11.5)).text_color(t.dim).child("The keypair is made on this Mac with ssh-keygen. The private key is saved in ~/.ssh/rigs/ and never sent anywhere; only the public half goes to the server."))
                .into_any_element(),
        };
        let expiry = ui::dropdown(&t, "au-exp", Some("expires"), vec![(0u32, "Never".to_string()), (1, "in 1 day".into()), (7, "in 7 days".into()), (30, "in 30 days".into()), (90, "in 90 days".into())], &self.expiry, {
            let w = weak.clone();
            move |v, _, cx| {
                let _ = w.update(cx, |d, cx| {
                    d.expiry = v;
                    cx.notify();
                });
            }
        });
        let body = v_flex()
            .gap(px(14.))
            .child(account)
            .child(ui::field(&t, "Key", true, source))
            .child(key_body)
            .child(
                h_flex()
                    .gap(px(16.))
                    .items_center()
                    .child(h_flex().gap(px(8.)).items_center().child(ui::toggle(&t, "au-restrict", self.restrict, |_, _, _| {}).on_click(cx.listener(|d, _, _, cx| {
                        d.restrict = !d.restrict;
                        cx.notify();
                    }))).child(div().text_size(px(12.5)).child("Block port, agent and X11 forwarding")))
                    .child(div().flex_1())
                    .child(expiry),
            )
            .when(self.expiry > 0, |d| d.child(div().text_size(px(11.5)).text_color(t.dim).child("OpenSSH refuses the key after this time (expiry-time option); nothing needs to run on the server.")));
        let footer = vec![
            div().flex_1().text_size(px(11.5)).text_color(t.danger).child(self.error.clone().unwrap_or_default()).into_any_element(),
            ui::button("au-cancel", "Cancel").on_click(|_, _, cx| overlay::close_modal(cx)).render(&t).into_any_element(),
            ui::primary("au-go", if self.create { "Create user" } else { "Add key" }).icon(if self.create { "user-plus" } else { "key-round" }).on_click(cx.listener(|d, _, window, cx| d.submit(window, cx))).render(&t).into_any_element(),
        ];
        overlay::frame(&t, if self.create { "Add user" } else { "Add SSH key" }, 560., body, footer)
    }
}

#[cfg(test)]
mod tests {
    use super::{Key, parse_scan};

    const ED: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl me@mac";

    #[test]
    fn key_parse_and_fingerprint() {
        let k = Key::parse(&format!("no-port-forwarding,expiry-time=\"20270101000000\" {ED}")).unwrap();
        assert_eq!(k.kind, "ssh-ed25519");
        assert_eq!(k.comment, "me@mac");
        assert!(k.restricted());
        assert_eq!(k.expiry().as_deref(), Some("2027-01-01"));
        assert!(k.fingerprint().starts_with("SHA256:"));
        assert!(Key::parse("ssh-ed25519 short").is_none());
    }

    #[test]
    fn scan() {
        let out = format!("@@USER|ubuntu|1000|/home/ubuntu|/bin/bash|ubuntu,sudo|P\n@@FILE|ubuntu|600\n@@KEY|{ED}\n@@ME|ubuntu\n@@SSHD|passwordauthentication no;permitrootlogin prohibit-password;\n@@WHO|ubuntu|(1.2.3.4)\n");
        let s = parse_scan(&out);
        assert_eq!(s.accounts.len(), 1);
        assert!(s.accounts[0].admin());
        assert_eq!(s.accounts[0].keys.len(), 1);
        assert_eq!(s.sshd.get("passwordauthentication").map(String::as_str), Some("no"));
        assert_eq!(s.online.len(), 1);
    }
}
