//! Alert Channels: where alerts go. Slack and Discord incoming webhooks,
//! Telegram bots and generic webhooks. Non-secret settings live in
//! channels.json; webhook URLs, bot tokens and header values live in the
//! Keychain (`channel id:secret`). Delivery happens from this Mac with the
//! system curl, so no new crates and no secrets on any server.

use crate::sections::alerts::engine::{self, Hub};
use crate::store::Channel;
use crate::theme::{MONO, Theme, alpha};
use crate::ui::{self, Tone};
use crate::overlay;
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_base::input::{InputEvent, InputState};
use gpui_base::{h_flex, v_flex};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use std::io::Write;
use std::process::{Command, Stdio};
use uuid::Uuid;

// ---------------------------------------------------------------- kinds

pub const KINDS: [&str; 4] = ["slack", "discord", "telegram", "webhook"];

pub fn kind_label(kind: &str) -> &'static str {
    match kind {
        "slack" => "Slack",
        "discord" => "Discord",
        "telegram" => "Telegram",
        "webhook" => "Webhook",
        _ => "Unknown",
    }
}

pub fn kind_icon(kind: &str) -> &'static str {
    match kind {
        "slack" => "hash",
        "discord" => "message-square",
        "telegram" => "send",
        "webhook" => "webhook",
        _ => "bell",
    }
}

pub fn kind_color(t: &Theme, kind: &str) -> Hsla {
    match kind {
        "slack" => t.ansi[5],
        "discord" => t.ansi[4],
        "telegram" => t.ansi[6],
        "webhook" => t.success,
        _ => t.dim,
    }
}

fn name_placeholder(kind: &str) -> &'static str {
    match kind {
        "slack" => "#ops-alerts",
        "discord" => "#alerts on the team server",
        "telegram" => "Infra war room",
        _ => "PagerDuty Events v2",
    }
}

/// The short "where it goes" line.
pub fn target(ch: &Channel) -> String {
    let f = |k: &str| ch.fields.get(k).cloned().unwrap_or_default();
    match ch.kind.as_str() {
        "slack" => "Incoming webhook".into(),
        "discord" => "Discord webhook".into(),
        "telegram" => {
            if !f("chat_label").is_empty() {
                format!("{} ({})", f("chat_label"), f("chat_id"))
            } else {
                format!("chat {}", if f("chat_id").is_empty() { "…".into() } else { f("chat_id") })
            }
        }
        "webhook" => format!("{} {}", if f("method").is_empty() { "POST".into() } else { f("method") }, if f("host").is_empty() { "…".into() } else { f("host") }),
        _ => String::new(),
    }
}

// ---------------------------------------------------------------- secrets

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Secret {
    pub url: String,
    pub token: String,
    pub headers: Vec<(String, String)>,
}

pub fn load_secret(id: Uuid) -> Secret {
    crate::keychain::get(&id.to_string(), "secret").and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

pub fn save_secret(id: Uuid, s: &Secret) -> anyhow::Result<()> {
    crate::keychain::set(&id.to_string(), "secret", &serde_json::to_string(s)?)
}

// ---------------------------------------------------------------- delivery

/// One alert message, built by the alert engine.
#[derive(Clone)]
pub struct Message {
    pub title: String,
    /// Alert / Still a problem / Recovered / Test …
    pub status: String,
    pub alert: String,
    pub summary: String,
    pub details: String,
    pub server: String,
    pub server_ip: String,
    pub time: String,
    /// #rrggbb
    pub color: String,
}

impl Message {
    pub fn test(channel_name: &str) -> Message {
        Message {
            title: "Test alert from Rigs".into(),
            status: "Test".into(),
            alert: format!("Channel test · {channel_name}"),
            summary: "This is a test delivery. The channel is connected correctly.".into(),
            details: String::new(),
            server: "Rigs on this Mac".into(),
            server_ip: "127.0.0.1".into(),
            time: jiff::Timestamp::now().to_string(),
            color: "#3b82f6".into(),
        }
    }
}

fn curl_q(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n").replace('\r', "\\r").replace('\t', "\\t"))
}

/// A blocking HTTP request through the system curl. The config (URL,
/// headers, body) goes over stdin so secrets never appear in `ps`.
pub fn http(method: &str, url: &str, headers: &[(String, String)], body: Option<&str>, timeout: u32) -> Result<(u16, String), String> {
    let mut cfg = format!("url = {}\nrequest = {}\nsilent\nshow-error\nmax-time = {timeout}\nwrite-out = \"\\n%{{http_code}}\"\n", curl_q(url), curl_q(method));
    for (k, v) in headers {
        cfg.push_str(&format!("header = {}\n", curl_q(&format!("{k}: {v}"))));
    }
    if let Some(b) = body {
        cfg.push_str(&format!("data-raw = {}\n", curl_q(b)));
    }
    let mut child = Command::new("/usr/bin/curl").args(["-K", "-"]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| format!("could not start curl: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(cfg.as_bytes());
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    if !out.status.success() {
        let e = String::from_utf8_lossy(&out.stderr).trim().trim_start_matches("curl: ").to_owned();
        return Err(if e.is_empty() { format!("curl exited with {}", out.status) } else { e });
    }
    let (body, code) = stdout.rsplit_once('\n').unwrap_or(("", &stdout));
    let code: u16 = code.trim().parse().map_err(|_| "no HTTP status in the reply".to_owned())?;
    Ok((code, body.to_owned()))
}

fn urlencode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn json_esc(s: &str) -> String {
    let q = serde_json::to_string(s).unwrap_or_default();
    q[1..q.len() - 1].to_owned()
}

fn html_esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn cut(s: &str, max: usize) -> String {
    if s.chars().count() <= max { s.to_owned() } else { s.chars().take(max).collect::<String>() + "…" }
}

fn mentions(ch: &Channel) -> Vec<String> {
    ch.fields.get("mentions").map(|m| m.split([',', ' ']).map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()).collect()).unwrap_or_default()
}

pub const BODY_TOKENS: [(&str, &str); 7] = [
    ("{{alert}}", "alert name"),
    ("{{status}}", "Alert / Recovered / Test"),
    ("{{summary}}", "what was found"),
    ("{{details}}", "top processes, log lines"),
    ("{{server}}", "server name"),
    ("{{serverIp}}", "server address"),
    ("{{time}}", "ISO timestamp"),
];

pub const DEFAULT_BODY: &str = r#"{"text": "{{alert}}: {{status}} on {{server}}", "alert": "{{alert}}", "status": "{{status}}", "summary": "{{summary}}", "details": "{{details}}", "server": "{{server}}", "serverIp": "{{serverIp}}", "time": "{{time}}"}"#;

/// Builds and sends one message. Returns the HTTP status.
pub fn send_with(ch: &Channel, secret: &Secret, m: &Message) -> Result<u16, String> {
    let ment = mentions(ch);
    let block = if m.details.is_empty() { m.summary.clone() } else { format!("{}\n{}", m.summary, m.details) };
    match ch.kind.as_str() {
        "slack" => {
            let text = ment
                .iter()
                .map(|x| match x.to_lowercase().as_str() {
                    "@here" => "<!here>".to_owned(),
                    "@channel" => "<!channel>".to_owned(),
                    "@everyone" => "<!everyone>".to_owned(),
                    _ => x.clone(),
                })
                .collect::<Vec<_>>()
                .join(" ");
            let body = json!({
                "text": if text.is_empty() { m.title.clone() } else { text },
                "attachments": [{
                    "color": m.color,
                    "text": format!("*{}*\n\n*Alert:* {}\n*Status:* {}\n*Server:* {} ({})\n\n```{}```", m.title, m.alert, m.status, m.server, m.server_ip, cut(&block, 2800)),
                    "footer": "Rigs",
                    "ts": crate::store::now(),
                }]
            });
            http("POST", secret.url.trim(), &[("Content-Type".into(), "application/json".into())], Some(&body.to_string()), 15).map(|r| r.0)
        }
        "discord" => {
            let color = i64::from_str_radix(m.color.trim_start_matches('#'), 16).unwrap_or(0x3b82f6);
            let body = json!({
                "content": if ment.is_empty() { serde_json::Value::Null } else { json!(ment.join(" ")) },
                "embeds": [{
                    "title": cut(&m.title, 250),
                    "description": format!("**Status:** {}\n**Server:** {} ({})\n```\n{}\n```", m.status, m.server, m.server_ip, cut(&block, 3500)),
                    "color": color,
                    "footer": {"text": "Rigs"},
                    "timestamp": m.time,
                }],
                "allowed_mentions": {"parse": ["everyone", "roles", "users"]},
            });
            http("POST", secret.url.trim(), &[("Content-Type".into(), "application/json".into())], Some(&body.to_string()), 15).map(|r| r.0)
        }
        "telegram" => {
            let chat = ch.fields.get("chat_id").cloned().unwrap_or_default();
            let prefix = if ment.is_empty() { String::new() } else { format!("{} ", html_esc(&ment.join(" "))) };
            let text = format!("{prefix}<b>{}</b>\n\n<b>Status:</b> {}\n<b>Server:</b> {} ({})\n\n<pre>{}</pre>", html_esc(&m.title), html_esc(&m.status), html_esc(&m.server), html_esc(&m.server_ip), html_esc(&cut(&block, 3300)));
            let body = json!({"chat_id": chat, "parse_mode": "HTML", "text": text, "disable_web_page_preview": true});
            let url = format!("https://api.telegram.org/bot{}/sendMessage", secret.token.trim());
            http("POST", &url, &[("Content-Type".into(), "application/json".into())], Some(&body.to_string()), 15).map(|r| r.0)
        }
        "webhook" => {
            let method = ch.fields.get("method").cloned().filter(|m| m == "GET").unwrap_or_else(|| "POST".into());
            let mut headers: Vec<(String, String)> = vec![("X-Rigs-Status".into(), m.status.clone()), ("X-Rigs-Alert".into(), cut(&m.alert, 200)), ("X-Rigs-Server-Ip".into(), m.server_ip.clone())];
            headers.extend(secret.headers.iter().filter(|(k, _)| !k.trim().is_empty()).cloned());
            if method == "GET" {
                let q = [("alert", &m.alert), ("status", &m.status), ("summary", &m.summary), ("server", &m.server), ("serverIp", &m.server_ip), ("time", &m.time)]
                    .iter()
                    .map(|(k, v)| format!("{k}={}", urlencode(v)))
                    .collect::<Vec<_>>()
                    .join("&");
                let url = secret.url.trim();
                let full = format!("{url}{}{q}", if url.contains('?') { "&" } else { "?" });
                http("GET", &full, &headers, None, 15).map(|r| r.0)
            } else {
                if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("content-type")) {
                    headers.push(("Content-Type".into(), "application/json".into()));
                }
                let tpl = ch.fields.get("body").cloned().filter(|b| !b.trim().is_empty()).unwrap_or_else(|| DEFAULT_BODY.to_owned());
                let body = tpl
                    .replace("{{alert}}", &json_esc(&m.alert))
                    .replace("{{status}}", &json_esc(&m.status))
                    .replace("{{summary}}", &json_esc(&m.summary))
                    .replace("{{details}}", &json_esc(&m.details))
                    .replace("{{server}}", &json_esc(&m.server))
                    .replace("{{serverIp}}", &json_esc(&m.server_ip))
                    .replace("{{time}}", &json_esc(&m.time));
                http("POST", secret.url.trim(), &headers, Some(&body), 20).map(|r| r.0)
            }
        }
        k => Err(format!("unsupported channel type {k}")),
    }
}

/// Sends `m` to a saved channel (its secret comes from the Keychain). Blocking.
pub fn deliver(ch: &Channel, m: &Message) -> Result<u16, String> {
    let secret = load_secret(ch.id);
    if secret.url.trim().is_empty() && secret.token.trim().is_empty() {
        return Err("its secret is missing from the Keychain; edit and save the channel again".into());
    }
    send_with(ch, &secret, m)
}

/// A macOS notification (Notification Center), through osascript. Blocking.
pub fn notify_mac(title: &str, body: &str) {
    let esc = |s: &str| cut(s, 220).replace('\\', "\\\\").replace('"', "\\\"");
    let script = format!("display notification \"{}\" with title \"Rigs\" subtitle \"{}\"", esc(body), esc(title));
    let _ = Command::new("/usr/bin/osascript").arg("-e").arg(script).stdout(Stdio::null()).stderr(Stdio::null()).status();
}

/// Telegram chats that messaged the bot: (chat id, label), newest first.
pub fn telegram_chats(token: &str) -> Result<Vec<(String, String)>, String> {
    let (_, body) = http("GET", &format!("https://api.telegram.org/bot{}/getUpdates", token.trim()), &[], None, 10)?;
    let v: serde_json::Value = serde_json::from_str(&body).map_err(|_| "Telegram sent an unreadable reply".to_owned())?;
    if v["ok"].as_bool() != Some(true) {
        let code = v["error_code"].as_i64().unwrap_or(0);
        return Err(if code == 401 || code == 404 { "invalid".into() } else { v["description"].as_str().unwrap_or("Telegram refused the request").to_owned() });
    }
    let mut out: Vec<(String, String)> = vec![];
    for u in v["result"].as_array().cloned().unwrap_or_default().iter().rev() {
        let chat = ["message", "edited_message", "channel_post", "my_chat_member"].iter().map(|k| &u[*k]["chat"]).find(|c| c.is_object());
        let Some(c) = chat else { continue };
        let id = match &c["id"] {
            serde_json::Value::Number(n) => n.to_string(),
            _ => continue,
        };
        if out.iter().any(|(i, _)| *i == id) {
            continue;
        }
        let mut label = c["title"].as_str().map(|s| s.to_owned()).unwrap_or_else(|| format!("{} {}", c["first_name"].as_str().unwrap_or(""), c["last_name"].as_str().unwrap_or("")).trim().to_owned());
        if let Some(u) = c["username"].as_str() {
            label = format!("{label} · @{u}");
        }
        out.push((id, label));
    }
    Ok(out)
}

// ---------------------------------------------------------------- validation

pub struct Draft {
    pub kind: String,
    pub name: String,
    pub url: String,
    pub token: String,
    pub chat_id: String,
}

pub fn validate(d: &Draft) -> Result<(), String> {
    if d.name.trim().is_empty() {
        return Err("Give the channel a name.".into());
    }
    let url = d.url.trim();
    match d.kind.as_str() {
        "slack" if !url.starts_with("https://hooks.slack.com/services/") => Err("Paste the Slack incoming webhook URL (hooks.slack.com/services/...).".into()),
        "discord" if !(url.starts_with("https://discord.com/api/webhooks/") || url.starts_with("https://discordapp.com/api/webhooks/") || url.starts_with("https://ptb.discord.com/api/webhooks/") || url.starts_with("https://canary.discord.com/api/webhooks/")) => {
            Err("Paste the Discord webhook URL (discord.com/api/webhooks/...).".into())
        }
        "telegram" => {
            let re = regex::Regex::new(r"^\d{5,}:[A-Za-z0-9_-]{30,}$").unwrap();
            if !re.is_match(d.token.trim()) {
                Err("Paste the full bot token from @BotFather.".into())
            } else if !regex::Regex::new(r"^(-?\d+|@[A-Za-z0-9_]{4,})$").unwrap().is_match(d.chat_id.trim()) {
                Err("Message your bot in Telegram so the chat is found, or enter the chat ID.".into())
            } else {
                Ok(())
            }
        }
        "webhook" => {
            let l = url.to_lowercase();
            let host = l.strip_prefix("https://").or_else(|| l.strip_prefix("http://")).map(|r| r.split(['/', '?', '#']).next().unwrap_or(""));
            if host.is_none_or(|h| h.is_empty()) || url.contains(char::is_whitespace) { Err("Enter a valid http(s) endpoint.".into()) } else { Ok(()) }
        }
        "slack" | "discord" => Ok(()),
        _ => Err("Pick a channel type.".into()),
    }
}

fn url_host(url: &str) -> String {
    let rest = url.trim().split_once("://").map(|x| x.1).unwrap_or(url.trim());
    rest.split(['/', '?', '#']).next().unwrap_or("").rsplit('@').next().unwrap_or("").to_owned()
}

// ---------------------------------------------------------------- page

pub struct ChannelsPage {
    hub: Entity<Hub>,
    testing: Option<Uuid>,
    _obs: Subscription,
}

impl ChannelsPage {
    pub fn new(_window: &mut Window, cx: &mut Context<Self>) -> Self {
        // Creating the hub here starts alert checks at launch, for every
        // server that gets connected, whether or not its Alerts page is opened.
        let hub = engine::hub(cx);
        let obs = cx.observe(&hub, |_, _, cx| cx.notify());
        ChannelsPage { hub, testing: None, _obs: obs }
    }

    fn edit(&mut self, ch: Option<Channel>, window: &mut Window, cx: &mut Context<Self>) {
        open_editor(ch, None, window, cx);
    }

    fn test(&mut self, ch: Channel, cx: &mut Context<Self>) {
        if self.testing.is_some() {
            return;
        }
        self.testing = Some(ch.id);
        cx.notify();
        let c2 = ch.clone();
        crate::remote::run(cx, move || deliver(&c2, &Message::test(&c2.name)), move |v: &mut Self, r, cx| {
            v.testing = None;
            match r {
                Ok(code) if code < 400 => overlay::ok(cx, format!("Test alert delivered to {} (HTTP {code}).", ch.name)),
                Ok(code) => overlay::err(cx, format!("{}: the endpoint answered HTTP {code}.", ch.name)),
                Err(e) => overlay::err(cx, format!("Test alert to {} failed: {e}", ch.name)),
            }
        })
        .detach();
    }

    fn remove(&mut self, ch: Channel, cx: &mut Context<Self>) {
        let used = self.hub.read(cx).used_by(ch.id);
        let hub = self.hub.clone();
        let body = if used > 0 {
            format!("{used} alert{} send{} to it and will stop using it. Its secret is deleted from your Keychain.", if used == 1 { "" } else { "s" }, if used == 1 { "s" } else { "" })
        } else {
            "No alert uses it. Its secret is deleted from your Keychain.".into()
        };
        overlay::confirm(cx, format!("Remove {}?", ch.name), body, None, "Remove", true, move |_, cx| {
            hub.update(cx, |h, cx| h.remove_channel(ch.id, cx));
            overlay::ok(cx, "Alert channel removed.");
        });
    }

    fn toggle(&mut self, mut ch: Channel, cx: &mut Context<Self>) {
        ch.enabled = !ch.enabled;
        let on = ch.enabled;
        let name = ch.name.clone();
        self.hub.update(cx, |h, cx| h.upsert_channel(ch, cx));
        overlay::ok(cx, if on { format!("{name} is on again.") } else { format!("{name} paused. Alerts skip it until you turn it back on.") });
    }

    fn render_card(&self, t: &Theme, i: usize, ch: &Channel, used: usize, cx: &mut Context<Self>) -> AnyElement {
        let color = kind_color(t, &ch.kind);
        let (c1, c2, c3, c4) = (ch.clone(), ch.clone(), ch.clone(), ch.clone());
        let testing = self.testing == Some(ch.id);
        h_flex()
            .id(("ch", i))
            .px(px(14.))
            .py(px(11.))
            .gap(px(12.))
            .items_center()
            .child(div().size(px(32.)).flex_none().rounded(px(8.)).bg(alpha(color, 0.14)).flex().items_center().justify_center().child(ui::icon(kind_icon(&ch.kind), 15., color)))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(2.))
                    .child(
                        h_flex()
                            .gap(px(8.))
                            .items_center()
                            .child(div().text_size(px(13.)).font_weight(FontWeight::MEDIUM).text_color(if ch.enabled { t.foreground } else { t.muted }).child(ch.name.clone()))
                            .child(ui::pill(t, kind_label(&ch.kind), Tone::Muted))
                            .when(!ch.enabled, |d| d.child(ui::pill(t, "Paused", Tone::Warn))),
                    )
                    .child(div().truncate().text_size(px(11.5)).font_family(MONO).text_color(t.muted).child(target(ch))),
            )
            .child(div().w(px(120.)).text_size(px(11.5)).text_color(t.dim).child(if used == 0 { "Not used yet".to_string() } else { format!("Used by {used} alert{}", if used == 1 { "" } else { "s" }) }))
            .child(ui::button(("ch-test", i), "Send test").icon("send").small().loading(testing).disabled(self.testing.is_some() && !testing).on_click(cx.listener(move |v, _, _, cx| v.test(c1.clone(), cx))).render(t))
            .child(ui::toggle(t, ("ch-on", i), ch.enabled, cx.listener(move |v, _, _, cx| v.toggle(c4.clone(), cx))))
            .child(ui::icon_button(t, ("ch-edit", i), "pencil", "Edit channel", cx.listener(move |v, _, window, cx| v.edit(Some(c2.clone()), window, cx))))
            .child(ui::icon_button(t, ("ch-del", i), "trash-2", "Remove channel", cx.listener(move |v, _, _, cx| v.remove(c3.clone(), cx))))
            .into_any_element()
    }
}

impl Render for ChannelsPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        let channels: Vec<Channel> = self.hub.read(cx).channels().to_vec();
        let used: Vec<usize> = channels.iter().map(|c| self.hub.read(cx).used_by(c.id)).collect();
        let notifications = crate::model::settings(cx).notifications;
        let add = ui::primary("ch-add", "Add channel").icon("plus").on_click(cx.listener(|v, _, window, cx| v.edit(None, window, cx))).render(&t).into_any_element();
        let mut body = v_flex().gap(px(18.)).child(ui::page_header(
            &t,
            "Alert Channels",
            Some("Where alerts go. Add a channel once and use it on any server's alerts.".into()),
            vec![add],
        ));
        body = body.child(ui::notice(
            &t,
            Tone::Accent,
            "info",
            "Rigs checks your servers and sends alerts itself, from this Mac, while it is running and connected to the server. When Rigs is closed or the connection drops, nothing is checked and nothing is sent.",
            None,
        ));
        body = body.child(ui::card(
            &t,
            vec![ui::row(
                &t,
                "macOS notifications",
                Some(if notifications { "On. Alerts also show in Notification Center on this Mac. Change it in Settings.".into() } else { "Off. Turn it on in Settings to see alerts in Notification Center.".into() }),
                Some(ui::pill(&t, if notifications { "On" } else { "Off" }, if notifications { Tone::Success } else { Tone::Muted }).into_any_element()),
            )
            .into_any_element()],
        ));
        if channels.is_empty() {
            body = body.child(ui::card(
                &t,
                vec![ui::empty_state(
                    &t,
                    "bell",
                    "No alert channels yet",
                    "Add a Slack, Discord, Telegram or webhook target once, and every server's alerts can send to it.",
                    vec![ui::primary("ch-add-empty", "Add channel").icon("plus").on_click(cx.listener(|v, _, window, cx| v.edit(None, window, cx))).render(&t).into_any_element()],
                )
                .into_any_element()],
            ));
        } else {
            let rows: Vec<AnyElement> = channels.iter().enumerate().map(|(i, c)| self.render_card(&t, i, c, used[i], cx)).collect();
            body = body.child(v_flex().child(ui::heading(&t, "Saved channels", Some(format!("{}", channels.len()).into()))).child(ui::card(&t, rows)));
        }
        body = body.child(
            v_flex().child(ui::heading(&t, "Webhook body tokens", None)).child(
                ui::panel(&t)
                    .p(px(14.))
                    .gap(px(10.))
                    .child(div().text_size(px(12.)).text_color(t.muted).child("A webhook's POST body is a template. These tokens are replaced with the alert's values (JSON-escaped). GET webhooks get them as query parameters."))
                    .child(h_flex().flex_wrap().gap(px(8.)).children(BODY_TOKENS.iter().map(|(tok, about)| h_flex().gap(px(6.)).items_center().child(ui::code(&t, *tok)).child(div().text_size(px(11.5)).text_color(t.dim).child(*about))))),
            ),
        );
        div().id("channels-scroll").size_full().overflow_y_scroll().child(div().px(px(28.)).py(px(24.)).child(body))
    }
}

// ---------------------------------------------------------------- editor

type OnSaved = std::rc::Rc<dyn Fn(Channel, &mut Window, &mut App)>;

/// Opens the add/edit channel dialog. `on_saved` runs after a new channel is
/// stored (the Alerts dialog uses it to pick the new channel).
pub fn open_editor(ch: Option<Channel>, on_saved: Option<OnSaved>, window: &mut Window, cx: &mut App) {
    let d = cx.new(|cx| ChannelDialog::new(ch, on_saved, window, cx));
    overlay::open_modal(cx, d.into());
}

#[derive(Clone, PartialEq)]
enum Detect {
    Idle,
    Waiting,
    Invalid,
    Error(String),
}

pub struct ChannelDialog {
    editing: Option<Channel>,
    kind: String,
    name: Entity<InputState>,
    url: Entity<InputState>,
    token: Entity<InputState>,
    chat_id: Entity<InputState>,
    chat_label: String,
    chats: Vec<(String, String)>,
    mentions: Entity<InputState>,
    method: String,
    body: Entity<InputState>,
    headers: Vec<(Entity<InputState>, Entity<InputState>)>,
    detect: Detect,
    polling: bool,
    testing: bool,
    error: Option<String>,
    on_saved: Option<OnSaved>,
    _poll: Task<()>,
    _subs: Vec<Subscription>,
}

impl ChannelDialog {
    fn new(editing: Option<Channel>, on_saved: Option<OnSaved>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let secret = editing.as_ref().map(|c| load_secret(c.id)).unwrap_or_default();
        let f = |k: &str| editing.as_ref().and_then(|c| c.fields.get(k).cloned()).unwrap_or_default();
        let kind = editing.as_ref().map(|c| c.kind.clone()).unwrap_or_else(|| "slack".into());
        let name = ui::input(window, cx, name_placeholder(&kind), editing.as_ref().map(|c| c.name.as_str()).unwrap_or(""));
        let url = ui::masked_input(window, cx, "https://…");
        url.update(cx, |s, cx| s.set_value(secret.url.clone(), window, cx));
        let token = ui::masked_input(window, cx, "6742…:AAEhs…");
        token.update(cx, |s, cx| s.set_value(secret.token.clone(), window, cx));
        let chat_id = ui::input(window, cx, "-100294817", &f("chat_id"));
        let mentions = ui::input(window, cx, "@here, @oncall", &f("mentions"));
        let body_text = f("body");
        let body = ui::input(window, cx, "JSON body template", if body_text.is_empty() { DEFAULT_BODY } else { &body_text });
        let mut hdrs: Vec<(String, String)> = secret.headers.clone();
        if editing.is_none() {
            hdrs.push(("Content-Type".into(), "application/json".into()));
        }
        while hdrs.len() < 3 {
            hdrs.push((String::new(), String::new()));
        }
        let headers: Vec<(Entity<InputState>, Entity<InputState>)> = hdrs.iter().take(3).map(|(k, v)| (ui::input(window, cx, "Header", k), ui::input(window, cx, "Value", v))).collect();
        let mut subs = vec![];
        for s in [&name, &url, &token, &chat_id] {
            subs.push(cx.subscribe(s, |d: &mut Self, _, ev: &InputEvent, cx| {
                if matches!(ev, InputEvent::Change) {
                    d.error = None;
                    if d.detect == Detect::Invalid {
                        d.detect = Detect::Idle;
                    }
                    cx.notify();
                }
            }));
        }
        name.update(cx, |s, cx| s.focus(window, cx));
        let poll = crate::remote::every(cx, 3, |d: &mut Self, cx| d.poll_telegram(cx));
        let chat_label = f("chat_label");
        let method = if f("method") == "GET" { "GET".to_string() } else { "POST".to_string() };
        ChannelDialog {
            editing,
            kind,
            name,
            url,
            token,
            chat_id,
            chat_label,
            chats: vec![],
            mentions,
            method,
            body,
            headers,
            detect: Detect::Idle,
            polling: false,
            testing: false,
            error: None,
            on_saved,
            _poll: poll,
            _subs: subs,
        }
    }

    fn draft(&self, cx: &App) -> (Draft, Secret, BTreeMap<String, String>) {
        let url = ui::value(&self.url, cx).trim().to_owned();
        let d = Draft {
            kind: self.kind.clone(),
            name: ui::value(&self.name, cx).trim().to_owned(),
            url: url.clone(),
            token: ui::value(&self.token, cx).trim().to_owned(),
            chat_id: ui::value(&self.chat_id, cx).trim().to_owned(),
        };
        let mut fields = BTreeMap::new();
        let ment = ui::value(&self.mentions, cx).trim().to_owned();
        let secret = match self.kind.as_str() {
            "telegram" => {
                fields.insert("chat_id".into(), d.chat_id.clone());
                if !self.chat_label.is_empty() {
                    fields.insert("chat_label".into(), self.chat_label.clone());
                }
                if !ment.is_empty() {
                    fields.insert("mentions".into(), ment);
                }
                Secret { token: d.token.clone(), ..Default::default() }
            }
            "webhook" => {
                fields.insert("method".into(), self.method.clone());
                fields.insert("host".into(), url_host(&url));
                if self.method == "POST" {
                    fields.insert("body".into(), ui::value(&self.body, cx).trim().to_owned());
                }
                let headers = self.headers.iter().map(|(k, v)| (ui::value(k, cx).trim().to_owned(), ui::value(v, cx).trim().to_owned())).filter(|(k, _)| !k.is_empty()).collect();
                Secret { url, headers, ..Default::default() }
            }
            _ => {
                if !ment.is_empty() {
                    fields.insert("mentions".into(), ment);
                }
                Secret { url, ..Default::default() }
            }
        };
        (d, secret, fields)
    }

    fn build(&self, cx: &App) -> Result<(Channel, Secret), String> {
        let (d, secret, fields) = self.draft(cx);
        validate(&d)?;
        if self.kind == "webhook" && self.method == "POST" {
            let body = fields.get("body").cloned().unwrap_or_default();
            if !body.is_empty() {
                let probe = body.replace("{{alert}}", "x").replace("{{status}}", "x").replace("{{summary}}", "x").replace("{{details}}", "x").replace("{{server}}", "x").replace("{{serverIp}}", "x").replace("{{time}}", "x");
                let has_ct_json = !self.headers.iter().any(|(k, v)| ui::value(k, cx).trim().eq_ignore_ascii_case("content-type") && !ui::value(v, cx).contains("json"));
                if has_ct_json && serde_json::from_str::<serde_json::Value>(&probe).is_err() {
                    return Err("The body template is not valid JSON. Check the quotes and braces, or change the Content-Type header.".into());
                }
            }
        }
        let ch = Channel { id: self.editing.as_ref().map(|c| c.id).unwrap_or_else(Uuid::new_v4), name: d.name, kind: self.kind.clone(), fields, enabled: self.editing.as_ref().map(|c| c.enabled).unwrap_or(true) };
        Ok((ch, secret))
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (ch, secret) = match self.build(cx) {
            Ok(x) => x,
            Err(e) => {
                self.error = Some(e);
                cx.notify();
                return;
            }
        };
        if let Err(e) = save_secret(ch.id, &secret) {
            self.error = Some(format!("Could not store the secret in the Keychain: {e}"));
            cx.notify();
            return;
        }
        let label = kind_label(&ch.kind);
        let is_new = self.editing.is_none();
        engine::hub(cx).update(cx, |h, cx| h.upsert_channel(ch.clone(), cx));
        overlay::close_modal(cx);
        overlay::ok(cx, format!("{label} channel saved."));
        if let (true, Some(f)) = (is_new, self.on_saved.clone()) {
            f(ch, window, cx);
        }
    }

    fn test(&mut self, cx: &mut Context<Self>) {
        let (ch, secret) = match self.build(cx) {
            Ok(x) => x,
            Err(e) => {
                self.error = Some(e);
                cx.notify();
                return;
            }
        };
        self.testing = true;
        self.error = None;
        cx.notify();
        let name = ch.name.clone();
        crate::remote::run(cx, move || send_with(&ch, &secret, &Message::test(&ch.name)), move |d: &mut Self, r, cx| {
            d.testing = false;
            match r {
                Ok(code) if code < 400 => overlay::ok(cx, format!("Test alert delivered to {name} (HTTP {code}).")),
                Ok(code) => d.error = Some(format!("{name}: the endpoint answered HTTP {code}.")),
                Err(e) => d.error = Some(format!("Test failed: {e}")),
            }
        })
        .detach();
    }

    fn token_ok(&self, cx: &App) -> bool {
        regex::Regex::new(r"^\d{5,}:[A-Za-z0-9_-]{30,}$").unwrap().is_match(ui::value(&self.token, cx).trim())
    }

    /// Every 3 s while open: once the token looks right and no chat is set,
    /// asks Telegram which chats messaged the bot.
    fn poll_telegram(&mut self, cx: &mut Context<Self>) {
        if self.kind != "telegram" || self.polling || !ui::value(&self.chat_id, cx).trim().is_empty() || !self.token_ok(cx) || self.detect == Detect::Invalid {
            if self.kind == "telegram" && !self.token_ok(cx) && self.detect != Detect::Idle {
                self.detect = Detect::Idle;
                cx.notify();
            }
            return;
        }
        self.find_chat(cx);
    }

    fn find_chat(&mut self, cx: &mut Context<Self>) {
        if self.polling {
            return;
        }
        self.polling = true;
        if self.detect == Detect::Idle {
            self.detect = Detect::Waiting;
        }
        cx.notify();
        let token = ui::value(&self.token, cx);
        crate::remote::run(cx, move || telegram_chats(&token), |d: &mut Self, r, cx| {
            d.polling = false;
            match r {
                Ok(chats) if !chats.is_empty() => {
                    d.detect = Detect::Idle;
                    d.chats = chats.clone();
                    let (id, label) = chats[0].clone();
                    d.set_chat(id, label, cx);
                }
                Ok(_) => d.detect = Detect::Waiting,
                Err(e) if e == "invalid" => d.detect = Detect::Invalid,
                Err(e) => d.detect = Detect::Error(e),
            }
        })
        .detach();
    }

    fn set_chat(&mut self, id: String, label: String, cx: &mut Context<Self>) {
        self.chat_label = label;
        let input = self.chat_id.clone();
        let Some(window) = cx.active_window() else { return };
        cx.defer(move |cx| {
            let _ = window.update(cx, |_, window, cx| input.update(cx, |s, cx| s.set_value(id, window, cx)));
        });
    }

    fn redetect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.chat_id.update(cx, |s, cx| s.set_value("", window, cx));
        self.chat_label.clear();
        self.chats.clear();
        self.detect = Detect::Idle;
        self.find_chat(cx);
    }

    fn help(&self) -> (&'static str, [&'static str; 4]) {
        match self.kind.as_str() {
            "slack" => (
                "How do I get a Slack webhook URL?",
                [
                    "In Slack, open Settings & administration → Manage apps and add the \"Incoming Webhooks\" app.",
                    "Choose the workspace and the channel the alerts should land in.",
                    "Slack makes a URL starting with hooks.slack.com/services/. Copy it.",
                    "Paste it above and use Send test to check the channel receives it.",
                ],
            ),
            "discord" => (
                "How do I get a Discord webhook URL?",
                [
                    "In Discord, open the channel's settings (the gear next to its name) → Integrations.",
                    "Choose Webhooks → New Webhook, and name it (Rigs, for example).",
                    "Copy Webhook URL. It starts with discord.com/api/webhooks/.",
                    "Paste it above and use Send test to check the channel receives it.",
                ],
            ),
            "telegram" => (
                "How do I get a Telegram bot token?",
                [
                    "Message @BotFather in Telegram, send /newbot and follow the prompts.",
                    "BotFather replies with a token like 6742…:AAE…. Paste it in the token field.",
                    "Open your new bot in Telegram and send it any message (hi works). For a group, add the bot to it and post there.",
                    "Rigs finds the chat by itself. You can also type a chat ID.",
                ],
            ),
            _ => (
                "How do custom webhooks work?",
                [
                    "Paste the endpoint your service exposes and pick the HTTP method it expects.",
                    "Add any headers it needs: auth tokens, content type, signing headers.",
                    "Write the POST body once with the tokens below; Rigs fills in each alert's values.",
                    "Use Send test: the response code comes back so you can confirm it works.",
                ],
            ),
        }
    }
}

impl Render for ChannelDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        let weak = cx.entity().downgrade();
        let kinds: Vec<(String, &str)> = KINDS.iter().map(|k| (k.to_string(), kind_label(k))).collect();
        let kind_picker = ui::segmented(&t, "chd-kind", &kinds, &self.kind, {
            let w = weak.clone();
            move |v, _, cx| {
                let _ = w.update(cx, |d, cx| {
                    d.kind = v;
                    d.error = None;
                    d.detect = Detect::Idle;
                    cx.notify();
                });
            }
        });
        let mut body = v_flex()
            .gap(px(14.))
            .child(div().text_size(px(12.)).text_color(t.muted).child("Saved on this Mac. Secrets go to your Keychain. Any alert on any server can use it."))
            .child(ui::field(&t, "Type", false, kind_picker))
            .child(ui::field(&t, "Channel name", true, ui::text_field(&t, "chd-name", &self.name)));
        match self.kind.as_str() {
            "slack" | "discord" => {
                body = body.child(ui::field(&t, if self.kind == "slack" { "Incoming webhook URL" } else { "Webhook URL" }, true, ui::mono_field(&t, "chd-url", &self.url)));
            }
            "telegram" => {
                let has_chat = !ui::value(&self.chat_id, cx).trim().is_empty();
                let status: AnyElement = if has_chat && !self.chat_label.is_empty() {
                    ui::notice(
                        &t,
                        Tone::Success,
                        "circle-check",
                        format!("Chat found: {}", self.chat_label),
                        Some(ui::button("chd-redetect", "Find again").small().on_click(cx.listener(|d, _, window, cx| d.redetect(window, cx))).render(&t).into_any_element()),
                    )
                    .into_any_element()
                } else if has_chat {
                    div().into_any_element()
                } else {
                    let (tone, icon, text) = match &self.detect {
                        Detect::Idle if !self.token_ok(cx) => (Tone::Muted, "info", "Paste the bot token. Rigs then finds your chat by itself.".to_owned()),
                        Detect::Idle | Detect::Waiting => (Tone::Accent, "loader-circle", "Waiting for a message… open your bot in Telegram and say hi.".to_owned()),
                        Detect::Invalid => (Tone::Danger, "circle-alert", "Telegram rejected this token. Check it with @BotFather.".to_owned()),
                        Detect::Error(e) => (Tone::Warn, "wifi-off", format!("Could not reach Telegram ({e}). Still trying…")),
                    };
                    ui::notice(
                        &t,
                        tone,
                        icon,
                        text,
                        Some(ui::button("chd-find", "Find my chat ID").small().loading(self.polling).disabled(!self.token_ok(cx)).on_click(cx.listener(|d, _, _, cx| {
                            d.detect = Detect::Idle;
                            d.find_chat(cx)
                        })).render(&t).into_any_element()),
                    )
                    .into_any_element()
                };
                body = body.child(ui::field(&t, "Bot token", true, ui::mono_field(&t, "chd-token", &self.token))).child(status);
                if self.chats.len() > 1 {
                    let opts: Vec<(String, String)> = self.chats.iter().map(|(id, l)| (id.clone(), format!("{l} ({id})"))).collect();
                    let cur = ui::value(&self.chat_id, cx);
                    let chats = self.chats.clone();
                    body = body.child(ui::field(&t, "Chat", false, ui::dropdown(&t, "chd-chats", None, opts, &cur, {
                        let w = weak.clone();
                        move |v: String, _, cx| {
                            let label = chats.iter().find(|c| c.0 == v).map(|c| c.1.clone()).unwrap_or_default();
                            let _ = w.update(cx, |d, cx| d.set_chat(v, label, cx));
                        }
                    })));
                }
                body = body.child(ui::field(&t, "Chat ID", true, ui::mono_field(&t, "chd-chat", &self.chat_id)));
            }
            _ => {
                let method = ui::segmented(&t, "chd-method", &[("POST".to_string(), "POST"), ("GET".to_string(), "GET")], &self.method, {
                    let w = weak.clone();
                    move |v, _, cx| {
                        let _ = w.update(cx, |d, cx| {
                            d.method = v;
                            cx.notify();
                        });
                    }
                });
                body = body
                    .child(h_flex().gap(px(10.)).items_end().child(div().flex_1().child(ui::field(&t, "Endpoint", true, ui::mono_field(&t, "chd-url", &self.url)))).child(method))
                    .child(ui::field(
                        &t,
                        "Headers",
                        false,
                        v_flex().gap(px(6.)).children(self.headers.iter().enumerate().map(|(i, (k, v))| {
                            h_flex().gap(px(6.)).child(div().w(px(180.)).child(ui::mono_field(&t, ("chd-hk", i), k))).child(div().flex_1().child(ui::mono_field(&t, ("chd-hv", i), v)))
                        })),
                    ));
                if self.method == "POST" {
                    body = body.child(ui::field(&t, "Body template", false, ui::mono_field(&t, "chd-body", &self.body))).child(
                        h_flex().flex_wrap().gap(px(6.)).children(BODY_TOKENS.iter().map(|(tok, _)| ui::code(&t, *tok))),
                    );
                } else {
                    body = body.child(div().text_size(px(11.5)).text_color(t.dim).child("GET requests carry no body. Rigs adds the alert as query parameters: alert, status, summary, server, serverIp and time."));
                }
            }
        }
        if self.kind != "webhook" {
            body = body.child(ui::field(&t, "Mention on alert (optional)", false, ui::text_field(&t, "chd-ment", &self.mentions))).child(div().text_size(px(11.5)).text_color(t.dim).child(match self.kind.as_str() {
                "slack" => "Separate with commas. @here, @channel and @everyone notify the channel.",
                "discord" => "Separate with commas. Use @here, @everyone, <@user id> or <@&role id>.",
                _ => "Separate with commas, like @devops_lead.",
            }));
        }
        let (title, steps) = self.help();
        body = body.child(
            v_flex()
                .gap(px(5.))
                .p(px(12.))
                .rounded(px(8.))
                .bg(t.control)
                .child(div().text_size(px(12.)).font_weight(FontWeight::MEDIUM).text_color(t.foreground).child(title))
                .children(steps.iter().enumerate().map(|(i, s)| h_flex().gap(px(8.)).items_start().child(div().w(px(14.)).text_size(px(11.5)).text_color(t.dim).child(format!("{}.", i + 1))).child(div().flex_1().text_size(px(11.5)).line_height(px(16.)).text_color(t.muted).child(*s)))),
        );
        let footer = vec![
            ui::button("chd-test", "Send test").icon("send").loading(self.testing).on_click(cx.listener(|d, _, _, cx| d.test(cx))).render(&t).into_any_element(),
            div().flex_1().text_size(px(11.5)).text_color(t.danger).child(self.error.clone().unwrap_or_default()).into_any_element(),
            ui::button("chd-cancel", "Cancel").on_click(|_, _, cx| overlay::close_modal(cx)).render(&t).into_any_element(),
            ui::primary("chd-save", "Save channel").icon("save").on_click(cx.listener(|d, _, window, cx| d.save(window, cx))).render(&t).into_any_element(),
        ];
        overlay::frame(
            &t,
            if self.editing.is_some() { "Edit alert channel" } else { "Add alert channel" },
            620.,
            div().id("chd-scroll").max_h(px(560.)).overflow_y_scroll().child(body),
            footer,
        )
    }
}
