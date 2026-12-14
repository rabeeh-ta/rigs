//! Access: who can sign in to your servers with an SSH key, across every
//! saved server. Each server is scanned read-only (the same scan as a
//! server's SSH Access section), results are cached on this Mac, and keys are
//! grouped by the person (key) that holds them.

use crate::model;
use crate::overlay;
use crate::sections::ssh_keys::{self as sk, Key};
use crate::ssh::Session;
use crate::store::{self, Server};
use crate::theme::{MONO, Theme, alpha};
use crate::ui::{self, Tone};
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_base::input::{InputEvent, InputState};
use gpui_base::{h_flex, v_flex};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use uuid::Uuid;

// ---------------------------------------------------------------- model

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Acc {
    pub name: String,
    pub uid: u32,
    pub admin: bool,
    pub locked: bool,
    pub unreadable: bool,
    pub keys: Vec<Key>,
}

/// One server's scan, as cached.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Snapshot {
    pub server: Uuid,
    pub at: i64,
    /// Read as root (every account); otherwise only the login account.
    pub elevated: bool,
    pub me: String,
    pub password_login: Option<bool>,
    pub root_login: Option<String>,
    pub accounts: Vec<Acc>,
}

impl Snapshot {
    fn from_scan(server: Uuid, scan: sk::Scan, elevated: bool) -> Snapshot {
        Snapshot {
            server,
            at: store::now(),
            elevated,
            me: scan.me,
            password_login: scan.sshd.get("passwordauthentication").map(|v| v.trim() == "yes"),
            root_login: scan.sshd.get("permitrootlogin").map(|v| v.trim().to_owned()),
            accounts: scan
                .accounts
                .into_iter()
                .map(|a| Acc { admin: a.admin(), name: a.name, uid: a.uid, locked: a.locked, unreadable: a.unreadable, keys: a.keys })
                .collect(),
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Cache {
    snapshots: Vec<Snapshot>,
}

fn load_cache() -> HashMap<Uuid, Snapshot> {
    store::load::<Cache>("access.json").snapshots.into_iter().map(|s| (s.server, s)).collect()
}

fn save_cache(map: &HashMap<Uuid, Snapshot>) {
    let mut snapshots: Vec<Snapshot> = map.values().cloned().collect();
    snapshots.sort_by_key(|s| s.server);
    store::save("access.json", &Cache { snapshots });
}

/// Where one key grants a login.
#[derive(Clone, Debug, PartialEq)]
pub struct Grant {
    pub server: Uuid,
    pub account: String,
    pub admin: bool,
    pub options: String,
}

/// A key and every place it can sign in: one "person".
#[derive(Clone, Debug)]
pub struct Person {
    pub key: Key,
    pub names: Vec<String>,
    pub grants: Vec<Grant>,
}

impl Person {
    pub fn label(&self) -> String {
        self.names.first().cloned().unwrap_or_else(|| "Unnamed key".into())
    }
    pub fn admin(&self) -> bool {
        self.grants.iter().any(|g| g.admin)
    }
    pub fn servers(&self) -> usize {
        self.grants.iter().map(|g| g.server).collect::<HashSet<_>>().len()
    }
}

/// Groups every key in `snaps` by its key data.
pub fn people(snaps: &[&Snapshot]) -> Vec<Person> {
    let mut by: BTreeMap<String, Person> = BTreeMap::new();
    for s in snaps {
        for a in &s.accounts {
            for k in &a.keys {
                let p = by.entry(k.data.clone()).or_insert_with(|| Person { key: k.clone(), names: vec![], grants: vec![] });
                if !k.comment.is_empty() && !p.names.contains(&k.comment) {
                    p.names.push(k.comment.clone());
                }
                let g = Grant { server: s.server, account: a.name.clone(), admin: a.admin, options: k.options.clone() };
                if !p.grants.contains(&g) {
                    p.grants.push(g);
                }
            }
        }
    }
    let mut v: Vec<Person> = by.into_values().collect();
    v.sort_by(|a, b| b.admin().cmp(&a.admin()).then(b.grants.len().cmp(&a.grants.len())).then(a.label().to_lowercase().cmp(&b.label().to_lowercase())));
    v
}

/// CSV of every grant, one row per key per account.
pub fn csv(people: &[Person], servers: &[Server]) -> String {
    let q = |s: &str| if s.contains([',', '"', '\n']) { format!("\"{}\"", s.replace('"', "\"\"")) } else { s.to_owned() };
    let mut out = String::from("server,host,account,admin,key_name,key_type,fingerprint,options\n");
    for p in people {
        for g in &p.grants {
            let s = servers.iter().find(|s| s.id == g.server);
            out.push_str(&format!(
                "{},{},{},{},{},{},{},{}\n",
                q(&s.map(|s| s.name.clone()).unwrap_or_default()),
                q(&s.map(|s| s.host.clone()).unwrap_or_default()),
                q(&g.account),
                if g.admin { "yes" } else { "no" },
                q(&p.label()),
                p.key.label(),
                p.key.fingerprint(),
                q(&g.options)
            ));
        }
    }
    out
}

/// Scans one server (read only). Root when sudo works without asking,
/// otherwise the login account's own view.
pub fn scan(session: &Session) -> anyhow::Result<(sk::Scan, bool)> {
    if let Ok(o) = session.exec_sudo(sk::SCAN) {
        if o.stdout.contains("@@ME|") && !crate::sections::needs_sudo_password(&o) {
            return Ok((sk::parse_scan(&o.stdout), true));
        }
    }
    let o = session.exec(sk::SCAN)?;
    if !o.stdout.contains("@@ME|") {
        anyhow::bail!("{}", o.stderr.trim().lines().last().unwrap_or("The scan returned nothing."));
    }
    Ok((sk::parse_scan(&o.stdout), false))
}

/// The open session for a server, or a new one just for this.
fn session_for(id: Uuid, cx: &App) -> Result<Arc<Session>, Server> {
    match crate::scripts::live_session(cx, id).filter(|s| s.is_alive()) {
        Some(s) => Ok(s),
        None => Err(model::model(cx).read(cx).servers.iter().find(|s| s.id == id).cloned().unwrap_or_else(Server::new)),
    }
}

fn connect(s: Result<Arc<Session>, Server>) -> anyhow::Result<Arc<Session>> {
    match s {
        Ok(s) => Ok(s),
        Err(server) => Session::connect(server),
    }
}

// ---------------------------------------------------------------- page

#[derive(Clone, Copy, PartialEq, Eq)]
enum Filter {
    All,
    Admin,
    Unnamed,
    Mac,
}

pub struct AccessPage {
    snaps: HashMap<Uuid, Snapshot>,
    scanning: HashSet<Uuid>,
    errors: HashMap<Uuid, String>,
    busy: HashSet<String>,
    expanded: Option<String>,
    filter: Filter,
    search: Entity<InputState>,
    mac_keys: HashMap<Uuid, String>,
    _subs: Vec<Subscription>,
}

impl AccessPage {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = ui::input(window, cx, "Search key name, fingerprint, account or server", "");
        let subs = vec![
            cx.subscribe(&search, |_, _, ev: &InputEvent, cx| {
                if matches!(ev, InputEvent::Change) {
                    cx.notify();
                }
            }),
            cx.observe(&model::model(cx), |p: &mut Self, _, cx| {
                p.refresh_mac_keys(cx);
                cx.notify();
            }),
        ];
        let mut p = AccessPage { snaps: load_cache(), scanning: HashSet::new(), errors: HashMap::new(), busy: HashSet::new(), expanded: None, filter: Filter::All, search, mac_keys: HashMap::new(), _subs: subs };
        p.refresh_mac_keys(cx);
        p
    }

    fn refresh_mac_keys(&mut self, cx: &App) {
        self.mac_keys = model::model(cx).read(cx).servers.iter().filter_map(|s| sk::mac_key(s).map(|k| (s.id, k))).collect();
    }

    fn servers(&self, cx: &App) -> Vec<Server> {
        let mut v = model::model(cx).read(cx).servers.clone();
        v.sort_by_key(|s| s.name.to_lowercase());
        v
    }

    pub fn scan_all(&mut self, cx: &mut Context<Self>) {
        for s in self.servers(cx) {
            self.scan_one(s.id, cx);
        }
    }

    fn scan_one(&mut self, id: Uuid, cx: &mut Context<Self>) {
        if !self.scanning.insert(id) {
            return;
        }
        self.errors.remove(&id);
        cx.notify();
        let s = session_for(id, cx);
        crate::remote::run(
            cx,
            move || {
                let session = connect(s)?;
                scan(&session)
            },
            move |p: &mut Self, r, cx| {
                p.scanning.remove(&id);
                match r {
                    Ok((scan, elevated)) => {
                        p.snaps.insert(id, Snapshot::from_scan(id, scan, elevated));
                        // Drop cached scans of servers that are gone.
                        let ids: HashSet<Uuid> = model::model(cx).read(cx).servers.iter().map(|s| s.id).collect();
                        p.snaps.retain(|k, _| ids.contains(k));
                        save_cache(&p.snaps);
                    }
                    Err(e) => {
                        p.errors.insert(id, format!("{e:#}").lines().next().unwrap_or("").to_owned());
                    }
                }
                cx.notify();
            },
        )
        .detach();
    }

    /// Runs a change on one server (root when the account isn't the login
    /// one), then rescans it.
    fn change(&mut self, server: Uuid, account: String, script: String, ok: String, cx: &mut Context<Self>) {
        let key = format!("{server}:{account}:{}", script.len());
        self.busy.insert(key.clone());
        cx.notify();
        let s = session_for(server, cx);
        let login = self.server_user(server, cx);
        crate::remote::run(
            cx,
            move || {
                let session = connect(s)?;
                let o = if account == login && login != "root" { session.exec(&script)? } else { session.exec_sudo(&script)? };
                if crate::sections::needs_sudo_password(&o) {
                    anyhow::bail!("This needs the sudo password. Open the server, enter it once (SSH Access asks for it), then try again.");
                }
                if !o.ok() {
                    let m = o.stderr.trim().lines().last().or_else(|| o.stdout.trim().lines().last()).unwrap_or("").to_owned();
                    anyhow::bail!("{}", if m.is_empty() { format!("Failed (exit {})", o.code) } else { m });
                }
                Ok(o.stdout)
            },
            move |p: &mut Self, r, cx| {
                p.busy.remove(&key);
                match r {
                    Ok(out) if out.contains("already there") => overlay::ok(cx, "That key was already there."),
                    Ok(_) => overlay::ok(cx, ok),
                    Err(e) => overlay::err(cx, format!("{e:#}")),
                }
                p.scan_one(server, cx);
            },
        )
        .detach();
    }

    fn server_user(&self, id: Uuid, cx: &App) -> String {
        model::model(cx).read(cx).servers.iter().find(|s| s.id == id).map(|s| s.user.clone()).unwrap_or_default()
    }

    fn server_name(&self, id: Uuid, cx: &App) -> String {
        model::model(cx).read(cx).servers.iter().find(|s| s.id == id).map(|s| s.name.clone()).unwrap_or_else(|| "removed server".into())
    }

    /// True when revoking `grant` of `key` would cut off this Mac's own login.
    fn locks_out(&self, key: &Key, g: &Grant, cx: &App) -> bool {
        self.mac_keys.get(&g.server) == Some(&key.data) && self.server_user(g.server, cx) == g.account
    }

    fn revoke(&mut self, person: &Person, grants: Vec<Grant>, cx: &mut Context<Self>) {
        let lockouts: Vec<String> = grants.iter().filter(|g| self.locks_out(&person.key, g, cx)).map(|g| self.server_name(g.server, cx)).collect();
        let label = person.label();
        let place = if grants.len() == 1 { format!("{} on {}", grants[0].account, self.server_name(grants[0].server, cx)) } else { format!("{} accounts on {} servers", grants.len(), grants.iter().map(|g| g.server).collect::<HashSet<_>>().len()) };
        let body = if lockouts.is_empty() {
            format!("Removes this key from {place}. Anyone using it can't start new sessions; sessions already open stay open until they disconnect.")
        } else {
            format!("This is the key Rigs signs in with on {}. Unless another key or a password works, Rigs will be locked out there. Only continue if you have another way in.", lockouts.join(", "))
        };
        let detail = person.key.fingerprint();
        let weak = cx.entity().downgrade();
        let data = person.key.data.clone();
        overlay::confirm(cx, format!("Revoke {label}?"), body, Some(detail), if lockouts.is_empty() { "Revoke" } else { "Revoke anyway" }, true, move |_, cx| {
            let (grants, data, label) = (grants.clone(), data.clone(), label.clone());
            let _ = weak.update(cx, |p, cx| {
                for g in grants {
                    let script = sk::revoke_script(&data, std::slice::from_ref(&g.account));
                    let msg = format!("Revoked {label} from {} on {}", g.account, p.server_name(g.server, cx));
                    p.change(g.server, g.account.clone(), script, msg, cx);
                }
            });
        });
    }

    pub(crate) fn open_add(&mut self, key: Option<Key>, window: &mut Window, cx: &mut Context<Self>) {
        let servers = self.servers(cx);
        let snaps = self.snaps.clone();
        let weak = cx.entity().downgrade();
        let d = cx.new(|cx| AddKeyDialog::new(key, servers, snaps, weak, window, cx));
        overlay::open_modal(cx, d.into());
    }

    fn export(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let snaps: Vec<&Snapshot> = self.snaps.values().collect();
        let text = csv(&people(&snaps), &self.servers(cx));
        let dir = dirs::download_dir().or_else(dirs::home_dir).unwrap_or_default();
        let rx = cx.prompt_for_new_path(&dir, Some("rigs-access.csv"));
        cx.spawn_in(window, async move |_, cx| {
            if let Ok(Ok(Some(path))) = rx.await {
                let res = std::fs::write(&path, text);
                let _ = cx.update(|_, cx| match res {
                    Ok(()) => overlay::ok(cx, format!("Saved {}", path.display())),
                    Err(e) => overlay::err(cx, format!("Could not write the file: {e}")),
                });
            }
        })
        .detach();
    }

    fn server_chip(&self, t: &Theme, s: &Server, i: usize, cx: &mut Context<Self>) -> AnyElement {
        let id = s.id;
        let scanning = self.scanning.contains(&id);
        let snap = self.snaps.get(&id);
        let err = self.errors.get(&id);
        let (dot, sub): (Hsla, String) = if scanning {
            (t.warn, "scanning…".into())
        } else if let Some(e) = err {
            (t.danger, e.clone())
        } else if let Some(sn) = snap {
            (if sn.elevated { t.success } else { t.warn }, format!("{} · {}", if sn.elevated { "all accounts" } else { "own account only" }, ui::ago(sn.at)))
        } else {
            (t.idle, "not scanned".into())
        };
        let hover = t.row_hover;
        h_flex()
            .id(("ac-srv", i))
            .w(px(230.))
            .flex_none()
            .gap(px(9.))
            .px(px(11.))
            .py(px(8.))
            .rounded(px(8.))
            .border_1()
            .border_color(t.subtle_border)
            .bg(t.card)
            .items_center()
            .cursor_pointer()
            .hover(move |s| s.bg(hover))
            .tooltip(ui::tip(if let Some(e) = err { e.clone() } else { "Click to scan again".into() }))
            .on_click(cx.listener(move |p, _, _, cx| p.scan_one(id, cx)))
            .child(if scanning { ui::spinner(SharedString::from(format!("ac-sp-{i}")), 11., t.warn).into_any_element() } else { ui::dot(dot, 7.).into_any_element() })
            .child(v_flex().min_w_0().flex_1().child(div().truncate().text_size(px(12.5)).font_weight(FontWeight::MEDIUM).child(s.name.clone())).child(div().truncate().text_size(px(11.)).text_color(if err.is_some() { t.danger } else { t.dim }).child(sub)))
            .into_any_element()
    }

    fn person_row(&self, t: &Theme, p: &Person, i: usize, servers: &[Server], cx: &mut Context<Self>) -> AnyElement {
        let open = self.expanded.as_deref() == Some(p.key.data.as_str());
        let mac = self.mac_keys.values().any(|k| *k == p.key.data);
        let data = p.key.data.clone();
        let hover = t.row_hover;
        let server_names: Vec<String> = {
            let mut ids: Vec<Uuid> = vec![];
            for g in &p.grants {
                if !ids.contains(&g.server) {
                    ids.push(g.server);
                }
            }
            ids.iter().map(|id| servers.iter().find(|s| s.id == *id).map(|s| s.name.clone()).unwrap_or_else(|| "removed".into())).collect()
        };
        let head = h_flex()
            .id(("ac-p", i))
            .px(px(14.))
            .py(px(10.))
            .gap(px(12.))
            .items_center()
            .cursor_pointer()
            .hover(move |s| s.bg(hover))
            .on_click(cx.listener(move |pg, _, _, cx| {
                pg.expanded = if pg.expanded.as_deref() == Some(data.as_str()) { None } else { Some(data.clone()) };
                cx.notify();
            }))
            .child(ui::icon(if open { "chevron-down" } else { "chevron-right" }, 13., t.dim))
            .child(ui::avatar(t, &p.label(), 26.))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(2.))
                    .child(
                        h_flex()
                            .gap(px(7.))
                            .items_center()
                            .child(div().truncate().text_size(px(13.)).font_weight(FontWeight::MEDIUM).text_color(if p.names.is_empty() { t.muted } else { t.foreground }).child(p.label()))
                            .child(ui::pill(t, p.key.label(), p.key.tone()))
                            .when(p.admin(), |d| d.child(ui::pill(t, "admin", Tone::Danger)))
                            .when(mac, |d| d.child(ui::pill(t, "this Mac", Tone::Accent)))
                            .when(p.names.len() > 1, |d| d.child(div().text_size(px(11.)).text_color(t.dim).child(format!("also “{}”", p.names[1..].join("”, “"))))),
                    )
                    .child(div().truncate().text_size(px(11.)).font_family(MONO).text_color(t.dim).child(p.key.fingerprint())),
            )
            .child(div().w(px(260.)).flex_none().truncate().text_size(px(12.)).text_color(t.muted).child(server_names.join(", ")))
            .child(div().w(px(150.)).flex_none().text_size(px(12.)).text_color(t.muted).child(format!("{} server{} · {} account{}", p.servers(), if p.servers() == 1 { "" } else { "s" }, p.grants.len(), if p.grants.len() == 1 { "" } else { "s" })));
        if !open {
            return head.into_any_element();
        }
        let person = p.clone();
        let grants = v_flex().children(p.grants.iter().enumerate().map(|(j, g)| {
            let server = servers.iter().find(|s| s.id == g.server);
            let lock = self.locks_out(&p.key, g, cx);
            let busy = self.busy.iter().any(|b| b.starts_with(&format!("{}:{}:", g.server, g.account))) || self.scanning.contains(&g.server);
            let (pp, gg) = (person.clone(), g.clone());
            let restricted = !g.options.is_empty();
            h_flex()
                .pl(px(66.))
                .pr(px(14.))
                .py(px(7.))
                .gap(px(10.))
                .items_center()
                .border_t_1()
                .border_color(t.subtle_border)
                .child(ui::icon("server", 12., t.dim))
                .child(div().w(px(170.)).truncate().text_size(px(12.5)).child(server.map(|s| s.name.clone()).unwrap_or_else(|| "removed server".into())))
                .child(h_flex().w(px(150.)).gap(px(6.)).items_center().child(ui::icon("user", 12., t.dim)).child(div().truncate().text_size(px(12.5)).font_family(MONO).child(g.account.clone())))
                .child(h_flex().flex_1().gap(px(5.)).when(g.admin, |d| d.child(ui::pill(t, if g.account == "root" { "root" } else { "sudo" }, Tone::Danger))).when(lock, |d| d.child(ui::pill(t, "Rigs signs in with this", Tone::Accent))).when(restricted, |d| d.child(div().truncate().text_size(px(11.)).font_family(MONO).text_color(t.dim).child(g.options.clone()))))
                .child(if busy {
                    ui::spinner(SharedString::from(format!("ac-gb-{i}-{j}")), 12., t.dim).into_any_element()
                } else {
                    ui::button(SharedString::from(format!("ac-rv-{i}-{j}")), "Revoke").small().kind(ui::Kind::Danger).on_click(cx.listener(move |pg, _, _, cx| pg.revoke(&pp, vec![gg.clone()], cx))).render(t).into_any_element()
                })
        }));
        let (pk, pp) = (p.key.clone(), person.clone());
        let line = p.key.line();
        let actions = h_flex()
            .pl(px(66.))
            .pr(px(14.))
            .py(px(9.))
            .gap(px(8.))
            .border_t_1()
            .border_color(t.subtle_border)
            .bg(alpha(t.rail, 0.5))
            .child(ui::button(SharedString::from(format!("ac-add-{i}")), "Add to more servers").small().icon("plus").on_click(cx.listener(move |pg, _, window, cx| pg.open_add(Some(pk.clone()), window, cx))).render(t))
            .child(ui::button(SharedString::from(format!("ac-cp-{i}")), "Copy public key").small().icon("clipboard-copy").on_click(move |_, _, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(line.clone()));
                overlay::ok(cx, "Public key copied");
            }).render(t))
            .child(div().flex_1())
            .when(p.grants.len() > 1, |d| {
                let all = pp.grants.clone();
                d.child(ui::button(SharedString::from(format!("ac-rva-{i}")), "Revoke everywhere").small().icon("user-x").kind(ui::Kind::Danger).on_click(cx.listener(move |pg, _, _, cx| pg.revoke(&pp, all.clone(), cx))).render(t))
            });
        v_flex().bg(alpha(t.rail, 0.6)).child(head).child(grants).child(actions).into_any_element()
    }
}

impl Render for AccessPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        let servers = self.servers(cx);
        let snaps: Vec<&Snapshot> = servers.iter().filter_map(|s| self.snaps.get(&s.id)).collect();
        let all = people(&snaps);
        let q = ui::value(&self.search, cx).to_lowercase();
        let any_scanning = !self.scanning.is_empty();
        let header = ui::page_header(
            &t,
            "Access",
            Some("Who can sign in to your servers with an SSH key. Scans only read; nothing changes until you add or revoke.".into()),
            vec![
                ui::button("ac-export", "Export CSV").icon("download").disabled(all.is_empty()).on_click(cx.listener(|p, _, window, cx| p.export(window, cx))).render(&t).into_any_element(),
                ui::button("ac-add", "Add a key").icon("key-round").disabled(snaps.is_empty()).tooltip(if snaps.is_empty() { "Scan your servers first" } else { "Give a key access to servers" }).on_click(cx.listener(|p, _, window, cx| p.open_add(None, window, cx))).render(&t).into_any_element(),
                ui::primary("ac-scan", if snaps.is_empty() { "Scan servers" } else { "Scan again" }).icon("refresh-cw").loading(any_scanning).disabled(servers.is_empty()).on_click(cx.listener(|p, _, _, cx| p.scan_all(cx))).render(&t).into_any_element(),
            ],
        );
        let chips = h_flex().gap(px(8.)).flex_wrap().children(servers.iter().enumerate().map(|(i, s)| self.server_chip(&t, s, i, cx)));
        if snaps.is_empty() {
            let body = if servers.is_empty() {
                ui::empty_state(&t, "users", "No servers yet", "Add a server, then scan it to see every key that can sign in.", vec![]).into_any_element()
            } else {
                ui::empty_state(
                    &t,
                    "shield-check",
                    "See who has access",
                    "Rigs signs in to each server and reads every account's authorized_keys (as root where sudo works without a password). Nothing on the servers changes.",
                    vec![ui::primary("ac-first", format!("Scan {} server{}", servers.len(), if servers.len() == 1 { "" } else { "s" })).icon("refresh-cw").loading(any_scanning).on_click(cx.listener(|p, _, _, cx| p.scan_all(cx))).render(&t).into_any_element()],
                )
                .into_any_element()
            };
            return div().id("ac-scroll").size_full().overflow_y_scroll().child(v_flex().px(px(28.)).py(px(24.)).gap(px(18.)).child(header).child(chips).child(body)).into_any_element();
        }
        let admin_people = all.iter().filter(|p| p.admin()).count();
        let unnamed = all.iter().filter(|p| p.names.is_empty()).count();
        let pw_servers: Vec<String> = snaps.iter().filter(|s| s.password_login == Some(true)).map(|s| self.server_name(s.server, cx)).collect();
        let root_grants: usize = snaps.iter().map(|s| s.accounts.iter().filter(|a| a.uid == 0).map(|a| a.keys.len()).sum::<usize>()).sum();
        let limited = snaps.iter().filter(|s| !s.elevated).count();
        let stats = h_flex()
            .gap(px(10.))
            .child(ui::tile(&t, "key-round", t.accent, "Keys", all.len().to_string(), format!("on {} server{}", snaps.len(), if snaps.len() == 1 { "" } else { "s" })))
            .child(ui::tile(&t, "shield-alert", if admin_people > 0 { t.danger } else { t.success }, "Admin keys", admin_people.to_string(), format!("{root_grants} straight into root")))
            .child(ui::tile(&t, "circle-alert", if unnamed > 0 { t.warn } else { t.success }, "Unnamed keys", unnamed.to_string(), "no comment to say whose"))
            .child(ui::tile(&t, "lock-open", if pw_servers.is_empty() { t.success } else { t.warn }, "Password login", if pw_servers.is_empty() { "Off".into() } else { format!("{} on", pw_servers.len()) }, if pw_servers.is_empty() { "keys only everywhere".to_owned() } else { pw_servers.join(", ") }));
        let shown: Vec<&Person> = all
            .iter()
            .filter(|p| match self.filter {
                Filter::All => true,
                Filter::Admin => p.admin(),
                Filter::Unnamed => p.names.is_empty(),
                Filter::Mac => self.mac_keys.values().any(|k| *k == p.key.data),
            })
            .filter(|p| {
                q.is_empty()
                    || p.names.iter().any(|n| n.to_lowercase().contains(&q))
                    || p.key.fingerprint().to_lowercase().contains(&q)
                    || p.grants.iter().any(|g| g.account.to_lowercase().contains(&q) || self.server_name(g.server, cx).to_lowercase().contains(&q))
            })
            .collect();
        let labels = [
            (Filter::All, format!("All {}", all.len())),
            (Filter::Admin, format!("Admin {admin_people}")),
            (Filter::Unnamed, format!("Unnamed {unnamed}")),
            (Filter::Mac, "This Mac".to_owned()),
        ];
        let refs: Vec<(Filter, &str)> = labels.iter().map(|(f, s)| (*f, s.as_str())).collect();
        let toolbar = h_flex()
            .gap(px(10.))
            .items_center()
            .child(div().w(px(320.)).child(ui::text_field(&t, "ac-q", &self.search)))
            .child(ui::segmented(&t, "ac-f", &refs, &self.filter, {
                let w = cx.entity().downgrade();
                move |f, _, cx| {
                    let _ = w.update(cx, |p, cx| {
                        p.filter = f;
                        cx.notify();
                    });
                }
            }));
        let list: AnyElement = if shown.is_empty() {
            ui::card(&t, vec![div().p(px(18.)).text_size(px(12.5)).text_color(t.muted).child("No keys match.").into_any_element()]).into_any_element()
        } else {
            let head = h_flex()
                .px(px(14.))
                .py(px(8.))
                .gap(px(12.))
                .child(div().w(px(13.)))
                .child(div().w(px(26.)))
                .child(div().flex_1().child(ui::th(&t, "KEY")))
                .child(div().w(px(260.)).child(ui::th(&t, "SERVERS")))
                .child(div().w(px(150.)).child(ui::th(&t, "ACCESS")))
                .into_any_element();
            let mut rows = vec![head];
            for (i, p) in shown.iter().enumerate() {
                rows.push(self.person_row(&t, p, i, &servers, cx));
            }
            ui::card(&t, rows).into_any_element()
        };
        div()
            .id("ac-scroll")
            .size_full()
            .overflow_y_scroll()
            .child(
                v_flex()
                    .px(px(28.))
                    .py(px(24.))
                    .gap(px(16.))
                    .child(header)
                    .child(stats)
                    .child(chips)
                    .when(limited > 0, |d| d.child(ui::notice(&t, Tone::Warn, "triangle-alert", format!("{limited} server{} could only be read as the login account (sudo wants a password), so other accounts' keys aren't shown there.", if limited == 1 { "" } else { "s" }), None)))
                    .child(toolbar)
                    .child(list),
            )
            .into_any_element()
    }
}

// ---------------------------------------------------------------- add

struct AddKeyDialog {
    page: WeakEntity<AccessPage>,
    servers: Vec<Server>,
    snaps: HashMap<Uuid, Snapshot>,
    key_input: Entity<InputState>,
    fixed: Option<Key>,
    /// Picked targets: server → account.
    picked: BTreeMap<Uuid, String>,
    error: Option<String>,
    _sub: Subscription,
}

impl AddKeyDialog {
    fn new(key: Option<Key>, servers: Vec<Server>, snaps: HashMap<Uuid, Snapshot>, page: WeakEntity<AccessPage>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let key_input = ui::input(window, cx, "ssh-ed25519 AAAA… name@laptop", "");
        if key.is_none() {
            key_input.update(cx, |s, cx| s.focus(window, cx));
        }
        let sub = cx.subscribe(&key_input, |d: &mut Self, _, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Change) {
                d.error = None;
                cx.notify();
            }
        });
        AddKeyDialog { page, servers, snaps, key_input, fixed: key, picked: BTreeMap::new(), error: None, _sub: sub }
    }

    fn key(&self, cx: &App) -> Result<Key, String> {
        if let Some(k) = &self.fixed {
            return Ok(k.clone());
        }
        let text = ui::value(&self.key_input, cx).trim().to_owned();
        if text.is_empty() {
            return Err("Paste a public key.".into());
        }
        if text.contains("PRIVATE KEY") {
            return Err("That is a private key. Paste the public key (the .pub file) instead.".into());
        }
        let k = Key::parse(&text).ok_or("That doesn't look like an SSH public key (ssh-ed25519 AAAA… name).")?;
        if k.fingerprint() == "invalid key" {
            return Err("The key data isn't valid base64.".into());
        }
        Ok(k)
    }

    fn has(&self, server: Uuid, account: &str, key: &Key) -> bool {
        self.snaps.get(&server).is_some_and(|s| s.accounts.iter().any(|a| a.name == account && a.keys.iter().any(|k| k.data == key.data)))
    }

    fn submit(&mut self, cx: &mut Context<Self>) {
        let key = match self.key(cx) {
            Ok(k) => k,
            Err(e) => {
                self.error = Some(e);
                cx.notify();
                return;
            }
        };
        let targets: Vec<(Uuid, String)> = self.picked.iter().map(|(s, a)| (*s, a.clone())).filter(|(s, a)| !self.has(*s, a, &key)).collect();
        if targets.is_empty() {
            self.error = Some(if self.picked.is_empty() { "Pick at least one server.".into() } else { "The key is already on every account you picked.".into() });
            cx.notify();
            return;
        }
        let label = if key.comment.is_empty() { key.label().to_owned() } else { key.comment.clone() };
        overlay::close_modal(cx);
        let _ = self.page.update(cx, |p, cx| {
            for (server, account) in targets {
                let msg = format!("Added {label} to {account} on {}", p.server_name(server, cx));
                p.change(server, account.clone(), sk::add_key_script(&account, &key), msg, cx);
            }
        });
    }
}

impl Render for AddKeyDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        let key = self.key(cx).ok();
        let rows: Vec<AnyElement> = self
            .servers
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let snap = self.snaps.get(&s.id);
                let on = self.picked.contains_key(&s.id);
                let mut accounts: Vec<String> = snap.map(|sn| sn.accounts.iter().map(|a| a.name.clone()).collect()).unwrap_or_default();
                if !accounts.contains(&s.user) {
                    accounts.insert(0, s.user.clone());
                }
                let current = self.picked.get(&s.id).cloned().unwrap_or_else(|| s.user.clone());
                let already = key.as_ref().is_some_and(|k| self.has(s.id, &current, k));
                let elevated = snap.is_some_and(|sn| sn.elevated);
                let id = s.id;
                let user = s.user.clone();
                let w = cx.entity().downgrade();
                h_flex()
                    .px(px(12.))
                    .py(px(7.))
                    .gap(px(10.))
                    .items_center()
                    .child(ui::toggle(&t, ("ak-on", i), on, cx.listener(move |d, _, _, cx| {
                        if d.picked.remove(&id).is_none() {
                            d.picked.insert(id, user.clone());
                        }
                        d.error = None;
                        cx.notify();
                    })))
                    .child(v_flex().flex_1().min_w_0().child(div().truncate().text_size(px(12.5)).font_weight(FontWeight::MEDIUM).child(s.name.clone())).child(div().truncate().text_size(px(11.)).font_family(MONO).text_color(t.dim).child(s.host.clone())))
                    .when(already && on, |d| d.child(ui::pill(&t, "already there", Tone::Muted)))
                    .when(!elevated && snap.is_some(), |d| d.child(div().text_size(px(11.)).text_color(t.dim).child("own account only")))
                    .child(ui::dropdown(&t, SharedString::from(format!("ak-acc-{i}")), Some("as"), accounts.into_iter().map(|a| (a.clone(), a)).collect(), &current, move |a: String, _, cx| {
                        let _ = w.update(cx, |d, cx| {
                            d.picked.insert(id, a);
                            cx.notify();
                        });
                    }))
                    .into_any_element()
            })
            .collect();
        let n = self.picked.len();
        let content = v_flex()
            .gap(px(12.))
            .child(match &self.fixed {
                Some(k) => h_flex()
                    .gap(px(10.))
                    .items_center()
                    .p(px(10.))
                    .rounded(px(8.))
                    .bg(t.rail)
                    .border_1()
                    .border_color(t.subtle_border)
                    .child(ui::avatar(&t, if k.comment.is_empty() { "?" } else { &k.comment }, 24.))
                    .child(v_flex().min_w_0().child(div().text_size(px(12.5)).font_weight(FontWeight::MEDIUM).child(if k.comment.is_empty() { "Unnamed key".to_owned() } else { k.comment.clone() })).child(div().truncate().text_size(px(11.)).font_family(MONO).text_color(t.dim).child(k.fingerprint())))
                    .into_any_element(),
                None => ui::field(&t, "Public key", true, ui::mono_field(&t, "ak-key", &self.key_input)).into_any_element(),
            })
            .when_some(key.as_ref().filter(|_| self.fixed.is_none()), |d, k| d.child(div().text_size(px(11.5)).text_color(t.success).child(format!("{} · {}", k.label(), k.fingerprint()))))
            .child(div().text_size(px(12.)).text_color(t.muted).child("Pick the servers and the account it should sign in as. Accounts other than the login one need sudo."))
            .child(div().id("ak-list").max_h(px(340.)).overflow_y_scroll().child(ui::card(&t, rows)));
        let footer = vec![
            div().flex_1().text_size(px(11.5)).text_color(t.danger).child(self.error.clone().unwrap_or_default()).into_any_element(),
            ui::button("ak-cancel", "Cancel").on_click(|_, _, cx| overlay::close_modal(cx)).render(&t).into_any_element(),
            ui::primary("ak-go", if n == 0 { "Add key".to_owned() } else { format!("Add to {n} server{}", if n == 1 { "" } else { "s" }) }).icon("key-round").on_click(cx.listener(|d, _, _, cx| d.submit(cx))).render(&t).into_any_element(),
        ];
        overlay::frame(&t, "Add a key", 620., content, footer)
    }
}

#[cfg(test)]
mod tests {
    use super::{Acc, Snapshot, csv, people};
    use crate::sections::ssh_keys::Key;
    use uuid::Uuid;

    fn key(data: &str, comment: &str) -> Key {
        Key { options: String::new(), kind: "ssh-ed25519".into(), data: format!("AAAAC3NzaC1lZDI1NTE5AAAAI{data:A<43}"), comment: comment.into() }
    }

    #[test]
    fn groups_people() {
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let s1 = Snapshot { server: a, at: 0, elevated: true, me: "ubuntu".into(), password_login: Some(false), root_login: None, accounts: vec![
            Acc { name: "root".into(), uid: 0, admin: true, locked: false, unreadable: false, keys: vec![key("x", "ops@laptop")] },
            Acc { name: "ubuntu".into(), uid: 1000, admin: true, locked: false, unreadable: false, keys: vec![key("x", "ops@laptop"), key("y", "")] },
        ] };
        let s2 = Snapshot { server: b, at: 0, elevated: false, me: "deploy".into(), password_login: Some(true), root_login: None, accounts: vec![
            Acc { name: "deploy".into(), uid: 1001, admin: false, locked: false, unreadable: false, keys: vec![key("x", "ops@desk"), key("z", "ci")] },
        ] };
        let p = people(&[&s1, &s2]);
        assert_eq!(p.len(), 3);
        assert_eq!(p[0].label(), "ops@laptop");
        assert_eq!(p[0].names, vec!["ops@laptop", "ops@desk"]);
        assert_eq!(p[0].grants.len(), 3);
        assert_eq!(p[0].servers(), 2);
        assert!(p[0].admin());
        let unnamed = p.iter().find(|x| x.names.is_empty()).unwrap();
        assert_eq!(unnamed.label(), "Unnamed key");
        let out = csv(&p, &[]);
        assert_eq!(out.lines().count(), 1 + 3 + 1 + 1);
        assert!(out.starts_with("server,host,account,admin"));
    }
}

#[cfg(test)]
mod live {
    use crate::sections::ssh_keys::{self as sk, Key};

    #[test]
    #[ignore]
    fn live_access() {
        let Some(s) = crate::testkit::session() else { return };
        let (scan, elevated) = super::scan(&s).unwrap();
        assert!(elevated, "tester has passwordless sudo");
        let names: Vec<&str> = scan.accounts.iter().map(|a| a.name.as_str()).collect();
        assert!(names.contains(&"tester") && names.contains(&"deploy") && names.contains(&"root"), "{names:?}");
        let mine = sk::mac_key(&s.server).expect("test key has a .pub");
        assert!(scan.accounts.iter().find(|a| a.name == "tester").unwrap().keys.iter().any(|k| k.data == mine));

        // Add a throwaway key to deploy, find it, revoke it; tester's key stays.
        let pubkey = std::fs::read_to_string(format!("{}.pub", std::env::var("RIGS_TEST_KEY").unwrap())).unwrap();
        let mut k = Key::parse(pubkey.trim()).unwrap();
        k.comment = "rigs-live-test".into();
        let o = s.exec_sudo(&sk::add_key_script("deploy", &k)).unwrap();
        assert!(o.ok(), "{}", o.stderr);
        let again = s.exec_sudo(&sk::add_key_script("deploy", &k)).unwrap();
        assert!(again.stdout.contains("already there"));
        let (scan, _) = super::scan(&s).unwrap();
        let snap = super::Snapshot::from_scan(s.server.id, scan, true);
        let p = super::people(&[&snap]);
        let me = p.iter().find(|p| p.key.data == mine).unwrap();
        assert!(me.grants.iter().any(|g| g.account == "deploy") && me.grants.iter().any(|g| g.account == "tester"));
        let perms = crate::testkit::sh(&s, "sudo stat -c '%U %a' ~deploy/.ssh/authorized_keys ~deploy/.ssh");
        assert_eq!(perms.split_whitespace().collect::<Vec<_>>(), ["deploy", "600", "deploy", "700"]);
        let o = s.exec_sudo(&sk::revoke_script(&k.data, &["deploy".into()])).unwrap();
        assert!(o.ok(), "{}", o.stderr);
        let (scan, _) = super::scan(&s).unwrap();
        assert!(scan.accounts.iter().find(|a| a.name == "deploy").unwrap().keys.iter().all(|x| x.data != mine));
        assert!(scan.accounts.iter().find(|a| a.name == "tester").unwrap().keys.iter().any(|x| x.data == mine), "tester's own key must survive");
        // Not elevated: a server without passwordless sudo still lists the login account.
        let o = s.exec(sk::SCAN).unwrap();
        assert!(sk::parse_scan(&o.stdout).accounts.iter().any(|a| a.name == "tester"));
        s.disconnect();
    }
}
