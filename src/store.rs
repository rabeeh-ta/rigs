//! What Rigs keeps on disk: `~/Library/Application Support/Rigs/`.
//! servers.json, settings.json, channels.json. Secrets live in the Keychain.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use uuid::Uuid;

pub fn dir() -> PathBuf {
    // RIGS_DATA_DIR points a test run at its own folder.
    let d = match std::env::var_os("RIGS_DATA_DIR").filter(|v| !v.is_empty()) {
        Some(v) => PathBuf::from(v),
        None => dirs::data_dir().unwrap_or_else(|| PathBuf::from(".")).join("Rigs"),
    };
    let _ = std::fs::create_dir_all(&d);
    d
}

fn write_atomic(path: &PathBuf, text: &str) -> anyhow::Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

pub(crate) fn load<T: for<'de> Deserialize<'de> + Default>(name: &str) -> T {
    std::fs::read_to_string(dir().join(name)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

pub(crate) fn save<T: Serialize>(name: &str, value: &T) {
    if let Ok(text) = serde_json::to_string_pretty(value) {
        if let Err(e) = write_atomic(&dir().join(name), &(text + "\n")) {
            tracing::error!("could not save {name}: {e}");
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Auth {
    /// Whatever ~/.ssh/config and the agent provide.
    Default,
    /// A private key file (`-i`). Its passphrase, if any, is in the Keychain.
    Key { path: String },
    /// Password login; the password is in the Keychain.
    Password,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Server {
    pub id: Uuid,
    pub name: String,
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    pub user: String,
    pub auth: Auth,
    /// The key is protected by a passphrase stored in the Keychain.
    #[serde(default)]
    pub passphrase: bool,
    #[serde(default)]
    pub proxy_command: Option<String>,
    /// Optional label: Production, Staging, Development, Testing, Personal.
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub created_at: i64,
    #[serde(default)]
    pub last_connected: Option<i64>,
}

fn default_port() -> u16 {
    22
}

impl Server {
    pub fn new() -> Server {
        Server {
            id: Uuid::new_v4(),
            name: String::new(),
            host: String::new(),
            port: 22,
            user: String::new(),
            auth: Auth::Default,
            passphrase: false,
            proxy_command: None,
            kind: None,
            tags: vec![],
            created_at: now(),
            last_connected: None,
        }
    }

    pub fn address(&self) -> String {
        format!("{}@{}", self.user, self.host)
    }

    pub fn auth_label(&self) -> &'static str {
        match self.auth {
            Auth::Default => "SSH config",
            Auth::Key { .. } => "PEM key",
            Auth::Password => "Password",
        }
    }
}

pub fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

#[derive(Default, Serialize, Deserialize)]
struct ServersFile {
    servers: Vec<Server>,
}

pub fn load_servers() -> Vec<Server> {
    load::<ServersFile>("servers.json").servers
}

pub fn save_servers(servers: &[Server]) {
    save("servers.json", &ServersFile { servers: servers.to_vec() });
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub palette: String,
    pub terminal_font_size: f32,
    pub terminal_scrollback: usize,
    pub terminal_cursor_blink: bool,
    pub copy_on_select: bool,
    /// Seconds between live metric refreshes on Infra Details.
    pub metrics_interval: u64,
    /// Seconds between connection health checks.
    pub health_interval: u64,
    pub confirm_destructive: bool,
    pub server_view: String,
    pub server_sort: String,
    pub sidebar_collapsed: bool,
    pub notifications: bool,
    /// Files: show bookmarked folders as a bar under the path (⌘⇧B).
    pub bookmarks_bar: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            palette: "dark".into(),
            terminal_font_size: 13.0,
            terminal_scrollback: 10_000,
            terminal_cursor_blink: true,
            copy_on_select: false,
            metrics_interval: 5,
            health_interval: 15,
            confirm_destructive: true,
            server_view: "cards".into(),
            server_sort: "name".into(),
            sidebar_collapsed: false,
            notifications: true,
            bookmarks_bar: false,
        }
    }
}

pub fn load_settings() -> Settings {
    load("settings.json")
}

pub fn save_settings(s: &Settings) {
    save("settings.json", s);
}

/// Somewhere alerts are delivered.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Channel {
    pub id: Uuid,
    pub name: String,
    /// slack, discord, telegram, webhook, email, macos
    pub kind: String,
    /// Non-secret settings: webhook URL host, chat id, email address, ...
    #[serde(default)]
    pub fields: std::collections::BTreeMap<String, String>,
    #[serde(default = "yes")]
    pub enabled: bool,
}

fn yes() -> bool {
    true
}

#[derive(Default, Serialize, Deserialize)]
struct ChannelsFile {
    channels: Vec<Channel>,
}

pub fn load_channels() -> Vec<Channel> {
    load::<ChannelsFile>("channels.json").channels
}

pub fn save_channels(channels: &[Channel]) {
    save("channels.json", &ChannelsFile { channels: channels.to_vec() });
}

/// Per-server UI memory: custom log paths, etc.
pub fn load_json(name: &str) -> serde_json::Value {
    std::fs::read_to_string(dir().join(name)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(serde_json::Value::Null)
}

pub fn save_json(name: &str, value: &serde_json::Value) {
    save(name, value);
}
