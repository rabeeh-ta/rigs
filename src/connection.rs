//! New / Edit connection: paste an ssh command, import from ~/.ssh/config, or
//! fill the form; we test the connection before saving.

use crate::model;
use crate::overlay::{self, close_modal};
use crate::ssh::Session;
use crate::store::{Auth, Server};
use crate::theme::MONO;
use crate::ui::{self, Tone};
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_base::input::{InputEvent, InputState};
use gpui_base::{h_flex, v_flex};
use regex::Regex;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Ssh,
    Pem,
}

#[derive(Clone, PartialEq)]
enum Phase {
    Form,
    Testing,
    Failed(String),
}

pub struct ConnectionDialog {
    editing: Option<Server>,
    tab: Tab,
    paste: Entity<InputState>,
    name: Entity<InputState>,
    host: Entity<InputState>,
    port: Entity<InputState>,
    user: Entity<InputState>,
    key: Entity<InputState>,
    secret: Entity<InputState>,
    proxy: Entity<InputState>,
    kind: Option<String>,
    password_on: bool,
    remember: bool,
    advanced: bool,
    paste_note: Option<(Tone, String)>,
    errors: Vec<String>,
    phase: Phase,
    config_hosts: Option<Vec<ConfigHost>>,
    _subs: Vec<Subscription>,
    _task: Option<Task<()>>,
}

pub fn open(window: &mut Window, cx: &mut App, editing: Option<Server>) {
    let v = cx.new(|cx| ConnectionDialog::new(editing, window, cx));
    overlay::open_modal(cx, v.into());
}

impl ConnectionDialog {
    fn new(editing: Option<Server>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let s = editing.clone().unwrap_or_else(Server::new);
        let key_path = match &s.auth {
            Auth::Key { path } => path.clone(),
            _ => String::new(),
        };
        let paste = ui::input(window, cx, "ssh -i ~/.ssh/mykey.pem user@192.168.1.1 -p 2222", "");
        let name = ui::input(window, cx, "My Development Server", &s.name);
        let host = ui::input(window, cx, "192.168.1.1", &s.host);
        let port = ui::input(window, cx, "22", &s.port.to_string());
        let user = ui::input(window, cx, "ubuntu", &s.user);
        let key = ui::input(window, cx, "~/.ssh/id_ed25519", &key_path);
        let secret = ui::masked_input(window, cx, if editing.is_some() { "Leave blank to keep the saved one" } else { "" });
        let proxy = ui::input(window, cx, "ssh -W %h:%p user@bastion", s.proxy_command.as_deref().unwrap_or(""));
        let sub = cx.subscribe_in(&paste, window, |this: &mut Self, input, ev: &InputEvent, window, cx| {
            if matches!(ev, InputEvent::Change) {
                let text = ui::value(input, cx);
                this.apply_paste(&text, window, cx);
            }
        });
        ConnectionDialog {
            tab: if matches!(s.auth, Auth::Key { .. }) { Tab::Pem } else { Tab::Ssh },
            password_on: matches!(s.auth, Auth::Password) || s.passphrase,
            kind: s.kind.clone(),
            editing,
            paste,
            name,
            host,
            port,
            user,
            key,
            secret,
            proxy,
            remember: true,
            advanced: s.proxy_command.as_deref().is_some_and(|p| !p.is_empty()),
            paste_note: None,
            errors: vec![],
            phase: Phase::Form,
            config_hosts: None,
            _subs: vec![sub],
            _task: None,
        }
    }

    fn set(&self, input: &Entity<InputState>, v: &str, window: &mut Window, cx: &mut Context<Self>) {
        let v = v.to_owned();
        input.update(cx, |s, cx| s.set_value(v, window, cx));
    }

    fn apply_paste(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        match parse_ssh_command(text) {
            Ok(None) => self.paste_note = None,
            Err(e) => self.paste_note = Some((Tone::Danger, e)),
            Ok(Some(p)) => {
                if let Some(u) = &p.user {
                    self.set(&self.user.clone(), u, window, cx);
                }
                if let Some(h) = &p.host {
                    self.set(&self.host.clone(), h, window, cx);
                    if ui::value(&self.name, cx).trim().is_empty() {
                        self.set(&self.name.clone(), h, window, cx);
                    }
                }
                self.set(&self.port.clone(), &p.port.unwrap_or(22).to_string(), window, cx);
                if let Some(k) = &p.key {
                    self.tab = Tab::Pem;
                    self.set(&self.key.clone(), k, window, cx);
                } else {
                    self.tab = Tab::Ssh;
                }
                self.paste_note = Some(if p.ignored_key {
                    (Tone::Warn, "Filled host and user, but ignored the -i value because it isn't a key file path. Choose the key on the .pem tab if needed.".into())
                } else {
                    (Tone::Success, "Filled in from your command.".into())
                });
            }
        }
        cx.notify();
    }

    fn fill_from_config(&mut self, h: &ConfigHost, window: &mut Window, cx: &mut Context<Self>) {
        self.set(&self.name.clone(), &h.alias.chars().take(50).collect::<String>(), window, cx);
        self.set(&self.host.clone(), h.host_name.as_deref().unwrap_or(&h.alias), window, cx);
        self.set(&self.port.clone(), &h.port.unwrap_or(22).to_string(), window, cx);
        if let Some(u) = &h.user {
            self.set(&self.user.clone(), u, window, cx);
        }
        let proxy = h.proxy_command.clone().or_else(|| h.proxy_jump.as_ref().map(|j| format!("ssh -W %h:%p {j}")));
        if let Some(p) = proxy {
            self.advanced = true;
            self.set(&self.proxy.clone(), &p, window, cx);
        }
        match &h.identity_file {
            Some(k) => {
                self.tab = Tab::Pem;
                self.set(&self.key.clone(), k, window, cx);
            }
            None => self.tab = Tab::Ssh,
        }
        self.config_hosts = None;
        self.paste_note = Some((Tone::Success, format!("Imported “{}” from ~/.ssh/config", h.alias)));
        cx.notify();
    }

    fn build(&self, cx: &App) -> Result<(Server, Option<String>), Vec<String>> {
        let mut errs = vec![];
        let name = ui::value(&self.name, cx).trim().to_owned();
        let host = ui::value(&self.host, cx).trim().to_owned();
        let user = ui::value(&self.user, cx).trim().to_owned();
        let port_s = ui::value(&self.port, cx).trim().to_owned();
        let key = ui::value(&self.key, cx).trim().to_owned();
        let secret = ui::value(&self.secret, cx);
        let proxy = ui::value(&self.proxy, cx).trim().to_owned();
        if name.is_empty() {
            errs.push("Server name is required.".into());
        } else if name.chars().count() > 50 {
            errs.push("Server name can be at most 50 characters.".into());
        }
        if host.is_empty() {
            errs.push("IP address or host is required.".into());
        } else if !valid_host(&host) {
            errs.push("Enter a valid IPv4 address or host name.".into());
        }
        let port = match port_s.parse::<u32>() {
            Ok(p) if (1..=65535).contains(&p) => p as u16,
            _ => {
                errs.push("Port must be a whole number between 1 and 65535.".into());
                22
            }
        };
        if user.is_empty() {
            errs.push("Username is required.".into());
        } else if !Regex::new(r"^[a-zA-Z0-9._-]+$").unwrap().is_match(&user) {
            errs.push("Username can contain letters, digits, dot, underscore and dash.".into());
        }
        if self.tab == Tab::Pem {
            if key.is_empty() {
                errs.push("Choose a private key file.".into());
            } else if !std::path::Path::new(&crate::ssh::expand_tilde(&key)).is_file() {
                errs.push(format!("No key file at {key}."));
            }
        }
        if proxy.contains('\n') || proxy.chars().any(|c| c.is_control()) {
            errs.push("Proxy command cannot contain line breaks or control characters.".into());
        }
        let mut s = self.editing.clone().unwrap_or_else(Server::new);
        if let Some(dup) = model::model(cx).read(cx).servers.iter().find(|o| o.id != s.id && o.host.eq_ignore_ascii_case(&host) && o.port == port && o.user == user) {
            errs.push(format!("You already have a connection to this exact server ({}).", dup.name));
        }
        if self.password_on && self.tab == Tab::Ssh && secret.is_empty() && crate::keychain::get(&s.id.to_string(), "password").is_none() {
            errs.push("Enter the server password.".into());
        }
        if !errs.is_empty() {
            return Err(errs);
        }
        s.name = name;
        s.host = host;
        s.port = port;
        s.user = user;
        s.kind = self.kind.clone();
        s.proxy_command = (!proxy.is_empty()).then_some(proxy);
        s.auth = match (self.tab, self.password_on) {
            (Tab::Pem, _) => Auth::Key { path: key },
            (Tab::Ssh, true) => Auth::Password,
            (Tab::Ssh, false) => Auth::Default,
        };
        s.passphrase = self.tab == Tab::Pem && self.password_on;
        Ok((s, (!secret.is_empty()).then_some(secret)))
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (server, secret) = match self.build(cx) {
            Ok(v) => v,
            Err(e) => {
                self.errors = e;
                cx.notify();
                return;
            }
        };
        self.errors.clear();
        let id = server.id.to_string();
        let kind = if matches!(server.auth, Auth::Key { .. }) { "passphrase" } else { "password" };
        // The askpass helper reads the Keychain, so the secret must be there before we dial.
        if let Some(sec) = &secret {
            if let Err(e) = crate::keychain::set(&id, kind, sec) {
                self.errors = vec![format!("{e}")];
                cx.notify();
                return;
            }
        }
        self.phase = Phase::Testing;
        cx.notify();
        let is_new = self.editing.is_none();
        let test = server.clone();
        let _ = window;
        self._task = Some(crate::remote::run(
            cx,
            move || Session::connect(test).map(|s| s.disconnect()),
            move |this: &mut Self, result, cx| match result {
                Ok(()) => {
                    model::upsert_server(cx, server.clone());
                    close_modal(cx);
                    overlay::ok(cx, if is_new { format!("Added {}", server.name) } else { format!("Updated {}", server.name) });
                    let id = server.id;
                    cx.defer(move |cx| {
                        if let Some(w) = cx.active_window() {
                            let _ = w.update(cx, |_, window, cx| model::open_server(window, cx, id, None));
                        }
                    });
                }
                Err(e) => this.phase = Phase::Failed(format!("{e:#}")),
            },
        ));
    }

    fn save_without_test(&mut self, cx: &mut Context<Self>) {
        match self.build(cx) {
            Ok((server, secret)) => {
                if let Some(sec) = secret {
                    let kind = if matches!(server.auth, Auth::Key { .. }) { "passphrase" } else { "password" };
                    let _ = crate::keychain::set(&server.id.to_string(), kind, &sec);
                }
                let name = server.name.clone();
                model::upsert_server(cx, server);
                close_modal(cx);
                overlay::ok(cx, format!("Saved {name}"));
            }
            Err(e) => {
                self.errors = e;
                cx.notify();
            }
        }
    }

    fn render_config_picker(&self, t: &crate::theme::Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        let hosts = self.config_hosts.as_ref()?;
        let saved: Vec<(String, u16, String)> = model::model(cx).read(cx).servers.iter().map(|s| (s.host.to_lowercase(), s.port, s.user.clone())).collect();
        let rows: Vec<AnyElement> = if hosts.is_empty() {
            vec![div().p(px(12.)).text_size(px(12.)).text_color(t.muted).child("No concrete hosts in ~/.ssh/config.").into_any_element()]
        } else {
            hosts
                .iter()
                .enumerate()
                .map(|(i, h)| {
                    let h2 = h.clone();
                    let host = h.host_name.clone().unwrap_or(h.alias.clone());
                    let added = saved.iter().any(|(sh, sp, su)| *sh == host.to_lowercase() && *sp == h.port.unwrap_or(22) && Some(su) == h.user.as_ref());
                    let hover = t.row_hover;
                    h_flex()
                        .id(("cfg", i))
                        .px(px(12.))
                        .py(px(8.))
                        .gap(px(10.))
                        .items_center()
                        .cursor_pointer()
                        .hover(move |s| s.bg(hover))
                        .on_click(cx.listener(move |this, _, window, cx| this.fill_from_config(&h2, window, cx)))
                        .child(ui::icon("server", 14., t.dim))
                        .child(div().text_size(px(12.5)).font_weight(FontWeight::MEDIUM).text_color(t.foreground).child(h.alias.clone()))
                        .child(div().flex_grow(1.).text_size(px(11.5)).font_family(MONO).text_color(t.dim).child(format!("{}@{}:{}", h.user.clone().unwrap_or_default(), host, h.port.unwrap_or(22))))
                        .when(added, |d| d.child(ui::pill(t, "Added", Tone::Success)))
                        .into_any_element()
                })
                .collect()
        };
        Some(v_flex().gap(px(6.)).child(ui::heading(t, format!("Found {} hosts in ~/.ssh/config", hosts.len()), None)).child(div().id("cfg-list").max_h(px(220.)).overflow_y_scroll().child(ui::card(t, rows))).into_any_element())
    }
}

impl Render for ConnectionDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        let editing = self.editing.is_some();
        let title = if editing { "Edit Connection" } else { "Connect to Server" };
        let testing = self.phase == Phase::Testing;

        let tabs = ui::segmented(&t, "auth-tab", &[(Tab::Ssh, "SSH-based connection"), (Tab::Pem, ".pem key-based connection")], &self.tab, {
            let e = cx.entity().downgrade();
            move |v, _, cx| {
                let _ = e.update(cx, |this, cx| {
                    this.tab = v;
                    cx.notify();
                });
            }
        });
        let kinds = [(None, "None"), (Some("production".to_string()), "Production"), (Some("staging".into()), "Staging"), (Some("development".into()), "Development")];
        let kind_seg = ui::segmented(&t, "kind", &kinds.iter().map(|(k, l)| (k.clone(), *l)).collect::<Vec<_>>(), &self.kind, {
            let e = cx.entity().downgrade();
            move |v, _, cx| {
                let _ = e.update(cx, |this, cx| {
                    this.kind = v;
                    cx.notify();
                });
            }
        });
        let name_len = ui::value(&self.name, cx).chars().count();
        let pw_label = if self.tab == Tab::Pem { "Key is protected by a passphrase" } else { "Server is password protected" };
        let pw_about = if self.tab == Tab::Pem { "Rigs stores the passphrase in your Keychain and gives it to ssh when asked." } else { "Log in with a password instead of keys. It is kept in your Keychain." };

        let body = v_flex()
            .gap(px(14.))
            .child(ui::notice(&t, Tone::Success, "lock", "Your keys and passwords stay on this Mac, in the Keychain.", None))
            .child(
                ui::field(&t, "Paste your SSH command", false, ui::mono_field(&t, "paste", &self.paste))
                    .child(
                        h_flex()
                            .justify_between()
                            .child(div().text_size(px(11.5)).text_color(t.dim).child("Fills in the fields below automatically."))
                            .child(
                                div()
                                    .id("import-config")
                                    .text_size(px(11.5))
                                    .text_color(t.accent)
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.config_hosts = if this.config_hosts.is_some() { None } else { Some(read_ssh_config()) };
                                        cx.notify();
                                    }))
                                    .child(if self.config_hosts.is_some() { "Hide ~/.ssh/config hosts" } else { "Import from ~/.ssh/config" }),
                            ),
                    )
                    .when_some(self.paste_note.clone(), |d, (tone, msg)| d.child(div().text_size(px(11.5)).text_color(ui::tone_color(&t, tone)).child(msg))),
            )
            .when_some(self.render_config_picker(&t, cx), |d, p| d.child(p))
            .child(tabs)
            .child(
                ui::field(&t, "Server Name", true, ui::text_field(&t, "name", &self.name))
                    .child(div().text_size(px(11.)).text_color(if name_len > 50 { t.danger } else { t.dim }).child(format!("{name_len} / 50"))),
            )
            .child(
                h_flex()
                    .gap(px(10.))
                    .items_start()
                    .child(div().flex_1().child(ui::field(&t, "IP Address or Host", true, ui::text_field(&t, "host", &self.host))))
                    .child(div().w(px(110.)).child(ui::field(&t, "Port", true, ui::text_field(&t, "port", &self.port)))),
            )
            .child(ui::field(&t, "Username", true, ui::text_field(&t, "user", &self.user)))
            .child(ui::field(&t, "Type (optional)", false, kind_seg))
            .when(self.tab == Tab::Pem, |d| {
                let key = self.key.clone();
                d.child(
                    ui::field(&t, "Private key file", true, h_flex().gap(px(8.)).child(div().flex_1().child(ui::mono_field(&t, "key", &self.key))).child(
                        ui::button("browse", "Browse…")
                            .icon("folder-open")
                            .on_click(cx.listener(move |_, _, window, cx| {
                                let rx = cx.prompt_for_paths(PathPromptOptions { files: true, directories: false, multiple: false, prompt: Some("Choose key".into()) });
                                let key = key.clone();
                                cx.spawn_in(window, async move |this, cx| {
                                    if let Ok(Ok(Some(paths))) = rx.await {
                                        if let Some(p) = paths.first() {
                                            let home = dirs::home_dir().map(|h| h.display().to_string()).unwrap_or_default();
                                            let mut s = p.display().to_string();
                                            if !home.is_empty() && s.starts_with(&home) {
                                                s = format!("~{}", &s[home.len()..]);
                                            }
                                            let _ = this.update_in(cx, |_, window, cx| key.update(cx, |k, cx| k.set_value(s, window, cx)));
                                        }
                                    }
                                })
                                .detach();
                            }))
                            .render(&t),
                    )),
                )
            })
            .child(ui::card(
                &t,
                vec![
                    ui::row(&t, pw_label, Some(pw_about.into()), Some(ui::toggle(&t, "pw-toggle", self.password_on, cx.listener(|this, _, _, cx| {
                        this.password_on = !this.password_on;
                        cx.notify();
                    })).into_any_element()))
                    .into_any_element(),
                ],
            ))
            .when(self.password_on, |d| {
                d.child(ui::field(&t, if self.tab == Tab::Pem { "Key passphrase" } else { "Password" }, !editing && self.tab == Tab::Ssh, ui::text_field(&t, "secret", &self.secret)))
            })
            .child(
                v_flex()
                    .gap(px(8.))
                    .child(
                        h_flex()
                            .id("adv")
                            .gap(px(6.))
                            .items_center()
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.advanced = !this.advanced;
                                cx.notify();
                            }))
                            .child(ui::icon(if self.advanced { "chevron-down" } else { "chevron-right" }, 13., t.dim))
                            .child(div().text_size(px(12.)).font_weight(FontWeight::MEDIUM).text_color(t.muted).child("Advanced options")),
                    )
                    .when(self.advanced, |d| d.child(ui::field(&t, "Proxy command (optional)", false, ui::mono_field(&t, "proxy", &self.proxy)))),
            )
            .when(!self.errors.is_empty(), |d| d.child(v_flex().gap(px(4.)).children(self.errors.iter().map(|e| div().text_size(px(12.)).text_color(t.danger).child(e.clone())))))
            .when_some(if let Phase::Failed(e) = &self.phase { Some(e.clone()) } else { None }, |d, e| d.child(ui::notice(&t, Tone::Danger, "circle-alert", e, None)));

        let mut footer = vec![ui::button("cancel", "Cancel").on_click(|_, _, cx| close_modal(cx)).render(&t).into_any_element()];
        if editing {
            footer.push(ui::button("save-only", "Save without testing").on_click(cx.listener(|this, _, _, cx| this.save_without_test(cx))).render(&t).into_any_element());
        }
        footer.push(
            ui::primary("submit", if testing { "Testing connection…" } else if editing { "Update Connection" } else { "Connect" })
                .loading(testing)
                .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx)))
                .render(&t)
                .into_any_element(),
        );
        overlay::frame(&t, title, 540., div().id("conn-body").max_h(px(560.)).overflow_y_scroll().child(body), footer)
    }
}

// ---- parsing ----

#[derive(Debug, Default, PartialEq)]
pub struct Parsed {
    pub user: Option<String>,
    pub host: Option<String>,
    pub port: Option<u16>,
    pub key: Option<String>,
    pub ignored_key: bool,
}

pub fn valid_host(h: &str) -> bool {
    let ip = Regex::new(r"^(25[0-5]|2[0-4]\d|1?\d?\d)(\.(25[0-5]|2[0-4]\d|1?\d?\d)){3}$").unwrap();
    let name = Regex::new(r"^([a-zA-Z0-9]([a-zA-Z0-9-]{0,61}[a-zA-Z0-9])?)(\.[a-zA-Z0-9]([a-zA-Z0-9-]{0,61}[a-zA-Z0-9])?)*$").unwrap();
    h.len() <= 253 && (ip.is_match(h) || name.is_match(h) || h.contains(':'))
}

/// CtrlOps' paste rules (spec 3.2).
pub fn parse_ssh_command(text: &str) -> Result<Option<Parsed>, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    if Regex::new(r"-----BEGIN[\s\S]*PRIVATE KEY|MII[A-Za-z0-9+/]{40,}").unwrap().is_match(text) {
        return Err("That looks like a key's contents, not an SSH command. Choose the key on the .pem tab, or paste e.g. ssh -i ~/.ssh/key.pem user@host -p 22".into());
    }
    let mut p = Parsed::default();
    if let Some(c) = Regex::new(r"(?:-p|--port)\s+(\d{1,5})\b").unwrap().captures(text) {
        let n: u32 = c[1].parse().unwrap_or(0);
        if !(1..=65535).contains(&n) {
            return Err(format!("Port {n} is out of range (1–65535)."));
        }
        p.port = Some(n as u16);
    }
    if let Some(c) = Regex::new(r#"-i\s+(?:"([^"]+)"|'([^']+)'|(\S+))"#).unwrap().captures(text) {
        let v = c.get(1).or(c.get(2)).or(c.get(3)).map(|m| m.as_str().to_owned()).unwrap_or_default();
        let blob = Regex::new(r"^[A-Za-z0-9+/=]{32,}$").unwrap().is_match(&v) && !v.contains('/');
        let looks = v.contains('/') || v.contains('\\') || v.starts_with('~') || Regex::new(r"(?i)\.(pem|key|ppk|pub|cer|crt)$").unwrap().is_match(&v) || Regex::new(r"(^|[\\/])id_(rsa|ed25519|ecdsa|dsa)$").unwrap().is_match(&v);
        if !v.starts_with("-----BEGIN") && !blob && looks {
            p.key = Some(v);
        } else {
            p.ignored_key = true;
        }
    }
    let mut skip_next = false;
    for tok in text.split_whitespace() {
        if skip_next {
            skip_next = false;
            continue;
        }
        if matches!(tok, "-i" | "-p" | "--port" | "-o" | "-J" | "-l" | "-F") {
            skip_next = true;
            continue;
        }
        if tok.starts_with('-') {
            continue;
        }
        if let Some(at) = tok.rfind('@').filter(|&i| i > 0) {
            let user = &tok[..at];
            let mut host = tok[at + 1..].to_owned();
            if let Some(c) = Regex::new(r":(\d+)$").unwrap().captures(&host.clone()) {
                host.truncate(host.len() - c[0].len());
                if p.port.is_none() {
                    p.port = c[1].parse().ok();
                }
            }
            if Regex::new(r"^[a-zA-Z0-9._-]+$").unwrap().is_match(user) && valid_host(&host) {
                p.user = Some(user.to_owned());
                p.host = Some(host);
                break;
            }
        }
    }
    if p.host.is_none() && p.port.is_none() && p.key.is_none() {
        return Err("Couldn't read a connection from that. Expected: ssh -i ~/.ssh/key.pem user@host -p 22".into());
    }
    Ok(Some(p))
}

#[derive(Clone, Debug, Default)]
pub struct ConfigHost {
    pub alias: String,
    pub host_name: Option<String>,
    pub port: Option<u16>,
    pub user: Option<String>,
    pub identity_file: Option<String>,
    pub proxy_jump: Option<String>,
    pub proxy_command: Option<String>,
}

/// Concrete `Host` entries from ~/.ssh/config and its Includes (wildcards skipped).
pub fn read_ssh_config() -> Vec<ConfigHost> {
    let Some(home) = dirs::home_dir() else { return vec![] };
    let mut out = vec![];
    let mut seen = std::collections::HashSet::new();
    read_config_file(&home.join(".ssh/config"), &home, &mut out, &mut seen, 0);
    out
}

fn read_config_file(path: &std::path::Path, home: &std::path::Path, out: &mut Vec<ConfigHost>, seen: &mut std::collections::HashSet<std::path::PathBuf>, depth: u32) {
    if depth > 4 || !seen.insert(path.to_path_buf()) {
        return;
    }
    let Ok(text) = std::fs::read_to_string(path) else { return };
    let mut current: Vec<usize> = vec![];
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (k, v) = match line.split_once(|c: char| c.is_whitespace() || c == '=') {
            Some((k, v)) => (k.to_lowercase(), v.trim().trim_start_matches('=').trim().trim_matches('"').to_owned()),
            None => continue,
        };
        match k.as_str() {
            "include" => {
                for pat in v.split_whitespace() {
                    let pat = if let Some(r) = pat.strip_prefix("~/") { home.join(r) } else if pat.starts_with('/') { pat.into() } else { home.join(".ssh").join(pat) };
                    let s = pat.display().to_string();
                    if s.contains('*') {
                        if let (Some(dir), Some(file)) = (pat.parent(), pat.file_name()) {
                            let re = Regex::new(&format!("^{}$", regex::escape(&file.to_string_lossy()).replace(r"\*", ".*"))).unwrap();
                            if let Ok(rd) = std::fs::read_dir(dir) {
                                let mut files: Vec<_> = rd.filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| p.file_name().is_some_and(|f| re.is_match(&f.to_string_lossy()))).collect();
                                files.sort();
                                for f in files {
                                    read_config_file(&f, home, out, seen, depth + 1);
                                }
                            }
                        }
                    } else {
                        read_config_file(&pat, home, out, seen, depth + 1);
                    }
                }
                current.clear();
            }
            "host" => {
                current.clear();
                for alias in v.split_whitespace() {
                    if alias.contains(['*', '?', '!']) {
                        continue;
                    }
                    current.push(out.len());
                    out.push(ConfigHost { alias: alias.to_owned(), ..Default::default() });
                }
            }
            "match" => current.clear(),
            _ => {
                for &i in &current {
                    let h = &mut out[i];
                    match k.as_str() {
                        "hostname" if h.host_name.is_none() => h.host_name = Some(v.clone()),
                        "port" if h.port.is_none() => h.port = v.parse().ok(),
                        "user" if h.user.is_none() => h.user = Some(v.clone()),
                        "identityfile" if h.identity_file.is_none() => h.identity_file = Some(v.clone()),
                        "proxyjump" if h.proxy_jump.is_none() => h.proxy_jump = Some(v.clone()),
                        "proxycommand" if h.proxy_command.is_none() => h.proxy_command = Some(v.clone()),
                        _ => {}
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paste_vectors() {
        let p = parse_ssh_command("ssh root@10.0.0.5").unwrap().unwrap();
        assert_eq!((p.user.as_deref(), p.host.as_deref(), p.port), (Some("root"), Some("10.0.0.5"), None));
        let p = parse_ssh_command("ssh -i ~/.ssh/a.pem ubuntu@ec2.example.com -p 2222").unwrap().unwrap();
        assert_eq!((p.key.as_deref(), p.port), (Some("~/.ssh/a.pem"), Some(2222)));
        assert_eq!(parse_ssh_command("ssh deploy@host:2200").unwrap().unwrap().port, Some(2200));
        assert!(parse_ssh_command("ssh -p 70000 a@b").is_err());
        assert!(parse_ssh_command("ssh -i AAAAB3NzaC1yc2EAAAADAQABAAABAQ a@b").unwrap().unwrap().ignored_key);
        assert!(parse_ssh_command("-----BEGIN OPENSSH PRIVATE KEY-----abc").is_err());
    }
}
