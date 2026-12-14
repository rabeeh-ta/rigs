//! Mods: folders of JavaScript that add pages to Rigs, inside each server or in
//! the workspace. They run on Herdr's mod runtime (crates/herdr-shell, the same
//! gpui-kit views Herdr's mods are written in) and import the `rigs` module to
//! read the server they belong to and run commands on it.
//!
//! A mod lives in `<data dir>/mods/<name>/`:
//!   main.js    default-exports a `View` (gpui-kit)
//!   mod.json   { "title", "icon", "place": "server" | "workspace", "when", "description", "version" }

use crate::model::{self, HomePage, Route};
use crate::sections::Ctx;
use crate::theme::Theme;
use crate::ui;
use crate::workspace::Section;
use gpui::*;
use gpui_base::{h_flex, v_flex};
use herdr_shell::{Capabilities, ExecuteGrant, HostError, HostModule, HostValue, NetworkGrant, ShellRoot, ShellRuntime, Watcher};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

pub const DECLARATIONS: &str = include_str!("../docs/mods/rigs.d.ts");
pub const GUIDE: &str = include_str!("../docs/mods/AGENTS.md");

const EXEC_DEFAULT: Duration = Duration::from_secs(60);
const EXEC_MAX: Duration = Duration::from_secs(600);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Place {
    /// A page under every server (that passes `when`).
    Server,
    /// One page under Workspace.
    Workspace,
}

#[derive(Clone, Debug)]
pub struct ModInfo {
    pub id: u32,
    pub name: String,
    pub dir: PathBuf,
    pub title: String,
    pub icon: String,
    pub place: Place,
    /// A shell test run on each server after connecting; the page shows where it exits 0.
    pub when: Option<String>,
    pub description: String,
    pub version: String,
    pub author: String,
    pub enabled: bool,
    /// mod.json could not be read; the mod is listed but not loaded.
    pub error: Option<String>,
}

impl ModInfo {
    /// The sidebar icon: a bundled Lucide name, or an .svg in the mod's folder.
    pub fn icon_path(&self) -> SharedString {
        icon_path(&self.name, &self.icon)
    }
}

fn icon_path(name: &str, icon: &str) -> SharedString {
    if icon.ends_with(".svg") {
        format!("mods/{name}/{}", icon.trim_start_matches("./")).into()
    } else if crate::assets::has_icon(icon) {
        format!("icons/{icon}.svg").into()
    } else {
        "icons/puzzle.svg".into()
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Manifest {
    title: Option<String>,
    icon: Option<String>,
    place: Option<String>,
    when: Option<String>,
    description: Option<String>,
    version: Option<String>,
    author: Option<String>,
}

pub fn mods_dir() -> PathBuf {
    crate::store::dir().join("mods")
}

fn data_dir(name: &str) -> PathBuf {
    crate::store::dir().join("mod-data").join(name)
}

pub fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64 && !name.starts_with('.') && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Labels and icons by id, so `Section::Mod(id)` can name itself without an `App`.
static LABELS: Mutex<Vec<(&'static str, &'static str)>> = Mutex::new(vec![]);

pub fn label(id: u32) -> &'static str {
    LABELS.lock().unwrap().get(id as usize).map(|l| l.0).unwrap_or("Mod")
}

pub fn icon(id: u32) -> &'static str {
    LABELS.lock().unwrap().get(id as usize).map(|l| l.1).unwrap_or("icons/puzzle.svg")
}

fn set_label(id: u32, title: &str, icon: &str) {
    let mut l = LABELS.lock().unwrap();
    while l.len() <= id as usize {
        l.push(("Mod", "icons/puzzle.svg"));
    }
    let cur = l[id as usize];
    if cur.0 != title {
        l[id as usize].0 = Box::leak(title.to_owned().into_boxed_str());
    }
    if cur.1 != icon {
        l[id as usize].1 = Box::leak(icon.to_owned().into_boxed_str());
    }
}

// ---------------------------------------------------------------- registry

pub struct Registry {
    pub mods: Vec<ModInfo>,
    /// Ids are positions here and never reused while the app runs, so a
    /// `Section::Mod(id)` keeps meaning the same mod across rescans.
    names: Vec<String>,
    fingerprint: u64,
    pub runtime: Option<Rc<ShellRuntime>>,
    pub runtime_error: Option<String>,
    /// Bumped when a mod's manifest or set changes; workspaces re-check `when`.
    pub revision: u64,
    /// Bumped per mod by "Reload open pages"; workspace pages remake themselves.
    generations: BTreeMap<u32, u64>,
    _poll: Option<Task<()>>,
}

struct RegistryHandle(Entity<Registry>);
impl Global for RegistryHandle {}

pub fn registry(cx: &App) -> Entity<Registry> {
    cx.global::<RegistryHandle>().0.clone()
}

pub fn init(cx: &mut App) {
    herdr_shell::init(cx);
    apply_theme(cx);
    install_policy();
    if let Err(e) = write_workspace() {
        tracing::warn!("cannot write the mods folder: {e:#}");
    }
    let (runtime, runtime_error) = match ShellRuntime::new(cx) {
        Ok(r) => (Some(r), None),
        Err(e) => {
            tracing::error!("mod runtime failed, mods are off: {e:#}");
            (None, Some(format!("{e:#}")))
        }
    };
    let reg = cx.new(|cx| {
        let mut r = Registry { mods: vec![], names: vec![], fingerprint: 0, runtime, runtime_error, revision: 0, generations: Default::default(), _poll: None };
        r.rescan(cx);
        r._poll = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(2)).await;
                if this.update(cx, |r, cx| r.rescan(cx)).is_err() {
                    break;
                }
            }
        }));
        r
    });
    cx.set_global(RegistryHandle(reg));
}

impl Registry {
    pub fn id_of(&mut self, name: &str) -> u32 {
        match self.names.iter().position(|n| n == name) {
            Some(i) => i as u32,
            None => {
                self.names.push(name.to_owned());
                (self.names.len() - 1) as u32
            }
        }
    }

    pub fn generation(&self, id: u32) -> u64 {
        self.generations.get(&id).copied().unwrap_or(0)
    }

    pub fn get(&self, id: u32) -> Option<&ModInfo> {
        self.mods.iter().find(|m| m.id == id)
    }

    pub fn by_name(&self, name: &str) -> Option<&ModInfo> {
        self.mods.iter().find(|m| m.name == name)
    }

    pub fn server_mods(&self) -> impl Iterator<Item = &ModInfo> {
        self.mods.iter().filter(|m| m.enabled && m.error.is_none() && m.place == Place::Server)
    }

    pub fn workspace_mods(&self) -> impl Iterator<Item = &ModInfo> {
        self.mods.iter().filter(|m| m.enabled && m.error.is_none() && m.place == Place::Workspace)
    }

    /// Re-reads the folder when a mod was added, removed or its mod.json changed.
    /// Code changes don't count: each open page reloads itself.
    pub fn rescan(&mut self, cx: &mut Context<Self>) {
        let fp = fingerprint(&mods_dir()) ^ disabled_fingerprint();
        if fp == self.fingerprint && !self.mods.is_empty() {
            return;
        }
        self.fingerprint = fp;
        let disabled = disabled();
        let mut found = vec![];
        for (name, dir) in folders(&mods_dir()) {
            let id = self.id_of(&name);
            found.push(read_mod(id, name.clone(), dir, !disabled.contains(&name)));
        }
        found.sort_by_key(|m| m.title.to_lowercase());
        for m in &found {
            set_label(m.id, &m.title, &m.icon_path());
        }
        let changed = found.iter().map(summary).collect::<Vec<_>>() != self.mods.iter().map(summary).collect::<Vec<_>>();
        self.mods = found;
        if changed {
            self.revision += 1;
        }
        cx.notify();
    }

    pub fn force_rescan(&mut self, cx: &mut Context<Self>) {
        self.fingerprint = 0;
        self.mods.clear();
        self.rescan(cx);
    }
}

fn summary(m: &ModInfo) -> String {
    format!("{}|{}|{}|{:?}|{:?}|{}|{:?}", m.name, m.title, m.icon, m.place, m.when, m.enabled, m.error)
}

fn folders(root: &Path) -> Vec<(String, PathBuf)> {
    let Ok(rd) = std::fs::read_dir(root) else { return vec![] };
    let mut v: Vec<(String, PathBuf)> = rd
        .filter_map(|e| e.ok())
        .filter(|e| e.path().is_dir())
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            (valid_name(&name) && e.path().join("main.js").is_file()).then(|| (name, e.path()))
        })
        .collect();
    v.sort();
    v
}

fn mtime(p: &Path) -> u64 {
    std::fs::metadata(p).and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok()).map(|d| d.as_millis() as u64).unwrap_or(0)
}

fn fingerprint(root: &Path) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for (name, dir) in folders(root) {
        name.hash(&mut h);
        mtime(&dir.join("mod.json")).hash(&mut h);
    }
    h.finish()
}

fn read_mod(id: u32, name: String, dir: PathBuf, enabled: bool) -> ModInfo {
    let (manifest, error) = match std::fs::read_to_string(dir.join("mod.json")) {
        Err(_) => (Manifest::default(), None),
        Ok(text) => match serde_json::from_str::<Manifest>(&text) {
            Ok(m) => (m, None),
            Err(e) => (Manifest::default(), Some(format!("mod.json: {e}"))),
        },
    };
    let place = match manifest.place.as_deref() {
        Some("workspace") => Place::Workspace,
        _ => Place::Server,
    };
    let title = manifest.title.filter(|t| !t.trim().is_empty()).unwrap_or_else(|| titleize(&name));
    ModInfo {
        id,
        title,
        icon: manifest.icon.unwrap_or_else(|| "puzzle".into()),
        place,
        when: manifest.when.filter(|w| !w.trim().is_empty()),
        description: manifest.description.unwrap_or_default(),
        version: manifest.version.unwrap_or_default(),
        author: manifest.author.unwrap_or_default(),
        enabled,
        error,
        name,
        dir,
    }
}

pub fn titleize(name: &str) -> String {
    name.split(['-', '_'])
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut c = w.chars();
            c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

// Turned-off mods, by name, in <data dir>/mods.json.
#[derive(serde::Serialize, Deserialize, Default)]
struct ModsFile {
    #[serde(default)]
    disabled: BTreeSet<String>,
}

fn disabled() -> BTreeSet<String> {
    crate::store::load::<ModsFile>("mods.json").disabled
}

fn disabled_fingerprint() -> u64 {
    mtime(&crate::store::dir().join("mods.json"))
}

/// Closes every open page of a mod; each loads again fresh the next time it shows.
pub fn drop_pages(cx: &mut App, id: u32) {
    let ws: Vec<_> = model::model(cx).read(cx).workspaces.values().cloned().collect();
    for w in ws {
        w.update(cx, |w, cx| {
            w.views.remove(&Section::Mod(id));
            cx.notify();
        });
    }
    registry(cx).update(cx, |r, cx| {
        *r.generations.entry(id).or_default() += 1;
        cx.notify();
    });
}

pub fn set_enabled(cx: &mut App, name: &str, on: bool) {
    let mut f = crate::store::load::<ModsFile>("mods.json");
    if on {
        f.disabled.remove(name);
    } else {
        f.disabled.insert(name.to_owned());
    }
    crate::store::save("mods.json", &f);
    registry(cx).update(cx, |r, cx| r.force_rescan(cx));
}

/// The guide, the type files and a jsconfig, rewritten on every start so they
/// match this version.
fn write_workspace() -> std::io::Result<()> {
    let dir = mods_dir();
    std::fs::create_dir_all(&dir)?;
    write_if_changed(&dir.join("AGENTS.md"), GUIDE)?;
    write_if_changed(&dir.join("rigs.d.ts"), DECLARATIONS)?;
    let types = herdr_shell::type_declarations(&herdr_shell::FrozenComponentRegistry::default());
    write_if_changed(&dir.join("gpui-kit.d.ts"), &types)?;
    write_if_changed(&dir.join("jsconfig.json"), JSCONFIG)?;
    Ok(())
}

const JSCONFIG: &str = r#"{
  "compilerOptions": {
    "checkJs": true,
    "module": "esnext",
    "target": "es2022",
    "baseUrl": ".",
    "paths": { "rigs": ["./rigs.d.ts"] }
  },
  "include": ["*.d.ts", "*/**/*.js"]
}
"#;

fn write_if_changed(path: &Path, content: &str) -> std::io::Result<()> {
    if std::fs::read_to_string(path).is_ok_and(|s| s == content) {
        return Ok(());
    }
    std::fs::write(path, content)
}

// ---------------------------------------------------------------- theme

fn hex(c: Hsla) -> String {
    let c: Rgba = c.into();
    let b = |v: f32| (v.clamp(0., 1.) * 255.).round() as u8;
    // Several of Rigs's colors are translucent (borders, hovers): keep that.
    if c.a < 0.999 { format!("#{:02x}{:02x}{:02x}{:02x}", b(c.r), b(c.g), b(c.b), b(c.a)) } else { format!("#{:02x}{:02x}{:02x}", b(c.r), b(c.g), b(c.b)) }
}

fn theme_json(t: &Theme) -> Value {
    json!({
        "dark": t.dark,
        "background": hex(t.background), "surface": hex(t.background), "canvas": hex(t.canvas),
        "card": hex(t.card), "raised": hex(t.raised), "popover": hex(t.popover), "chrome": hex(t.chrome),
        "hover": hex(t.hover), "selected": hex(t.selected), "rowHover": hex(t.row_hover),
        "foreground": hex(t.foreground), "muted": hex(t.muted), "dim": hex(t.dim), "faint": hex(t.chrome_dim),
        "border": hex(t.border), "subtleBorder": hex(t.subtle_border), "input": hex(t.input), "control": hex(t.control),
        "accent": hex(t.accent), "accentForeground": hex(t.accent_foreground), "ring": hex(t.ring), "selection": hex(t.selection),
        "success": hex(t.success), "warning": hex(t.warn), "danger": hex(t.blocked), "info": hex(t.working), "idle": hex(t.idle),
    })
}

/// Maps Rigs's theme onto the tokens gpui-base components in mods read.
pub fn apply_theme(cx: &mut App) {
    if !cx.has_global::<Theme>() || !cx.has_global::<gpui_base::Theme>() {
        return;
    }
    let t = cx.global::<Theme>().clone();
    let palette = json!({
        "background": hex(t.background), "foreground": hex(t.foreground),
        "surface": hex(t.background), "surface_foreground": hex(t.foreground),
        "primary": hex(t.accent), "primary_foreground": hex(t.accent_foreground),
        "secondary": hex(t.raised), "secondary_foreground": hex(t.foreground),
        "muted": hex(t.raised), "muted_foreground": hex(t.muted),
        "accent": hex(t.hover), "accent_foreground": hex(t.foreground),
        "destructive": hex(t.blocked), "destructive_foreground": hex(t.background),
        "border": hex(t.border), "input": hex(t.input), "ring": hex(t.ring),
        "selection": hex(t.selection),
    });
    match serde_json::from_value::<gpui_base::ColorTokens>(palette) {
        Ok(colors) => {
            let theme = gpui_base::Theme::global_mut(cx);
            theme.appearance = if t.dark { gpui_base::ThemeAppearance::Dark } else { gpui_base::ThemeAppearance::Light };
            theme.tokens.colors = colors;
        }
        Err(e) => tracing::error!("theme did not map onto mod tokens: {e}"),
    }
}

// ---------------------------------------------------------------- the `rigs` module

pub fn to_host(v: &Value) -> HostValue {
    match v {
        Value::Null => HostValue::Null,
        Value::Bool(b) => HostValue::Bool(*b),
        Value::Number(n) => HostValue::Number(n.as_f64().unwrap_or(0.0)),
        Value::String(s) => HostValue::Str(s.clone()),
        Value::Array(a) => HostValue::Array(a.iter().map(to_host).collect()),
        Value::Object(o) => HostValue::Object(o.iter().map(|(k, v)| (k.clone(), to_host(v))).collect()),
    }
}

/// What one copy of a mod is bound to.
#[derive(Clone)]
pub struct Binding {
    pub name: String,
    /// The server of a page inside a server.
    pub server: Option<(crate::store::Server, crate::workspace::HostInfo)>,
    /// That server's connection. Held here so the page never reads its own
    /// workspace, which may be mid-update while the script runs.
    pub session: Option<Arc<crate::ssh::Session>>,
}

fn server_json(s: &crate::store::Server, connected: bool) -> Value {
    json!({ "id": s.id.to_string(), "name": s.name, "host": s.host, "user": s.user, "port": s.port, "connected": connected })
}

fn find_server(cx: &App, key: &str) -> Option<crate::store::Server> {
    let m = model::model(cx).read(cx);
    m.servers.iter().find(|s| s.id.to_string() == key).or_else(|| m.servers.iter().find(|s| s.name == key)).or_else(|| m.servers.iter().find(|s| s.name.eq_ignore_ascii_case(key))).cloned()
}

fn live_session(cx: &App, id: uuid::Uuid) -> Option<Arc<crate::ssh::Session>> {
    model::model(cx).read(cx).workspaces.get(&id).and_then(|w| w.read(cx).session())
}

fn exec_limit(options: Option<&HostValue>) -> Result<Duration, HostError> {
    match options.and_then(|o| o.get("timeout")) {
        None | Some(HostValue::Null) => Ok(EXEC_DEFAULT),
        Some(HostValue::Number(ms)) if ms.is_finite() && *ms > 0.0 => Ok(Duration::from_secs_f64(ms.min(EXEC_MAX.as_millis() as f64) / 1000.0)),
        _ => Err(HostError::new("timeout must be a positive number of milliseconds")),
    }
}

fn opt_str(v: Option<&HostValue>, key: &str) -> Option<String> {
    v.and_then(|o| o.get(key)).and_then(HostValue::as_str).map(str::to_owned)
}

fn opt_bool(v: Option<&HostValue>, key: &str) -> bool {
    v.and_then(|o| o.get(key)).and_then(HostValue::as_bool).unwrap_or(false)
}

fn app<R>(f: impl FnOnce(&mut App) -> R) -> Result<R, HostError> {
    herdr_shell::with_current_app(f).ok_or_else(|| HostError::new("Rigs is busy; try again"))
}

fn module(b: Binding) -> HostModule {
    let bound = b.server.as_ref().map(|(s, _)| s.id);
    let info = b.server.clone();
    let own_session = b.session.clone();
    let name = b.name.clone();
    let (open_name, mod_name) = (b.name.clone(), b.name.clone());
    HostModule::new("rigs")
        .function("server", move |_| {
            Ok(match &info {
                Some((s, i)) => {
                    let mut v = server_json(s, true);
                    let o = v.as_object_mut().unwrap();
                    o.insert("hostname".into(), json!(i.hostname));
                    o.insert("os".into(), json!(i.os));
                    o.insert("osId".into(), json!(i.os_id));
                    o.insert("kernel".into(), json!(i.kernel));
                    o.insert("timezone".into(), json!(i.tz));
                    o.insert("sudo".into(), json!(i.sudo));
                    to_host(&v)
                }
                None => HostValue::Null,
            })
        })
        .function("servers", |_| {
            app(|cx| {
                let m = model::model(cx).read(cx);
                let list: Vec<Value> = m.servers.iter().map(|s| server_json(s, m.workspaces.get(&s.id).is_some_and(|w| w.read(cx).session().is_some()))).collect();
                to_host(&Value::Array(list))
            })
        })
        .async_function("exec", {
            let info2 = b.server.clone();
            move |a| {
            let script = a.string(0)?.to_owned();
            let opts = a.get(1);
            let sudo = opt_bool(opts, "sudo");
            let limit = exec_limit(opts)?;
            let target = opt_str(opts, "server");
            let own = own_session.clone();
            // On the main thread: pick the server and a live connection, if there is one.
            let (server, session) = app(|cx| {
                if let (None, Some((s, _)), Some(sess)) = (&target, &info2, &own) {
                    return (Some(s.clone()), Some(sess.clone()));
                }
                let server = match (&target, bound) {
                    (Some(k), _) => find_server(cx, k),
                    (None, Some(id)) => model::server(cx, id),
                    (None, None) => None,
                };
                let session = server.as_ref().and_then(|s| live_session(cx, s.id));
                (server, session)
            })?;
            let Some(server) = server else {
                return Err(HostError::new(match target {
                    Some(k) => format!("no server named {k}"),
                    None => "this page isn't inside a server: pass { server: <id or name> }".to_owned(),
                }));
            };
            Ok(async move {
                let out = smol::unblock(move || -> Result<crate::ssh::Output, String> {
                    // A server that isn't open in Rigs gets a connection for this call only.
                    let s = match session {
                        Some(s) => s,
                        None => crate::ssh::Session::connect(server).map_err(|e| format!("{e:#}"))?,
                    };
                    let r = if sudo { s.exec_sudo(&script) } else { s.exec_timeout(&script, limit) };
                    r.map_err(|e| format!("{e:#}"))
                })
                .await
                .map_err(HostError::new)?;
                Ok(to_host(&json!({ "code": out.code, "stdout": out.stdout, "stderr": out.stderr })))
            })
        }})
        .function("theme", |_| app(|cx| to_host(&theme_json(&ui::t(cx)))))
        .function("toast", |a| {
            let text = a.string(0)?.to_owned();
            let level = a.get(1).and_then(HostValue::as_str).unwrap_or("info").to_owned();
            app(|cx| match level.as_str() {
                "error" => crate::overlay::err(cx, text),
                "success" => crate::overlay::ok(cx, text),
                _ => crate::overlay::toast(cx, ui::Tone::Accent, text),
            })?;
            Ok(HostValue::Null)
        })
        .function("open", move |a| {
            let target = a.string(0)?.to_owned();
            let server = opt_str(a.get(1), "server");
            let own = open_name.clone();
            app(move |cx| open_target(cx, &target, server.as_deref(), bound, &own))??;
            Ok(HostValue::Null)
        })
        .function("openUrl", |a| {
            let url = a.string(0)?.to_owned();
            if !(url.starts_with("http://") || url.starts_with("https://")) {
                return Err(HostError::new("only http and https links open"));
            }
            app(|cx| cx.open_url(&url))?;
            Ok(HostValue::Null)
        })
        .function("copy", |a| {
            let text = a.string(0)?.to_owned();
            app(|cx| cx.write_to_clipboard(ClipboardItem::new_string(text)))?;
            Ok(HostValue::Null)
        })
        .function("mod", move |_| {
            let dir = mods_dir().join(&mod_name);
            let title = app(|cx| registry(cx).read(cx).by_name(&mod_name).map(|m| m.title.clone())).ok().flatten().unwrap_or_else(|| titleize(&mod_name));
            Ok(to_host(&json!({ "name": mod_name, "title": title, "dir": dir.to_string_lossy() })))
        })
        .function("version", |_| Ok(HostValue::Str(env!("CARGO_PKG_VERSION").into())))
        .function("dataDir", move |_| {
            let d = data_dir(&name);
            let _ = std::fs::create_dir_all(&d);
            Ok(HostValue::Str(d.to_string_lossy().into_owned()))
        })
        .declarations(DECLARATIONS)
}

/// `rigs.open(...)`: a built-in section of a server, a mod by name, or a workspace page.
fn open_target(cx: &mut App, target: &str, server: Option<&str>, bound: Option<uuid::Uuid>, _own: &str) -> Result<(), HostError> {
    let reg = registry(cx);
    let modid = reg.read(cx).by_name(target).map(|m| (m.id, m.place));
    if let Some((id, Place::Workspace)) = modid {
        model::go(cx, Route::Home(HomePage::Mod(id)));
        return Ok(());
    }
    let section = Section::ALL.into_iter().find(|s| s.label().eq_ignore_ascii_case(target) || format!("{s:?}").eq_ignore_ascii_case(target)).or(modid.map(|(id, _)| Section::Mod(id)));
    let Some(section) = section else { return Err(HostError::new(format!("nothing called {target} to open"))) };
    let id = match server {
        Some(k) => find_server(cx, k).map(|s| s.id),
        None => bound,
    }
    .ok_or_else(|| HostError::new("which server? pass { server: <id or name> }"))?;
    let Some(ws) = model::model(cx).read(cx).workspaces.get(&id).cloned() else {
        return Err(HostError::new("that server isn't open in Rigs"));
    };
    ws.update(cx, |w, cx| w.show(section, cx));
    model::go(cx, Route::Server(id));
    Ok(())
}

fn capabilities(name: &str) -> Capabilities {
    let data = data_dir(name);
    let _ = std::fs::create_dir_all(&data);
    Capabilities::new()
        .read_roots([mods_dir().join(name), data.clone()])
        .write_roots([data])
        // Mods reach servers through `rigs.exec`; nothing runs on this Mac.
        .execute(ExecuteGrant::Denied)
        .network(NetworkGrant::Denied)
        .storage(true)
        .clipboard_read(false)
        .clipboard_write(true)
}

fn install_policy() {
    herdr_shell::policy::update_default(|p| p.with_capabilities(capabilities("_")).with_host_module(module(Binding { name: String::new(), server: None, session: None })).expect("rigs module is valid"));
}

fn policy_for(b: &Binding) -> herdr_shell::policy::Policy {
    let key = match &b.server {
        Some((s, _)) => format!("{}@{}", b.name, s.id),
        None => b.name.clone(),
    };
    herdr_shell::policy::Policy::new()
        .with_application(&key)
        .with_capabilities(capabilities(&b.name))
        .with_shared_storage_path(data_dir(&b.name).join("storage.json"))
        .with_host_module(module(b.clone()))
        .expect("rigs module is valid")
}

// ---------------------------------------------------------------- a page

/// One shown copy of a mod: the script's root view, kept live while open, and
/// reloaded in place when its files are saved.
pub struct ModPage {
    binding: Binding,
    loading: bool,
    root: Option<Entity<ShellRoot>>,
    error: Option<String>,
    _watch: Option<Watcher>,
    /// After a failed load: waits for the mod's files to change, then retries.
    _retry: Option<gpui::Task<()>>,
}

/// Changes when any file in a mod's folder (not node_modules/.git) changes.
fn tree_stamp(dir: &Path) -> u64 {
    use std::hash::{Hash, Hasher};
    fn walk(dir: &Path, h: &mut std::collections::hash_map::DefaultHasher, depth: u8) {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let name = e.file_name();
            if name == "node_modules" || name == ".git" {
                continue;
            }
            let path = e.path();
            name.hash(h);
            if let Ok(m) = e.metadata() {
                m.len().hash(h);
                m.modified().ok().hash(h);
                if m.is_dir() && depth < 4 {
                    walk(&path, h, depth + 1);
                }
            }
        }
    }
    let mut h = std::collections::hash_map::DefaultHasher::new();
    walk(dir, &mut h, 0);
    h.finish()
}

impl ModPage {
    pub fn new(binding: Binding, window: &mut Window, cx: &mut Context<Self>) -> Self {
        // Load once this page exists: a script's init must not run inside the
        // update that is creating it (it may read Rigs state that is mid-update).
        cx.defer_in(window, |p: &mut ModPage, window, cx| p.load(window, cx));
        ModPage { binding, loading: true, root: None, error: None, _watch: None, _retry: None }
    }

    pub fn load(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.loading = false;
        self.root = None;
        self._watch = None;
        self._retry = None;
        self.error = None;
        let Some(runtime) = registry(cx).read(cx).runtime.clone() else {
            self.error = Some(registry(cx).read(cx).runtime_error.clone().unwrap_or_else(|| "The mod runtime isn't available.".into()));
            return;
        };
        let dir = mods_dir().join(&self.binding.name);
        if !dir.join("main.js").is_file() {
            self.error = Some(format!("{} has no main.js", dir.display()));
            return;
        }
        herdr_shell::policy::set_default(policy_for(&self.binding));
        match runtime.try_load(&dir, window, cx) {
            Ok(root) => {
                self._watch = runtime.watch(&root, window, cx).map_err(|e| tracing::warn!("{}: no hot reload: {e:#}", self.binding.name)).ok();
                self.root = Some(root);
            }
            Err(e) => {
                self.error = Some(format!("{e:#}"));
                // No watcher without a loaded root: poll the folder instead, so
                // saving a fix reloads the page, as its error card promises.
                let stamp = tree_stamp(&dir);
                self._retry = Some(cx.spawn_in(window, async move |this, cx| loop {
                    cx.background_executor().timer(Duration::from_secs(1)).await;
                    let d = dir.clone();
                    if cx.background_executor().spawn(async move { tree_stamp(&d) }).await != stamp {
                        let _ = this.update_in(cx, |p, window, cx| p.load(window, cx));
                        break;
                    }
                }));
            }
        }
        cx.notify();
    }
}

impl Render for ModPage {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        if let Some(root) = &self.root {
            return div().size_full().child(root.clone()).into_any_element();
        }
        if self.loading {
            return v_flex().size_full().items_center().justify_center().child(ui::spinner("mod-loading", 18., t.dim)).into_any_element();
        }
        let dir = mods_dir().join(&self.binding.name);
        let err = self.error.clone().unwrap_or_default();
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .p(px(24.))
            .child(
                v_flex()
                    .max_w(px(640.))
                    .w_full()
                    .gap(px(12.))
                    .child(h_flex().gap(px(8.)).items_center().child(ui::icon("triangle-alert", 16., t.blocked)).child(div().text_size(px(14.)).font_weight(FontWeight::SEMIBOLD).child(format!("{} didn't load", titleize(&self.binding.name)))))
                    .child(
                        div()
                            .id("mod-error")
                            .max_h(px(320.))
                            .overflow_y_scroll()
                            .p(px(10.))
                            .rounded(px(6.))
                            .bg(t.card)
                            .border_1()
                            .border_color(t.border)
                            .font_family(crate::theme::MONO)
                            .text_size(px(11.5))
                            .text_color(t.muted)
                            .child(err),
                    )
                    .child(div().text_size(px(12.)).text_color(t.dim).child("Fix the file and save it, or reload. The page reloads by itself once it loads."))
                    .child(
                        h_flex()
                            .gap(px(8.))
                            .child(ui::primary("mod-reload", "Reload").icon("refresh-cw").on_click(cx.listener(|p, _, window, cx| p.load(window, cx))).render(&t))
                            .child(ui::button("mod-reveal", "Show in Finder").icon("folder-open").on_click(move |_, _, cx| cx.reveal_path(&dir)).render(&t)),
                    ),
            )
            .into_any_element()
    }
}

/// A page inside a server.
pub fn server_page(id: u32, ctx: Ctx, window: &mut Window, cx: &mut App) -> AnyView {
    let name = registry(cx).read(cx).get(id).map(|m| m.name.clone()).unwrap_or_default();
    let binding = Binding { name, server: Some((ctx.server.clone(), ctx.info.clone())), session: Some(ctx.session.clone()) };
    cx.new(|cx| ModPage::new(binding, window, cx)).into()
}

/// A page under Workspace.
pub fn workspace_page(name: String, window: &mut Window, cx: &mut App) -> Entity<ModPage> {
    cx.new(|cx| ModPage::new(Binding { name, server: None, session: None }, window, cx))
}

// ---------------------------------------------------------------- `when`

/// One script that runs every `when` test of the server mods and prints the
/// ids that pass: `===MODS===` then `<id> 0|1` lines.
pub fn when_script(reg: &Registry) -> Option<(String, Vec<u32>)> {
    let tests: Vec<(u32, String)> = reg.server_mods().filter_map(|m| m.when.clone().map(|w| (m.id, w))).collect();
    if tests.is_empty() {
        return None;
    }
    let mut s = String::from("echo ===MODS===\n");
    for (id, w) in &tests {
        s.push_str(&format!("if ( {w}\n) >/dev/null 2>&1 </dev/null; then echo \"{id} 1\"; else echo \"{id} 0\"; fi\n"));
    }
    Some((s, tests.into_iter().map(|t| t.0).collect()))
}

pub fn parse_when(out: &str) -> BTreeMap<u32, bool> {
    let body = out.split("===MODS===").nth(1).unwrap_or("");
    body.lines()
        .filter_map(|l| {
            let mut p = l.split_whitespace();
            Some((p.next()?.parse().ok()?, p.next()? == "1"))
        })
        .collect()
}

// ---------------------------------------------------------------- install, create, remove

pub fn check_folder(dir: &Path) -> Result<ModInfo, String> {
    if !dir.join("main.js").is_file() {
        return Err("This folder has no main.js, so it isn't a Rigs mod.".into());
    }
    let name = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let name = sanitize(&name);
    let m = read_mod(u32::MAX, name, dir.to_path_buf(), true);
    match &m.error {
        Some(e) => Err(e.clone()),
        None => Ok(m),
    }
}

pub fn sanitize(name: &str) -> String {
    let s: String = name.trim().trim_end_matches(".git").chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c.to_ascii_lowercase() } else { '-' }).collect();
    let s = s.trim_matches('-').to_owned();
    if s.is_empty() { "mod".into() } else { s.chars().take(64).collect() }
}

/// Copies a mod folder into the mods folder as `name` (replacing one there).
pub fn install_from(src: &Path, name: &str) -> std::io::Result<PathBuf> {
    let dest = mods_dir().join(name);
    if dest.exists() {
        trash(&dest)?;
    }
    copy_dir(src, &dest)?;
    Ok(dest)
}

fn copy_dir(src: &Path, dest: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dest)?;
    for e in std::fs::read_dir(src)? {
        let e = e?;
        let name = e.file_name();
        let n = name.to_string_lossy();
        if n == ".git" || n == "node_modules" || n == ".DS_Store" {
            continue;
        }
        let ty = e.file_type()?;
        if ty.is_dir() {
            copy_dir(&e.path(), &dest.join(&name))?;
        } else if ty.is_file() {
            std::fs::copy(e.path(), dest.join(&name))?;
        }
    }
    Ok(())
}

/// Moves a folder to the Trash (as Finder does, with Put Back), so a removed
/// mod can be restored. Never deletes outright.
pub fn trash(dir: &Path) -> std::io::Result<()> {
    use objc2_foundation::{NSFileManager, NSString, NSURL};
    let url = NSURL::fileURLWithPath(&NSString::from_str(&dir.to_string_lossy()));
    NSFileManager::defaultManager().trashItemAtURL_resultingItemURL_error(&url, None).map_err(|e| std::io::Error::other(e.localizedDescription().to_string()))
}

pub fn create(name: &str, title: &str, place: Place) -> std::io::Result<PathBuf> {
    let dir = mods_dir().join(name);
    if dir.exists() {
        return Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, format!("a mod called {name} already exists")));
    }
    std::fs::create_dir_all(&dir)?;
    let manifest = match place {
        Place::Server => json!({ "title": title, "icon": "puzzle", "place": "server", "description": "", "version": "0.1.0" }),
        Place::Workspace => json!({ "title": title, "icon": "puzzle", "place": "workspace", "description": "", "version": "0.1.0" }),
    };
    std::fs::write(dir.join("mod.json"), serde_json::to_string_pretty(&manifest).unwrap_or_default() + "\n")?;
    let main = match place {
        Place::Server => TEMPLATE_SERVER,
        Place::Workspace => TEMPLATE_WORKSPACE,
    };
    std::fs::write(dir.join("main.js"), main.replace("__TITLE__", title))?;
    Ok(dir)
}

const TEMPLATE_SERVER: &str = include_str!("../docs/mods/templates/server.js");
const TEMPLATE_WORKSPACE: &str = include_str!("../docs/mods/templates/workspace.js");

#[cfg(test)]
mod tests {
    use super::{Place, parse_when, read_mod, sanitize, titleize, valid_name};

    #[test]
    fn names_and_titles() {
        assert!(valid_name("craft-it_2"));
        assert!(!valid_name(".hidden") && !valid_name("a b") && !valid_name(""));
        assert_eq!(titleize("disk-usage"), "Disk Usage");
        assert_eq!(sanitize("My Mod.git"), "my-mod");
        assert_eq!(sanitize("https://x/y"), "https---x-y");
    }

    #[test]
    fn rigs_module_matches_its_declarations() {
        // Every function is declared in rigs.d.ts and every declaration exists;
        // a mismatch would stop mods from loading at all.
        super::module(super::Binding { name: "t".into(), server: None, session: None }).validate().expect("rigs module and rigs.d.ts agree");
    }

    #[test]
    fn types_match_the_slim_engine() {
        // Rigs builds the engine without fetch/WebSocket/crypto; the types
        // written for mod authors must not offer them.
        let d = herdr_shell::type_declarations(&herdr_shell::FrozenComponentRegistry::default());
        for gone in ["declare function fetch", "declare module \"websocket\"", "declare module \"crypto\"", "declare module \"zlib\""] {
            assert!(!d.contains(gone), "{gone}");
        }
        for kept in ["declare module \"path\"", "declare module \"url\"", "declare module \"buffer\"", "declare const process"] {
            assert!(d.contains(kept), "{kept}");
        }
    }

    #[test]
    fn templates_name_their_imports() {
        for t in [super::TEMPLATE_SERVER, super::TEMPLATE_WORKSPACE] {
            assert!(t.contains("from \"rigs\"") && t.contains("export default class") && t.contains("__TITLE__"));
        }
    }

    #[test]
    fn when_output() {
        let m = parse_when("junk\n===MODS===\n3 1\n4 0\n");
        assert_eq!(m.get(&3), Some(&true));
        assert_eq!(m.get(&4), Some(&false));
    }

    #[test]
    fn manifest() {
        let d = std::env::temp_dir().join(format!("rigs-mod-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&d);
        std::fs::write(d.join("main.js"), "").unwrap();
        std::fs::write(d.join("mod.json"), r#"{"title":"Apps","place":"workspace","when":"test -d /x"}"#).unwrap();
        let m = read_mod(1, "apps".into(), d.clone(), true);
        assert_eq!((m.title.as_str(), m.place, m.when.as_deref()), ("Apps", Place::Workspace, Some("test -d /x")));
        std::fs::write(d.join("mod.json"), "{ nope").unwrap();
        assert!(read_mod(1, "apps".into(), d.clone(), true).error.is_some());
        let _ = std::fs::remove_dir_all(d);
    }
}
