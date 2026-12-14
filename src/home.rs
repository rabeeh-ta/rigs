//! The workspace pages: All Servers, SSH Setup, Alert Channels, Settings.

use crate::model::{self, HomePage, Route};
use crate::store::Server;
use crate::theme::{MONO, Theme, alpha};
use crate::ui::{self, Tone};
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_base::input::{InputEvent, InputState};
use gpui_base::{h_flex, v_flex};

#[cfg(debug_assertions)]
impl Home {
    /// Debug builds only: `RIGS_START=page[+action]` opens a page or dialog
    /// at launch, for screenshots without clicking.
    pub fn debug_start(&mut self, spec: &str, window: &mut Window, cx: &mut Context<Self>) {
        let (page, action) = spec.split_once('+').unwrap_or((spec, ""));
        let route = match page {
            "scripts" => HomePage::Scripts,
            "forwards" => HomePage::Forwards,
            "access" => HomePage::Access,
            "channels" => HomePage::Channels,
            "mods" => HomePage::Mods,
            p if p.starts_with("mod:") => match crate::mods::registry(cx).read(cx).by_name(&p[4..]) {
                Some(m) => HomePage::Mod(m.id),
                None => HomePage::Mods,
            },
            _ => HomePage::Servers,
        };
        crate::model::go(cx, crate::model::Route::Home(route));
        match (page, action) {
            ("scripts", "new") => self.scripts.update(cx, |p, cx| p.open_editor(None, window, cx)),
            ("scripts", a) if a.starts_with("run:") => {
                if let Some(s) = crate::scripts::all().into_iter().find(|s| s.id == a[4..]) {
                    crate::scripts::open_run(window, cx, s, None);
                }
            }
            ("forwards", "new") => self.forwards.update(cx, |p, cx| p.open_editor(None, window, cx)),
            ("forwards", "edit") => {
                let f = crate::forwards::manager(cx).read(cx).forwards.first().cloned();
                self.forwards.update(cx, |p, cx| p.open_editor(f, window, cx));
            }
            ("access", "scan") => self.access.update(cx, |p, cx| p.scan_all(cx)),
            ("access", "add") => self.access.update(cx, |p, cx| p.open_add(None, window, cx)),
            ("mods", "new") => self.mods.update(cx, |p, cx| p.open_new(window, cx)),
            ("mods", "git") => self.mods.update(cx, |p, cx| p.open_git(window, cx)),
            _ => {}
        }
    }
}

pub struct Home {
    search: Entity<InputState>,
    channels: Entity<crate::channels::ChannelsPage>,
    scripts: Entity<crate::scripts::ScriptsPage>,
    forwards: Entity<crate::forwards::ForwardsPage>,
    access: Entity<crate::access::AccessPage>,
    mods: Entity<crate::mods_page::ModsPage>,
    /// Workspace mod pages, by mod id, with the reload generation they were made at.
    mod_pages: std::collections::HashMap<u32, (u64, Entity<crate::mods::ModPage>)>,
    keys: Vec<LocalKey>,
    ssh_version: Option<String>,
    setup_step: usize,
    _subs: Vec<Subscription>,
}

#[derive(Clone)]
struct LocalKey {
    name: String,
    kind: String,
    bits: String,
    public: String,
}

impl Home {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = ui::input(window, cx, "Search servers, IPs, users…", "");
        let sub = cx.subscribe(&search, |_, _, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Change) {
                cx.notify();
            }
        });
        let model = model::model(cx);
        let obs = cx.observe(&model, |_, _, cx| cx.notify());
        let upd = cx.observe(&crate::updater::updater(cx), |_, _, cx| cx.notify());
        let channels = cx.new(|cx| crate::channels::ChannelsPage::new(window, cx));
        let scripts = cx.new(|cx| crate::scripts::ScriptsPage::new(window, cx));
        let forwards = cx.new(|cx| crate::forwards::ForwardsPage::new(window, cx));
        let access = cx.new(|cx| crate::access::AccessPage::new(window, cx));
        let mods = cx.new(|cx| crate::mods_page::ModsPage::new(window, cx));
        let mods_obs = cx.observe(&crate::mods::registry(cx), |_, _, cx| cx.notify());
        let mut h = Home { search, channels, scripts, forwards, access, mods, mod_pages: Default::default(), keys: vec![], ssh_version: None, setup_step: 0, _subs: vec![sub, obs, upd, mods_obs] };
        h.scan_local(cx);
        h
    }

    fn scan_local(&mut self, cx: &mut Context<Self>) {
        crate::remote::run(
            cx,
            || {
                let version = std::process::Command::new("ssh").arg("-V").output().ok().map(|o| String::from_utf8_lossy(&o.stderr).trim().to_owned());
                let mut keys = vec![];
                if let Some(dir) = dirs::home_dir().map(|h| h.join(".ssh")) {
                    if let Ok(rd) = std::fs::read_dir(&dir) {
                        let mut paths: Vec<_> = rd.filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "pub")).collect();
                        paths.sort();
                        for p in paths {
                            let public = std::fs::read_to_string(&p).unwrap_or_default().trim().to_owned();
                            let fp = std::process::Command::new("ssh-keygen").arg("-lf").arg(&p).output().ok().map(|o| String::from_utf8_lossy(&o.stdout).to_string()).unwrap_or_default();
                            let bits = fp.split_whitespace().next().unwrap_or("").to_owned();
                            let kind = fp.rsplit('(').next().unwrap_or("").trim_end_matches([')', '\n']).to_owned();
                            keys.push(LocalKey { name: p.file_stem().unwrap_or_default().to_string_lossy().into(), kind, bits, public });
                        }
                    }
                }
                (version, keys)
            },
            |h: &mut Home, (v, keys), _| {
                h.ssh_version = v;
                h.keys = keys;
            },
        )
        .detach();
    }

    fn generate_key(&mut self, kind: &'static str, cx: &mut Context<Self>) {
        let Some(dir) = dirs::home_dir().map(|h| h.join(".ssh")) else { return };
        let base = if kind == "ed25519" { "id_ed25519" } else { "id_rsa" };
        let mut path = dir.join(base);
        let mut n = 1;
        while path.exists() {
            path = dir.join(format!("{base}_{n}"));
            n += 1;
        }
        let host = std::process::Command::new("hostname").output().ok().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned()).unwrap_or_default();
        let user = std::env::var("USER").unwrap_or_default();
        let p2 = path.clone();
        crate::remote::run(
            cx,
            move || {
                let _ = std::fs::create_dir_all(p2.parent().unwrap());
                let mut c = std::process::Command::new("ssh-keygen");
                c.args(["-t", kind, "-N", "", "-C", &format!("{user}@{host}"), "-f"]).arg(&p2);
                if kind == "rsa" {
                    c.args(["-b", "4096"]);
                }
                c.output()
            },
            move |h: &mut Home, out, cx| match out {
                Ok(o) if o.status.success() => {
                    crate::overlay::ok(cx, format!("Created {}", path.display()));
                    h.scan_local(cx);
                }
                Ok(o) => crate::overlay::err(cx, String::from_utf8_lossy(&o.stderr).to_string()),
                Err(e) => crate::overlay::err(cx, e.to_string()),
            },
        )
        .detach();
    }

    fn render_servers(&mut self, t: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let m = model::model(cx).read(cx);
        let settings = m.settings.clone();
        let q = ui::value(&self.search, cx).to_lowercase();
        let mut servers: Vec<Server> = m
            .servers
            .iter()
            .filter(|s| q.is_empty() || s.name.to_lowercase().contains(&q) || s.host.to_lowercase().contains(&q) || s.user.to_lowercase().contains(&q) || s.kind.as_deref().unwrap_or("").contains(&q))
            .cloned()
            .collect();
        match settings.server_sort.as_str() {
            "newest" => servers.sort_by_key(|s| -s.created_at),
            "last" => servers.sort_by_key(|s| -s.last_connected.unwrap_or(0)),
            _ => servers.sort_by_key(|s| s.name.to_lowercase()),
        }
        let live: std::collections::HashMap<uuid::Uuid, Hsla> = m.workspaces.iter().map(|(id, w)| (*id, w.read(cx).status_color(t))).collect();
        let total = m.servers.len();
        let view = settings.server_view.clone();

        let toolbar = h_flex()
            .gap(px(8.))
            .items_center()
            .child(div().w(px(260.)).child(ui::text_field(t, "server-search", &self.search)))
            .child(ui::segmented(t, "sort", &[("name".to_string(), "Name"), ("last".into(), "Recent"), ("newest".into(), "Newest")], &settings.server_sort, |v, _, cx| {
                model::update_settings(cx, |s| s.server_sort = v)
            }))
            .child(ui::segmented(t, "view", &[("cards".to_string(), "Cards"), ("table".into(), "Table")], &view, |v, _, cx| model::update_settings(cx, |s| s.server_view = v)))
            .child(ui::primary("new-conn", "New connection").icon("plus").on_click(|_, window, cx| crate::connection::open(window, cx, None)).render(t));

        let body: AnyElement = if total == 0 {
            ui::empty_state(
                t,
                "server",
                "Welcome to Rigs",
                "Add a server to watch its CPU, memory and disk, browse its files and logs, and manage Docker, PM2 and updates. Your keys and passwords stay on this Mac.",
                vec![
                    ui::primary("first", "Add your first server").icon("plus").on_click(|_, window, cx| crate::connection::open(window, cx, None)).render(t).into_any_element(),
                    ui::button("import-cfg", "Import from ~/.ssh/config").icon("file-code").on_click(|_, window, cx| crate::connection::open(window, cx, None)).render(t).into_any_element(),
                ],
            )
            .into_any_element()
        } else if servers.is_empty() {
            ui::empty_state(t, "search", format!("No results for “{q}”"), "Try a different name, IP, or tag.", vec![]).into_any_element()
        } else if view == "table" {
            let rows: Vec<AnyElement> = std::iter::once(
                h_flex()
                    .px(px(14.))
                    .py(px(8.))
                    .gap(px(12.))
                    .child(div().w(px(220.)).child(ui::th(t, "SERVER")))
                    .child(div().flex_1().child(ui::th(t, "CONNECTION")))
                    .child(div().w(px(110.)).child(ui::th(t, "TYPE")))
                    .child(div().w(px(110.)).child(ui::th(t, "LAST SEEN")))
                    .child(div().w(px(110.)))
                    .into_any_element(),
            )
            .chain(servers.iter().map(|s| self.server_row(t, s, live.get(&s.id).copied()).into_any_element()))
            .collect();
            ui::card(t, rows).into_any_element()
        } else {
            div().grid().grid_cols(3).gap(px(12.)).children(servers.iter().map(|s| self.server_card(t, s, live.get(&s.id).copied()))).into_any_element()
        };

        v_flex()
            .gap(px(18.))
            .child(ui::page_header(t, "All Servers", Some(format!("{total} server{}", if total == 1 { "" } else { "s" }).into()), vec![crate::updater::button(t, cx)]))
            .child(toolbar)
            .child(body)
            .into_any_element()
    }

    fn actions(t: &Theme, s: &Server) -> Div {
        let (edit, del) = (s.clone(), s.clone());
        h_flex()
            .gap(px(2.))
            .child(ui::icon_button(t, SharedString::from(format!("edit-{}", s.id)), "pencil", "Edit", move |_, window, cx| crate::connection::open(window, cx, Some(edit.clone()))))
            .child(ui::icon_button(t, SharedString::from(format!("del-{}", s.id)), "trash-2", "Delete", move |_, window, cx| confirm_delete(window, cx, del.clone())))
    }

    fn server_card(&self, t: &Theme, s: &Server, live: Option<Hsla>) -> impl IntoElement {
        let id = s.id;
        let (border, hover) = (t.subtle_border, t.border);
        v_flex()
            .id(SharedString::from(format!("card-{id}")))
            .min_w_0()
            .rounded(px(10.))
            .border_1()
            .border_color(border)
            .bg(t.card)
            .hover(move |st| st.border_color(hover))
            .cursor_pointer()
            .on_click(move |e, window, cx| {
                if e.click_count() >= 2 {
                    model::open_server(window, cx, id, None)
                }
            })
            .child(
                h_flex()
                    .px(px(14.))
                    .pt(px(14.))
                    .gap(px(10.))
                    .items_start()
                    .child(ui::avatar(t, &s.name, 28.))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap(px(3.))
                            .child(
                                h_flex()
                                    .gap(px(6.))
                                    .items_center()
                                    .child(div().truncate().text_size(px(14.)).font_weight(FontWeight::SEMIBOLD).text_color(t.foreground).child(s.name.clone()))
                                    .when_some(s.kind.clone(), |d, k| d.child(kind_pill(t, &k)))
                                    .when_some(live, |d, c| d.child(ui::dot(c, 6.))),
                            )
                            .child({
                                // One line, so a long host name can't make this card taller than the rest.
                                let addr = format!("{}{}", s.address(), if s.port != 22 { format!(":{}", s.port) } else { String::new() });
                                let tip = addr.clone();
                                div()
                                    .id(SharedString::from(format!("addr-{id}")))
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(12.))
                                    .font_family(MONO)
                                    .text_color(t.muted)
                                    .tooltip(move |_, cx| cx.new(|_| ui::Tip(tip.clone().into())).into())
                                    .child(addr)
                            }),
                    )
                    .child(
                        ui::primary(SharedString::from(format!("connect-{id}")), if live.is_some() { "Open" } else { "Connect" })
                            .icon("play")
                            .small()
                            .on_click(move |_, window, cx| model::open_server(window, cx, id, None))
                            .render(t),
                    ),
            )
            .child(
                h_flex()
                    .px(px(14.))
                    .pt(px(10.))
                    .pb(px(10.))
                    .gap(px(6.))
                    .items_center()
                    .child(ui::icon(if matches!(s.auth, crate::store::Auth::Password) { "lock" } else { "key-round" }, 12., t.dim))
                    .child(div().text_size(px(11.5)).text_color(t.dim).child(s.auth_label())),
            )
            .child(
                h_flex()
                    .mt_auto()
                    .px(px(14.))
                    .py(px(8.))
                    .border_t_1()
                    .border_color(t.subtle_border)
                    .justify_between()
                    .items_center()
                    .child(div().text_size(px(11.5)).text_color(t.dim).child(match s.last_connected {
                        Some(ts) => format!("Last connected {}", ui::ago(ts)),
                        None => "Never connected".into(),
                    }))
                    .child(Self::actions(t, s)),
            )
    }

    fn server_row(&self, t: &Theme, s: &Server, live: Option<Hsla>) -> impl IntoElement {
        let id = s.id;
        let hover = t.row_hover;
        h_flex()
            .id(SharedString::from(format!("row-{id}")))
            .px(px(14.))
            .py(px(9.))
            .gap(px(12.))
            .items_center()
            .hover(move |st| st.bg(hover))
            .on_click(move |e, window, cx| {
                if e.click_count() >= 2 {
                    model::open_server(window, cx, id, None)
                }
            })
            .child(
                h_flex()
                    .w(px(220.))
                    .gap(px(8.))
                    .items_center()
                    .child(ui::avatar(t, &s.name, 18.))
                    .child(div().truncate().text_size(px(13.)).font_weight(FontWeight::MEDIUM).child(s.name.clone()))
                    .when_some(live, |d, c| d.child(ui::dot(c, 6.))),
            )
            .child(div().flex_1().text_size(px(12.)).font_family(MONO).text_color(t.muted).child(format!("{}:{}", s.address(), s.port)))
            .child(div().w(px(110.)).flex().child(s.kind.clone().map(|k| kind_pill(t, &k).into_any_element()).unwrap_or_else(|| div().text_size(px(12.)).text_color(t.dim).child("—").into_any_element())))
            .child(div().w(px(110.)).text_size(px(12.)).text_color(t.dim).child(s.last_connected.map(ui::ago).unwrap_or_else(|| "Never".into())))
            .child(
                h_flex()
                    .w(px(110.))
                    .justify_end()
                    .gap(px(2.))
                    .child(ui::icon_button(t, SharedString::from(format!("rc-{id}")), "play", "Connect", move |_, window, cx| model::open_server(window, cx, id, None)))
                    .child(Self::actions(t, s)),
            )
    }

    fn render_ssh_setup(&mut self, t: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let step = self.setup_step;
        let steps = ["SSH installation", "SSH keys", "Server setup"];
        let stepper = h_flex().gap(px(8.)).items_center().children(steps.iter().enumerate().map(|(i, label)| {
            let done = i < step;
            let cur = i == step;
            h_flex()
                .id(("step", i))
                .gap(px(8.))
                .items_center()
                .cursor_pointer()
                .on_click(cx.listener(move |h, _, _, cx| {
                    h.setup_step = i;
                    cx.notify();
                }))
                .child(
                    div()
                        .size(px(22.))
                        .rounded_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .border_1()
                        .border_color(if cur || done { t.accent } else { t.border })
                        .bg(if done { alpha(t.accent, 0.15) } else { t.control })
                        .child(if done { ui::icon("check", 12., t.accent).into_any_element() } else { div().text_size(px(11.)).text_color(if cur { t.foreground } else { t.dim }).child((i + 1).to_string()).into_any_element() }),
                )
                .child(div().text_size(px(12.5)).font_weight(FontWeight::MEDIUM).text_color(if cur { t.foreground } else { t.muted }).child(label.to_string()))
                .when(i < 2, |d| d.child(div().w(px(48.)).h(px(1.)).bg(t.border)))
        }));

        let body: AnyElement = match step {
            0 => v_flex()
                .gap(px(16.))
                .child(match &self.ssh_version {
                    Some(v) => ui::notice(t, Tone::Success, "circle-check", format!("OpenSSH is installed: {v}. You're ready to continue."), None),
                    None => ui::notice(t, Tone::Warn, "triangle-alert", "Could not find the ssh command on this Mac.", None),
                })
                .child(ui::group(
                    t,
                    "Not installed? Install it for your OS",
                    vec![
                        ui::row(t, "macOS", Some("Pre-installed. If missing:".into()), Some(ui::code(t, "brew install openssh").into_any_element())).into_any_element(),
                        ui::row(t, "Ubuntu / Debian", Some("Client and server:".into()), Some(ui::code(t, "sudo apt install openssh-client openssh-server").into_any_element())).into_any_element(),
                    ],
                    Some("Verify your version any time with `ssh -V` in a terminal."),
                ))
                .into_any_element(),
            1 => {
                let keys: Vec<AnyElement> = if self.keys.is_empty() {
                    vec![div().p(px(14.)).text_size(px(12.5)).text_color(t.muted).child("No public keys in ~/.ssh yet. Generate one below.").into_any_element()]
                } else {
                    self.keys
                        .iter()
                        .enumerate()
                        .map(|(i, k)| {
                            v_flex()
                                .px(px(14.))
                                .py(px(12.))
                                .gap(px(8.))
                                .child(
                                    h_flex()
                                        .gap(px(8.))
                                        .items_center()
                                        .child(ui::icon("key-round", 13., t.dim))
                                        .child(div().text_size(px(13.)).font_weight(FontWeight::SEMIBOLD).font_family(MONO).child(k.name.clone()))
                                        .child(ui::pill(t, format!("{} {} bits", k.kind, k.bits), Tone::Success)),
                                )
                                .child(ui::code_block(t, ("pub", i), k.public.clone()))
                                .into_any_element()
                        })
                        .collect()
                };
                v_flex()
                    .gap(px(18.))
                    .child(ui::group(t, format!("Your SSH keys · {} found in ~/.ssh", self.keys.len()), keys, Some("You'll add one of these to your servers in the next step.")))
                    .child(ui::group(
                        t,
                        "Generate another key",
                        vec![ui::row(
                            t,
                            "New key pair",
                            Some("Ed25519 is recommended: smaller and more secure than RSA. Created without a passphrase in ~/.ssh.".into()),
                            Some(
                                h_flex()
                                    .gap(px(8.))
                                    .child(ui::primary("gen-ed", "Generate Ed25519").on_click(cx.listener(|h, _, _, cx| h.generate_key("ed25519", cx))).render(t))
                                    .child(ui::button("gen-rsa", "Generate RSA").on_click(cx.listener(|h, _, _, cx| h.generate_key("rsa", cx))).render(t))
                                    .into_any_element(),
                            ),
                        )
                        .into_any_element()],
                        None,
                    ))
                    .into_any_element()
            }
            _ => {
                let pk = self.keys.first().map(|k| format!("~/.ssh/{}.pub", k.name)).unwrap_or_else(|| "~/.ssh/id_ed25519.pub".into());
                v_flex()
                    .gap(px(18.))
                    .child(ui::group(
                        t,
                        "Method 1 · Recommended",
                        vec![v_flex().p(px(14.)).gap(px(8.)).child(div().text_size(px(12.5)).text_color(t.muted).child("Use ssh-copy-id to install your public key on the server:")).child(ui::code_block(t, "m1", format!("ssh-copy-id -i {pk} username@server-ip"))).into_any_element()],
                        None,
                    ))
                    .child(ui::group(
                        t,
                        "Method 2 · Manual",
                        vec![v_flex()
                            .p(px(14.))
                            .gap(px(8.))
                            .child(div().text_size(px(12.5)).text_color(t.muted).child("Log in with a password, then append your key to authorized_keys:"))
                            .child(ui::code_block(t, "m2", "mkdir -p ~/.ssh && chmod 700 ~/.ssh && echo \"<your public key>\" >> ~/.ssh/authorized_keys && chmod 600 ~/.ssh/authorized_keys"))
                            .into_any_element()],
                        Some("Then add the server in Rigs with New connection, using the matching private key."),
                    ))
                    .into_any_element()
            }
        };
        v_flex()
            .gap(px(20.))
            .child(ui::page_header(t, "SSH Setup", Some("Get your Mac ready to connect: install SSH, pick a key, add it to your servers.".into()), vec![]))
            .child(stepper)
            .child(body)
            .child(
                h_flex()
                    .justify_between()
                    .child(ui::button("prev", "Previous").disabled(step == 0).on_click(cx.listener(|h, _, _, cx| {
                        h.setup_step = h.setup_step.saturating_sub(1);
                        cx.notify();
                    })).render(t))
                    .child(ui::primary("next", "Next").disabled(step == 2).on_click(cx.listener(|h, _, _, cx| {
                        h.setup_step = (h.setup_step + 1).min(2);
                        cx.notify();
                    })).render(t)),
            )
            .into_any_element()
    }

    fn render_settings(&mut self, t: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let s = model::settings(cx);
        let palettes: Vec<(String, &str)> = crate::theme::THEMES.iter().map(|(n, l)| (n.to_string(), *l)).collect();
        let current = crate::theme::canonical(&s.palette).to_owned();
        let toggle = |id: &'static str, on: bool, f: fn(&mut crate::store::Settings)| ui::toggle(t, id, on, move |_, _, cx| model::update_settings(cx, f)).into_any_element();
        v_flex()
            .gap(px(22.))
            .max_w(px(720.))
            .child(ui::page_header(t, "Settings", None, vec![]))
            .child(ui::group(
                t,
                "Look",
                vec![ui::row(
                    t,
                    "Theme",
                    Some("Dark and Light are graphite and paper; Dracula follows the official Dracula spec.".into()),
                    Some(
                        ui::segmented(t, "palette", &palettes, &current, |v, window, cx| {
                            crate::theme::install(cx, &v);
                            model::update_settings(cx, |s| s.palette = v);
                            window.refresh();
                        })
                        .into_any_element(),
                    ),
                )
                .into_any_element()],
                None,
            ))
            .child(ui::group(
                t,
                "Terminal",
                vec![
                    ui::row(
                        t,
                        "Font size",
                        Some("JetBrains Mono".into()),
                        Some(
                            ui::segmented(t, "font", &[(12, "12"), (13, "13"), (14, "14"), (15, "15"), (16, "16")], &(s.terminal_font_size as i32), |v, _, cx| {
                                model::update_settings(cx, |s| s.terminal_font_size = v as f32)
                            })
                            .into_any_element(),
                        ),
                    )
                    .into_any_element(),
                    ui::row(t, "Blinking cursor", None, Some(toggle("blink", s.terminal_cursor_blink, |s| s.terminal_cursor_blink = !s.terminal_cursor_blink))).into_any_element(),
                    ui::row(t, "Copy on select", Some("Selected text goes to the clipboard.".into()), Some(toggle("cos", s.copy_on_select, |s| s.copy_on_select = !s.copy_on_select))).into_any_element(),
                ],
                None,
            ))
            .child(ui::group(
                t,
                "Monitoring",
                vec![
                    ui::row(
                        t,
                        "Live metrics refresh",
                        Some("How often Overview reads CPU, memory and disk.".into()),
                        Some(ui::segmented(t, "mi", &[(3u64, "3s"), (5, "5s"), (10, "10s"), (30, "30s")], &s.metrics_interval, |v, _, cx| model::update_settings(cx, |s| s.metrics_interval = v)).into_any_element()),
                    )
                    .into_any_element(),
                    ui::row(
                        t,
                        "Connection health check",
                        Some("Latency ping and dropped-connection detection.".into()),
                        Some(ui::segmented(t, "hi", &[(10u64, "10s"), (15, "15s"), (30, "30s"), (60, "60s")], &s.health_interval, |v, _, cx| model::update_settings(cx, |s| s.health_interval = v)).into_any_element()),
                    )
                    .into_any_element(),
                ],
                None,
            ))
            .child(ui::group(
                t,
                "Safety",
                vec![
                    ui::row(t, "Confirm destructive actions", Some("Ask before deleting, killing or stopping things.".into()), Some(toggle("conf", s.confirm_destructive, |s| s.confirm_destructive = !s.confirm_destructive))).into_any_element(),
                    ui::row(t, "Notifications", Some("macOS notifications for alerts and finished jobs.".into()), Some(toggle("notif", s.notifications, |s| s.notifications = !s.notifications))).into_any_element(),
                ],
                None,
            ))
            .child(ui::group(
                t,
                "Data",
                vec![ui::row(
                    t,
                    "Rigs folder",
                    Some(crate::store::dir().display().to_string().into()),
                    Some(ui::button("reveal", "Show in Finder").on_click(|_, _, cx| cx.reveal_path(&crate::store::dir().join("servers.json"))).render(t).into_any_element()),
                )
                .into_any_element()],
                Some("Servers and settings are JSON files here. Passwords and passphrases are in your login Keychain under “dev.rigs.app”."),
            ))
            .into_any_element()
    }
}

fn kind_pill(t: &Theme, k: &str) -> Div {
    let tone = match k.to_lowercase().as_str() {
        "production" | "prod" => Tone::Success,
        "staging" => Tone::Warn,
        "development" | "dev" => Tone::Muted,
        _ => Tone::Accent,
    };
    let mut label = k.to_string();
    if let Some(f) = label.get_mut(0..1) {
        f.make_ascii_uppercase();
    }
    ui::pill(t, label, tone)
}

pub fn confirm_delete(_window: &mut Window, cx: &mut App, s: Server) {
    let id = s.id;
    crate::overlay::confirm(cx, format!("Delete {}?", s.name), "This removes the server and its saved secrets from Rigs. Nothing on the server changes.", Some(s.address()), "Delete", true, move |_, cx| {
        model::delete_server(cx, id);
        crate::overlay::ok(cx, "Server deleted");
    });
}

impl Render for Home {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        let page = match model::model(cx).read(cx).route {
            Route::Home(p) => p,
            _ => HomePage::Servers,
        };
        match page {
            HomePage::Channels => return div().size_full().child(self.channels.clone()).into_any_element(),
            HomePage::Scripts => return div().size_full().child(self.scripts.clone()).into_any_element(),
            HomePage::Forwards => return div().size_full().child(self.forwards.clone()).into_any_element(),
            HomePage::Access => return div().size_full().child(self.access.clone()).into_any_element(),
            HomePage::Mods => return div().size_full().child(self.mods.clone()).into_any_element(),
            HomePage::Mod(id) => {
                let reg = crate::mods::registry(cx);
                let (name, generation) = {
                    let r = reg.read(cx);
                    (r.workspace_mods().find(|m| m.id == id).map(|m| m.name.clone()), r.generation(id))
                };
                let Some(name) = name else {
                    self.mod_pages.remove(&id);
                    return div().size_full().child(self.mods.clone()).into_any_element();
                };
                let page = match self.mod_pages.get(&id) {
                    Some((g, p)) if *g == generation => p.clone(),
                    _ => {
                        let p = crate::mods::workspace_page(name, window, cx);
                        self.mod_pages.insert(id, (generation, p.clone()));
                        p
                    }
                };
                return div().size_full().child(page).into_any_element();
            }
            _ => {}
        }
        let body = match page {
            HomePage::Servers => self.render_servers(&t, cx),
            HomePage::SshSetup => self.render_ssh_setup(&t, cx),
            HomePage::Settings => self.render_settings(&t, cx),
            HomePage::Channels | HomePage::Scripts | HomePage::Forwards | HomePage::Access | HomePage::Mods | HomePage::Mod(_) => unreachable!(),
        };
        div().id("home-scroll").size_full().overflow_y_scroll().child(div().px(px(28.)).py(px(24.)).child(body)).into_any_element()
    }
}
