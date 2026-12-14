//! Script Directory: reusable shell scripts with `{{variables}}`, kept on
//! this Mac. Run one on any saved server (output streams back live) or use it
//! as a Cron Jobs command. Built-in scripts are read-only diagnostics; copy
//! one to change it.

use crate::model;
use crate::overlay;
use crate::ssh::{Session, StreamHandle, sh_quote};
use crate::store::{self, Server};
use crate::theme::{MONO, Theme, alpha};
use crate::ui::{self, Tone};
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_base::input::{Editor, EditorState, InputEvent, InputState};
use gpui_base::{h_flex, v_flex};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use uuid::Uuid;

// ---------------------------------------------------------------- model

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Script {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub tags: Vec<String>,
    pub body: String,
    /// Run as root (through sudo) by default.
    #[serde(default)]
    pub sudo: bool,
    #[serde(default)]
    pub created_at: i64,
    #[serde(skip)]
    pub builtin: bool,
    /// Built-in scripts that change the server say so.
    #[serde(skip)]
    pub changes: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Stat {
    pub runs: u32,
    pub last: Option<i64>,
}

#[derive(Default, Serialize, Deserialize)]
struct File {
    scripts: Vec<Script>,
    #[serde(default)]
    stats: HashMap<String, Stat>,
}

pub fn load_custom() -> Vec<Script> {
    store::load::<File>("scripts.json").scripts
}

fn save_file(f: &File) {
    store::save("scripts.json", f);
}

pub fn stats() -> HashMap<String, Stat> {
    store::load::<File>("scripts.json").stats
}

pub fn upsert(s: Script) {
    let mut f = store::load::<File>("scripts.json");
    match f.scripts.iter_mut().find(|x| x.id == s.id) {
        Some(x) => *x = s,
        None => f.scripts.push(s),
    }
    save_file(&f);
}

pub fn delete(id: &str) {
    let mut f = store::load::<File>("scripts.json");
    f.scripts.retain(|s| s.id != id);
    f.stats.remove(id);
    save_file(&f);
}

pub fn record_run(id: &str) {
    let mut f = store::load::<File>("scripts.json");
    let s = f.stats.entry(id.to_owned()).or_default();
    s.runs += 1;
    s.last = Some(store::now());
    save_file(&f);
}

/// Every script: the user's first, then the built-in ones.
pub fn all() -> Vec<Script> {
    let mut v = load_custom();
    v.extend(builtins());
    v
}

#[derive(Clone, Debug, PartialEq)]
pub struct Var {
    pub name: String,
    pub default: String,
}

fn var_re() -> regex::Regex {
    regex::Regex::new(r"\{\{\s*([A-Za-z_][A-Za-z0-9_]*)\s*(?:=([^}]*))?\}\}").unwrap()
}

/// The `{{name}}` / `{{name=default}}` placeholders, first default wins.
pub fn vars(body: &str) -> Vec<Var> {
    let mut out: Vec<Var> = vec![];
    // Comment lines don't count (they often explain the syntax itself).
    let code: String = body.lines().filter(|l| !l.trim_start().starts_with('#')).collect::<Vec<_>>().join("\n");
    for c in var_re().captures_iter(&code) {
        let name = c[1].to_owned();
        let default = c.get(2).map(|m| m.as_str().trim().to_owned()).unwrap_or_default();
        match out.iter_mut().find(|v| v.name == name) {
            Some(v) if v.default.is_empty() => v.default = default,
            Some(_) => {}
            None => out.push(Var { name, default }),
        }
    }
    out
}

/// Puts the values in. Values go in as typed (the script decides quoting).
pub fn fill(body: &str, values: &HashMap<String, String>) -> String {
    var_re()
        .replace_all(body, |c: &regex::Captures| {
            let name = &c[1];
            values.get(name).cloned().unwrap_or_else(|| c.get(2).map(|m| m.as_str().trim().to_owned()).unwrap_or_default())
        })
        .into_owned()
}

/// The script with every variable at its default.
pub fn with_defaults(body: &str) -> String {
    fill(body, &HashMap::new())
}

fn builtin(id: &str, name: &str, category: &str, description: &str, tags: &[&str], sudo: bool, changes: bool, body: &str) -> Script {
    Script {
        id: format!("builtin-{id}"),
        name: name.into(),
        description: description.into(),
        category: category.into(),
        tags: tags.iter().map(|t| t.to_string()).collect(),
        body: body.trim_start().into(),
        sudo,
        created_at: 0,
        builtin: true,
        changes,
    }
}

pub fn builtins() -> Vec<Script> {
    vec![
        builtin("disk", "Disk usage", "Storage", "Free and used space on every real filesystem.", &["disk", "storage"], false, false, "df -hT -x tmpfs -x devtmpfs -x squashfs -x overlay -x efivarfs 2>/dev/null || df -h\n"),
        builtin("bigdirs", "Largest folders", "Storage", "The biggest folders directly inside a path, on the same disk.", &["disk", "du"], true, false, "du -xh --max-depth=1 {{path=/var}} 2>/dev/null | sort -rh | head -n {{count=15}}\n"),
        builtin("bigfiles", "Largest files", "Storage", "Files above a size under a path, biggest first.", &["disk", "find"], true, false, "find {{path=/}} -xdev -type f -size +{{min_mb=100}}M -printf '%s\\t%p\\n' 2>/dev/null | sort -rn | head -n {{count=20}} | awk -F'\\t' '{ printf \"%8.1f MB  %s\\n\", $1/1048576, $2 }'\n"),
        builtin("inodes", "Inode usage", "Storage", "Inodes per filesystem. New files fail when they run out, even with space free.", &["disk", "inodes"], false, false, "df -i -x tmpfs -x devtmpfs -x squashfs -x overlay 2>/dev/null || df -i\n"),
        builtin("topmem", "Top processes by memory", "Processes", "The processes using the most memory.", &["memory", "ps"], false, false, "ps -eo pid,user,%mem,%cpu,rss,etime,comm --sort=-%mem | head -n {{count=15}}\n"),
        builtin("topcpu", "Top processes by CPU", "Processes", "The processes using the most CPU right now.", &["cpu", "ps"], false, false, "ps -eo pid,user,%cpu,%mem,etime,comm --sort=-%cpu | head -n {{count=15}}\n"),
        builtin("findproc", "Find a process", "Processes", "PID, CPU, memory and full command of processes matching a name.", &["ps", "process"], false, false, "ps -eo pid,user,%cpu,%mem,etime,args | awk 'NR == 1 || tolower($0) ~ tolower(\"{{name=nginx}}\")' | grep -v awk\n"),
        builtin("memory", "Memory and swap", "System", "Memory, swap and a few seconds of vmstat.", &["memory", "swap"], false, false, "free -h\necho\nvmstat 1 5\n"),
        builtin("ports", "Listening ports", "Network", "Every port something listens on, with the program (needs root for names).", &["network", "ports"], true, false, "ss -ltnup 2>/dev/null || netstat -ltnup 2>/dev/null\n"),
        builtin("http", "Check a URL", "Network", "HTTP status and timing of a URL, from the server.", &["http", "curl"], false, false, "curl -sS -o /dev/null --max-time 20 -w 'status %{http_code}  dns %{time_namelookup}s  connect %{time_connect}s  total %{time_total}s\\n' {{url=https://example.com}}\n"),
        builtin("tls", "TLS certificate expiry", "Network", "Who issued a site's certificate and when it expires.", &["tls", "ssl", "certificate"], false, false, "echo | openssl s_client -servername {{domain=example.com}} -connect {{domain=example.com}}:{{port=443}} 2>/dev/null | openssl x509 -noout -subject -issuer -dates\n"),
        builtin("failed", "Failed services", "Services", "systemd units in the failed state.", &["systemd", "services"], false, false, "systemctl --failed --no-pager --plain\n"),
        builtin("service", "Service status", "Services", "Status and the last log lines of one service.", &["systemd", "service"], false, false, "systemctl status {{service=nginx}} --no-pager -l | head -n 40\n"),
        builtin("errors", "Recent errors in the journal", "Logs", "Error-level journal entries since a time.", &["journal", "logs"], true, false, "journalctl -p err --since \"{{since=1 hour ago}}\" --no-pager | tail -n {{lines=100}}\n"),
        builtin("sshfail", "Failed SSH logins", "Security", "Failed passwords and unknown users trying SSH.", &["ssh", "security"], true, false, "journalctl -u ssh -u sshd --since \"{{since=24 hours ago}}\" --no-pager 2>/dev/null | grep -Ei 'failed password|invalid user' | tail -n {{lines=50}}\n"),
        builtin("logins", "Recent logins", "Security", "Who signed in recently and from where.", &["ssh", "last"], false, false, "last -a -n {{count=20}} 2>/dev/null | head -n {{count=20}}\n"),
        builtin("updates", "Pending updates", "System", "Packages with an update waiting (apt or dnf).", &["apt", "updates"], false, false, "if command -v apt >/dev/null 2>&1; then apt list --upgradable 2>/dev/null | tail -n +2; elif command -v dnf >/dev/null 2>&1; then dnf -q check-update; fi\n"),
        builtin("dockerdf", "Docker disk usage", "Docker", "Space used by images, containers, volumes and build cache.", &["docker", "disk"], true, false, "docker system df\n"),
        builtin("nginxt", "Test the nginx config", "Web", "Checks the nginx configuration without reloading anything.", &["nginx", "web"], true, false, "nginx -t\n"),
        builtin("journalvac", "Shrink the journal", "Maintenance", "Deletes old journal files until the journal is under a size. Changes the server.", &["journal", "cleanup"], true, true, "journalctl --disk-usage\njournalctl --vacuum-size={{size=500M}}\njournalctl --disk-usage\n"),
        builtin("aptclean", "Clear the apt cache", "Maintenance", "Removes downloaded package files apt no longer needs. Changes the server.", &["apt", "cleanup"], true, true, "du -sh /var/cache/apt/archives 2>/dev/null\napt-get autoclean -y\napt-get clean\ndu -sh /var/cache/apt/archives 2>/dev/null\n"),
    ]
}

// ---------------------------------------------------------------- running

/// Wraps a script so the server runs it from a temp file and prints the exit
/// code on a final marker line. Output and errors come back together.
pub fn runner(body: &str) -> String {
    use base64::Engine;
    let b = base64::engine::general_purpose::STANDARD.encode(body.as_bytes());
    format!("T=$(mktemp) || exit 1\nprintf '%s' {} | base64 -d > \"$T\"\nbash \"$T\" < /dev/null 2>&1\nrc=$?\nrm -f \"$T\"\nprintf '\\n__RIGS_EXIT__ %s\\n' \"$rc\"\n", sh_quote(&b))
}

/// Splits the exit marker off streamed output.
pub fn take_exit(out: &mut String) -> Option<i32> {
    let i = out.rfind("\n__RIGS_EXIT__ ")?;
    let code = out[i + 15..].trim().parse().ok()?;
    out.truncate(i);
    Some(code)
}

pub fn strip_ansi(s: &str) -> String {
    let re = regex::Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07]*\x07|\r").unwrap();
    re.replace_all(s, "").into_owned()
}

/// The live session of a connected server, if any.
pub fn live_session(cx: &App, id: Uuid) -> Option<Arc<Session>> {
    model::model(cx).read(cx).workspaces.get(&id).and_then(|w| w.read(cx).session())
}

// ---------------------------------------------------------------- page

#[derive(Clone, Copy, PartialEq, Eq)]
enum Sort {
    Recent,
    Name,
    Used,
}

pub struct ScriptsPage {
    search: Entity<InputState>,
    category: String,
    sort: Sort,
    show_builtin: bool,
    scripts: Vec<Script>,
    stats: HashMap<String, Stat>,
    _subs: Vec<Subscription>,
}

impl ScriptsPage {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = ui::input(window, cx, "Search name, category, description or tag", "");
        let sub = cx.subscribe(&search, |_, _, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Change) {
                cx.notify();
            }
        });
        ScriptsPage { search, category: String::new(), sort: Sort::Recent, show_builtin: true, scripts: all(), stats: stats(), _subs: vec![sub] }
    }

    pub fn reload(&mut self, cx: &mut Context<Self>) {
        self.scripts = all();
        self.stats = stats();
        cx.notify();
    }

    pub(crate) fn open_editor(&mut self, script: Option<Script>, window: &mut Window, cx: &mut Context<Self>) {
        let weak = cx.entity().downgrade();
        let categories = self.categories();
        let d = cx.new(|cx| ScriptEditor::new(script, categories, Rc::new(move |_, cx: &mut App| {
            let _ = weak.update(cx, |p, cx| p.reload(cx));
        }), window, cx));
        overlay::open_modal(cx, d.into());
    }

    fn duplicate(&mut self, s: &Script, cx: &mut Context<Self>) {
        let mut c = s.clone();
        c.id = Uuid::new_v4().to_string();
        c.name = format!("{} (copy)", s.name);
        c.builtin = false;
        c.changes = false;
        c.created_at = store::now();
        upsert(c);
        self.reload(cx);
        overlay::ok(cx, "Copied. Edit the copy to change it.");
    }

    fn confirm_delete(&mut self, s: &Script, cx: &mut Context<Self>) {
        let (id, weak) = (s.id.clone(), cx.entity().downgrade());
        overlay::confirm(cx, format!("Delete “{}”?", s.name), "The script is removed from this Mac. Cron jobs that used it keep their own copy of the command.", None, "Delete", true, move |_, cx| {
            delete(&id);
            let _ = weak.update(cx, |p, cx| p.reload(cx));
            overlay::ok(cx, "Script deleted");
        });
    }

    fn export(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let custom = load_custom();
        if custom.is_empty() {
            overlay::err(cx, "There are no scripts of your own to export yet.");
            return;
        }
        let dir = dirs::download_dir().or_else(dirs::home_dir).unwrap_or_default();
        let rx = cx.prompt_for_new_path(&dir, Some("rigs-scripts.json"));
        cx.spawn_in(window, async move |_, cx| {
            if let Ok(Ok(Some(path))) = rx.await {
                let text = serde_json::to_string_pretty(&custom).unwrap_or_default();
                let res = std::fs::write(&path, text + "\n");
                let _ = cx.update(|_, cx| match res {
                    Ok(()) => overlay::ok(cx, format!("Exported {} script{} to {}", custom.len(), if custom.len() == 1 { "" } else { "s" }, path.display())),
                    Err(e) => overlay::err(cx, format!("Could not write the file: {e}")),
                });
            }
        })
        .detach();
    }

    fn import(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions { files: true, directories: false, multiple: false, prompt: Some("Import".into()) });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else { return };
            let Some(path) = paths.first().cloned() else { return };
            let result = import_file(&path);
            let _ = this.update(cx, |p, cx| {
                match result {
                    Ok((added, skipped)) => overlay::ok(cx, format!("Imported {added} script{}{}", if added == 1 { "" } else { "s" }, if skipped > 0 { format!(", skipped {skipped} already here") } else { String::new() })),
                    Err(e) => overlay::err(cx, e),
                }
                p.reload(cx);
            });
        })
        .detach();
    }

    fn categories(&self) -> Vec<String> {
        let mut c: Vec<String> = self.scripts.iter().map(|s| s.category.clone()).filter(|c| !c.is_empty()).collect();
        c.sort();
        c.dedup();
        c
    }

    fn card(&self, t: &Theme, s: &Script, i: usize, cx: &mut Context<Self>) -> AnyElement {
        let vars = vars(&s.body);
        let stat = self.stats.get(&s.id).cloned().unwrap_or_default();
        let weak = cx.entity().downgrade();
        let mut items: Vec<(&'static str, String, bool, Rc<dyn Fn(&mut Window, &mut App)>)> = vec![];
        if !s.builtin {
            let (w, sc) = (weak.clone(), s.clone());
            items.push(("pencil", "Edit".into(), false, Rc::new(move |window, cx: &mut App| {
                let _ = w.update(cx, |p, cx| p.open_editor(Some(sc.clone()), window, cx));
            })));
        }
        {
            let (w, sc) = (weak.clone(), s.clone());
            items.push(("copy", if s.builtin { "Make a copy to edit".into() } else { "Duplicate".into() }, false, Rc::new(move |_, cx: &mut App| {
                let _ = w.update(cx, |p, cx| p.duplicate(&sc, cx));
            })));
        }
        {
            let body = s.body.clone();
            items.push(("clipboard-copy", "Copy script".into(), false, Rc::new(move |_, cx: &mut App| {
                cx.write_to_clipboard(ClipboardItem::new_string(body.clone()));
                overlay::ok(cx, "Script copied");
            })));
        }
        if !s.builtin {
            let (w, sc) = (weak.clone(), s.clone());
            items.push(("trash-2", "Delete".into(), true, Rc::new(move |_, cx: &mut App| {
                let _ = w.update(cx, |p, cx| p.confirm_delete(&sc, cx));
            })));
        }
        let tt = t.clone();
        let run = s.clone();
        let edit = s.clone();
        let (border, hover) = (t.subtle_border, t.border);
        let footer = match stat.last {
            Some(last) => format!("Ran {}× · {}", stat.runs, ui::ago(last)),
            None if s.builtin => "Built in · not run yet".into(),
            None => format!("Added {}", ui::ago(s.created_at)),
        };
        v_flex()
            .id(SharedString::from(format!("sc-{i}")))
            .min_w_0()
            .gap(px(8.))
            .p(px(14.))
            .rounded(px(10.))
            .border_1()
            .border_color(border)
            .bg(t.card)
            .hover(move |st| st.border_color(hover))
            .when(!s.builtin, |d| {
                d.cursor_pointer().on_click(cx.listener(move |p, e: &ClickEvent, window, cx| {
                    if e.click_count() >= 2 {
                        p.open_editor(Some(edit.clone()), window, cx);
                    }
                }))
            })
            .child(
                h_flex()
                    .gap(px(8.))
                    .items_start()
                    .child(v_flex().flex_1().min_w_0().gap(px(4.)).child(div().truncate().text_size(px(13.5)).font_weight(FontWeight::SEMIBOLD).child(s.name.clone())).child(
                        h_flex()
                            .gap(px(5.))
                            .flex_wrap()
                            .when(!s.category.is_empty(), |d| d.child(ui::pill(t, s.category.clone(), Tone::Accent)))
                            .when(s.builtin, |d| d.child(ui::pill(t, "Built in", Tone::Muted)))
                            .when(s.sudo, |d| d.child(ui::pill(t, "root", Tone::Warn)))
                            .when(s.changes, |d| d.child(ui::pill(t, "changes the server", Tone::Danger))),
                    ))
                    .child(ui::menu(t, format!("scm-{i}"), move |open| ui::icon_trigger(&tt, "ellipsis", open).into_any_element(), items)),
            )
            .child(div().h(px(34.)).overflow_hidden().text_size(px(12.)).line_height(px(17.)).text_color(t.muted).child(if s.description.is_empty() { "No description.".to_owned() } else { s.description.clone() }))
            .child(
                h_flex()
                    .h(px(20.))
                    .gap(px(5.))
                    .overflow_hidden()
                    .children(vars.iter().take(4).map(|v| div().flex_none().px(px(6.)).py(px(1.)).rounded(px(4.)).bg(alpha(t.accent, 0.1)).font_family(MONO).text_size(px(11.)).text_color(t.accent).child(format!("{{{{{}}}}}", v.name))))
                    .when(vars.len() > 4, |d| d.child(div().text_size(px(11.)).text_color(t.dim).child(format!("+{}", vars.len() - 4))))
                    .when(vars.is_empty(), |d| d.child(div().text_size(px(11.)).text_color(t.dim).child("No variables"))),
            )
            .child(
                h_flex()
                    .pt(px(6.))
                    .border_t_1()
                    .border_color(t.subtle_border)
                    .items_center()
                    .child(div().flex_1().text_size(px(11.5)).text_color(t.dim).child(footer))
                    .child(ui::button(SharedString::from(format!("run-{i}")), "Run").small().icon("play").on_click(move |_, window, cx| open_run(window, cx, run.clone(), None)).render(t)),
            )
            .into_any_element()
    }
}

/// Opens the run dialog for `script`, optionally on a given server.
pub fn open_run(window: &mut Window, cx: &mut App, script: Script, server: Option<Uuid>) {
    let d = cx.new(|cx| RunDialog::new(script, server, window, cx));
    overlay::open_modal(cx, d.into());
}

fn import_file(path: &std::path::Path) -> Result<(usize, usize), String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("Could not read the file: {e}"))?;
    let v: serde_json::Value = serde_json::from_str(&text).map_err(|_| "That file is not JSON exported from Rigs.".to_owned())?;
    let items = match v {
        serde_json::Value::Array(a) => a,
        serde_json::Value::Object(ref o) if o.contains_key("scripts") => o["scripts"].as_array().cloned().unwrap_or_default(),
        o @ serde_json::Value::Object(_) => vec![o],
        _ => return Err("That file has no scripts in it.".into()),
    };
    let existing = load_custom();
    let (mut added, mut skipped) = (0, 0);
    for it in items {
        let name = it.get("name").and_then(|v| v.as_str()).unwrap_or("").trim().to_owned();
        let body = it.get("body").or_else(|| it.get("script")).or_else(|| it.get("content")).and_then(|v| v.as_str()).unwrap_or("").to_owned();
        if name.is_empty() || body.trim().is_empty() {
            skipped += 1;
            continue;
        }
        if existing.iter().any(|s| s.name == name && s.body == body) {
            skipped += 1;
            continue;
        }
        let s = Script {
            id: Uuid::new_v4().to_string(),
            name,
            description: it.get("description").and_then(|v| v.as_str()).unwrap_or("").to_owned(),
            category: it.get("category").and_then(|v| v.as_str()).unwrap_or("").to_owned(),
            tags: it.get("tags").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default(),
            body,
            sudo: it.get("sudo").and_then(|v| v.as_bool()).unwrap_or(false),
            created_at: store::now(),
            builtin: false,
            changes: false,
        };
        upsert(s);
        added += 1;
    }
    if added == 0 && skipped == 0 {
        return Err("That file has no scripts in it.".into());
    }
    Ok((added, skipped))
}

impl Render for ScriptsPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        let q = ui::value(&self.search, cx).to_lowercase();
        let mut list: Vec<Script> = self
            .scripts
            .iter()
            .filter(|s| self.show_builtin || !s.builtin)
            .filter(|s| self.category.is_empty() || s.category == self.category)
            .filter(|s| {
                q.is_empty() || s.name.to_lowercase().contains(&q) || s.category.to_lowercase().contains(&q) || s.description.to_lowercase().contains(&q) || s.tags.iter().any(|t| t.to_lowercase().contains(&q))
            })
            .cloned()
            .collect();
        match self.sort {
            Sort::Recent => list.sort_by_key(|s| (s.builtin, -s.created_at)),
            Sort::Name => list.sort_by_key(|s| s.name.to_lowercase()),
            Sort::Used => list.sort_by_key(|s| std::cmp::Reverse(self.stats.get(&s.id).and_then(|x| x.last).unwrap_or(0))),
        }
        let custom = self.scripts.iter().filter(|s| !s.builtin).count();
        let mut cats: Vec<(String, String)> = vec![(String::new(), "All categories".into())];
        cats.extend(self.categories().into_iter().map(|c| (c.clone(), c)));
        let weak = cx.entity().downgrade();
        let toolbar = h_flex()
            .gap(px(8.))
            .items_center()
            .child(div().w(px(300.)).child(ui::text_field(&t, "sc-search", &self.search)))
            .child(ui::dropdown(&t, "sc-cat", None, cats, &self.category, {
                let w = weak.clone();
                move |v, _, cx| {
                    let _ = w.update(cx, |p, cx| {
                        p.category = v;
                        cx.notify();
                    });
                }
            }))
            .child(ui::dropdown(&t, "sc-sort", Some("sort"), vec![(Sort::Recent, "Last added".into()), (Sort::Name, "Name".into()), (Sort::Used, "Last run".into())], &self.sort, {
                let w = weak.clone();
                move |v, _, cx| {
                    let _ = w.update(cx, |p, cx| {
                        p.sort = v;
                        cx.notify();
                    });
                }
            }))
            .child(div().flex_1())
            .child(h_flex().gap(px(8.)).items_center().child(ui::toggle(&t, "sc-builtin", self.show_builtin, cx.listener(|p, _, _, cx| {
                p.show_builtin = !p.show_builtin;
                cx.notify();
            }))).child(div().text_size(px(12.5)).text_color(t.muted).child("Built-in scripts")));
        let body: AnyElement = if list.is_empty() {
            if q.is_empty() && custom == 0 && !self.show_builtin {
                ui::empty_state(&t, "file-code", "No scripts of your own yet", "Write a script once, with {{variables}} for the parts that change, then run it on any server or schedule it in Cron Jobs.", vec![
                    ui::primary("sc-first", "New script").icon("plus").on_click(cx.listener(|p, _, window, cx| p.open_editor(None, window, cx))).render(&t).into_any_element(),
                ])
                .into_any_element()
            } else {
                ui::empty_state(&t, "search", "No scripts match", "Try another word or category.", vec![]).into_any_element()
            }
        } else {
            div().grid().grid_cols(3).gap(px(12.)).children(list.iter().enumerate().map(|(i, s)| self.card(&t, s, i, cx))).into_any_element()
        };
        let header = ui::page_header(
            &t,
            "Script Directory",
            Some(format!("{} of your own · {} built in. Run them on any server, or schedule them in Cron Jobs.", custom, self.scripts.len() - custom).into()),
            vec![
                ui::button("sc-import", "Import").icon("download").on_click(cx.listener(|p, _, window, cx| p.import(window, cx))).render(&t).into_any_element(),
                ui::button("sc-export", "Export").icon("upload").disabled(custom == 0).tooltip(if custom == 0 { "Nothing of your own to export yet" } else { "Save your scripts to a JSON file" }).on_click(cx.listener(|p, _, window, cx| p.export(window, cx))).render(&t).into_any_element(),
                ui::primary("sc-new", "New script").icon("plus").on_click(cx.listener(|p, _, window, cx| p.open_editor(None, window, cx))).render(&t).into_any_element(),
            ],
        );
        div().id("scripts-scroll").size_full().overflow_y_scroll().child(v_flex().px(px(28.)).py(px(24.)).gap(px(18.)).child(header).child(toolbar).child(body))
    }
}

// ---------------------------------------------------------------- editor

type Saved = Rc<dyn Fn(&mut Window, &mut App)>;

struct ScriptEditor {
    id: Option<String>,
    created_at: i64,
    name: Entity<InputState>,
    category: Entity<InputState>,
    description: Entity<InputState>,
    tags: Entity<InputState>,
    body: Option<Entity<EditorState>>,
    pending_body: Option<String>,
    sudo: bool,
    categories: Vec<String>,
    error: Option<String>,
    on_saved: Saved,
    _subs: Vec<Subscription>,
}

impl ScriptEditor {
    fn new(script: Option<Script>, categories: Vec<String>, on_saved: Saved, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let s = script.clone().unwrap_or(Script { id: String::new(), name: String::new(), description: String::new(), category: String::new(), tags: vec![], body: "#!/bin/bash\n\n".into(), sudo: false, created_at: store::now(), builtin: false, changes: false });
        let name = ui::input(window, cx, "Restart the queue worker", &s.name);
        let category = ui::input(window, cx, "Maintenance", &s.category);
        let description = ui::input(window, cx, "What it does, in a sentence", &s.description);
        let tags = ui::input(window, cx, "comma, separated", &s.tags.join(", "));
        name.update(cx, |n, cx| n.focus(window, cx));
        let mut subs = vec![];
        for i in [&name, &category] {
            subs.push(cx.subscribe(i, |d: &mut Self, _, ev: &InputEvent, cx| {
                if matches!(ev, InputEvent::Change) {
                    d.error = None;
                    cx.notify();
                }
            }));
        }
        ScriptEditor { id: script.map(|s| s.id), created_at: s.created_at, name, category, description, tags, body: None, pending_body: Some(s.body), sudo: s.sudo, categories, error: None, on_saved, _subs: subs }
    }

    fn ensure_body(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(text) = self.pending_body.take() else { return };
        let t = ui::t(cx);
        let state = cx.new(|cx| {
            let mut s = EditorState::new(window, cx).line_number(true).soft_wrap(false).default_value(text);
            s.set_editor_style(ui::editor_style(&t));
            s
        });
        self._subs.push(cx.subscribe(&state, |_: &mut Self, _, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Change) {
                cx.notify();
            }
        }));
        self.body = Some(state);
    }

    fn body_text(&self, cx: &App) -> String {
        self.body.as_ref().map(|b| b.read(cx).value().to_string()).unwrap_or_default()
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = ui::value(&self.name, cx).trim().to_owned();
        let body = self.body_text(cx);
        if name.is_empty() {
            self.error = Some("Give the script a name.".into());
            cx.notify();
            return;
        }
        if body.lines().all(|l| l.trim().is_empty() || l.trim_start().starts_with('#')) {
            self.error = Some("The script has no commands yet.".into());
            cx.notify();
            return;
        }
        let s = Script {
            id: self.id.clone().unwrap_or_else(|| Uuid::new_v4().to_string()),
            name,
            description: ui::value(&self.description, cx).trim().to_owned(),
            category: ui::value(&self.category, cx).trim().to_owned(),
            tags: ui::value(&self.tags, cx).split(',').map(|t| t.trim().to_owned()).filter(|t| !t.is_empty()).collect(),
            body,
            sudo: self.sudo,
            created_at: self.created_at,
            builtin: false,
            changes: false,
        };
        let new = self.id.is_none();
        upsert(s);
        overlay::close_modal(cx);
        overlay::ok(cx, if new { "Script saved" } else { "Script updated" });
        (self.on_saved)(window, cx);
    }
}

impl Render for ScriptEditor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.ensure_body(window, cx);
        let t = ui::t(cx);
        let body = self.body_text(cx);
        let vs = vars(&body);
        let cat_q = ui::value(&self.category, cx).to_lowercase();
        // Always the same chips (no layout jump); the chosen one is highlighted.
        let suggestions: Vec<String> = self.categories.iter().take(8).cloned().collect();
        let cat_input = self.category.clone();
        let editor: AnyElement = match &self.body {
            Some(b) => div().h(px(260.)).rounded(px(6.)).border_1().border_color(t.border).bg(t.rail).overflow_hidden().font_family(MONO).text_size(px(12.)).child(Editor::new(b)).into_any_element(),
            None => div().h(px(260.)).into_any_element(),
        };
        let content = v_flex()
            .gap(px(12.))
            .child(h_flex().gap(px(12.)).child(div().flex_1().child(ui::field(&t, "Name", true, ui::text_field(&t, "se-name", &self.name)))).child(div().w(px(200.)).child(ui::field(&t, "Category", false, ui::text_field(&t, "se-cat", &self.category)))))
            .when(!suggestions.is_empty(), |d| {
                d.child(h_flex().gap(px(5.)).flex_wrap().child(div().text_size(px(11.5)).text_color(t.dim).child("Categories:")).children(suggestions.into_iter().enumerate().map(|(i, c)| {
                    let ci = cat_input.clone();
                    let hover = t.hover;
                    let label = c.clone();
                    let on = c.to_lowercase() == cat_q;
                    div()
                        .id(("se-sug", i))
                        .px(px(7.))
                        .py(px(1.))
                        .rounded(px(5.))
                        .border_1()
                        .border_color(if on { alpha(t.accent, 0.6) } else { t.subtle_border })
                        .bg(if on { alpha(t.accent, 0.14) } else { t.control })
                        .text_color(if on { t.accent } else { t.foreground })
                        .text_size(px(11.5))
                        .cursor_pointer()
                        .hover(move |s| s.bg(hover))
                        .on_click(move |_, window, cx| ci.update(cx, |s, cx| s.set_value(c.clone(), window, cx)))
                        .child(label)
                })))
            })
            .child(ui::field(&t, "Description", false, ui::text_field(&t, "se-desc", &self.description)))
            .child(ui::field(&t, "Script", true, editor))
            .child(
                h_flex()
                    .gap(px(6.))
                    .flex_wrap()
                    .items_center()
                    .child(div().text_size(px(11.5)).text_color(t.dim).child(if vs.is_empty() { "No variables. Write {{name}} or {{name=default}} where a value goes.".to_owned() } else { "Variables:".to_owned() }))
                    .children(vs.iter().map(|v| {
                        div().px(px(6.)).py(px(1.)).rounded(px(4.)).bg(alpha(t.accent, 0.1)).font_family(MONO).text_size(px(11.)).text_color(t.accent).child(if v.default.is_empty() { v.name.clone() } else { format!("{} = {}", v.name, v.default) })
                    })),
            )
            .child(h_flex().gap(px(16.)).items_center().child(div().flex_1().child(ui::field(&t, "Tags", false, ui::text_field(&t, "se-tags", &self.tags)))).child(
                h_flex().pt(px(18.)).gap(px(8.)).items_center().child(ui::toggle(&t, "se-sudo", self.sudo, cx.listener(|d, _, _, cx| {
                    d.sudo = !d.sudo;
                    cx.notify();
                }))).child(div().text_size(px(12.5)).child("Run as root by default")),
            ));
        let footer = vec![
            div().flex_1().text_size(px(11.5)).text_color(t.danger).child(self.error.clone().unwrap_or_default()).into_any_element(),
            ui::button("se-cancel", "Cancel").on_click(|_, _, cx| overlay::close_modal(cx)).render(&t).into_any_element(),
            ui::primary("se-save", if self.id.is_some() { "Save changes" } else { "Save script" }).icon("check").on_click(cx.listener(|d, _, window, cx| d.save(window, cx))).render(&t).into_any_element(),
        ];
        overlay::frame(&t, if self.id.is_some() { "Edit script" } else { "New script" }, 680., content, footer)
    }
}

// ---------------------------------------------------------------- run

#[derive(Clone, PartialEq)]
enum Phase {
    Ready,
    Connecting,
    Running,
    Done(i32),
    Stopped,
    Failed(String),
}

pub struct RunDialog {
    script: Script,
    servers: Vec<Server>,
    server: Option<Uuid>,
    inputs: Vec<(Var, Entity<InputState>)>,
    sudo: bool,
    phase: Phase,
    output: String,
    session: Option<Arc<Session>>,
    stream: Option<StreamHandle>,
    scroll: ScrollHandle,
    last_len: usize,
    error: Option<String>,
    _rx: Option<Task<()>>,
}

impl RunDialog {
    fn new(script: Script, server: Option<Uuid>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut servers = model::model(cx).read(cx).servers.clone();
        servers.sort_by_key(|s| s.name.to_lowercase());
        let connected: Vec<Uuid> = model::model(cx).read(cx).workspaces.keys().copied().collect();
        let server = server.or_else(|| servers.iter().find(|s| connected.contains(&s.id)).map(|s| s.id)).or_else(|| servers.first().map(|s| s.id));
        let inputs: Vec<(Var, Entity<InputState>)> = vars(&script.body).into_iter().map(|v| {
            let i = ui::input(window, cx, &v.default, &v.default);
            (v, i)
        }).collect();
        if let Some((_, i)) = inputs.first() {
            i.update(cx, |s, cx| s.focus(window, cx));
        }
        let sudo = script.sudo;
        RunDialog { script, servers, server, inputs, sudo, phase: Phase::Ready, output: String::new(), session: None, stream: None, scroll: ScrollHandle::new(), last_len: 0, error: None, _rx: None }
    }

    fn final_script(&self, cx: &App) -> String {
        let values: HashMap<String, String> = self.inputs.iter().map(|(v, i)| (v.name.clone(), ui::value(i, cx).trim().to_owned())).collect();
        fill(&self.script.body, &values)
    }

    fn start(&mut self, cx: &mut Context<Self>) {
        if matches!(self.phase, Phase::Connecting | Phase::Running) {
            return;
        }
        if let Some((v, _)) = self.inputs.iter().find(|(_, i)| ui::value(i, cx).trim().is_empty()) {
            self.error = Some(format!("Fill in {}.", v.name));
            cx.notify();
            return;
        }
        let Some(id) = self.server else {
            self.error = Some("Pick a server.".into());
            cx.notify();
            return;
        };
        self.error = None;
        self.output.clear();
        self.last_len = 0;
        let live = live_session(cx, id).filter(|s| s.is_alive());
        match live.or_else(|| self.session.clone().filter(|s| s.server.id == id && s.is_alive())) {
            Some(s) => self.with_session(s, cx),
            None => {
                let Some(server) = self.servers.iter().find(|s| s.id == id).cloned() else { return };
                self.phase = Phase::Connecting;
                cx.notify();
                crate::remote::run(cx, move || Session::connect(server), |d: &mut Self, r, cx| match r {
                    Ok(s) => {
                        d.session = Some(s.clone());
                        d.with_session(s, cx);
                    }
                    Err(e) => d.phase = Phase::Failed(format!("{e:#}")),
                })
                .detach();
            }
        }
    }

    fn with_session(&mut self, s: Arc<Session>, cx: &mut Context<Self>) {
        if self.sudo {
            self.phase = Phase::Connecting;
            cx.notify();
            crate::sections::ensure_sudo(cx, &s.clone(), move |d: &mut Self, ok, cx| {
                if ok {
                    d.stream_on(s.clone(), cx);
                } else {
                    d.phase = Phase::Failed("sudo is not available for this account, so the script can't run as root. Turn off “Run as root” or add a sudo password.".into());
                    cx.notify();
                }
            });
        } else {
            self.stream_on(s, cx);
        }
    }

    fn stream_on(&mut self, s: Arc<Session>, cx: &mut Context<Self>) {
        let script = runner(&self.final_script(cx));
        let (tx, rx) = async_channel::unbounded::<String>();
        match s.stream(&script, self.sudo, move |c| tx.send_blocking(c.to_owned()).is_ok()) {
            Ok(h) => self.stream = Some(h),
            Err(e) => {
                self.phase = Phase::Failed(format!("{e:#}"));
                cx.notify();
                return;
            }
        }
        record_run(&self.script.id);
        self.phase = Phase::Running;
        cx.notify();
        self._rx = Some(cx.spawn(async move |this, cx| {
            while let Ok(mut chunk) = rx.recv().await {
                while let Ok(more) = rx.try_recv() {
                    chunk.push_str(&more);
                }
                if this.update(cx, |d, cx| {
                    d.output.push_str(&strip_ansi(&chunk));
                    // Done as soon as the exit line arrives; the close can lag.
                    if d.phase == Phase::Running && d.output.ends_with('\n') && d.output.contains("\n__RIGS_EXIT__ ") {
                        if let Some(code) = take_exit(&mut d.output) {
                            d.phase = Phase::Done(code);
                            d.stream = None;
                        }
                    }
                    if d.output.len() > 1_000_000 {
                        let cut = d.output.len() - 800_000;
                        let cut = (cut..d.output.len()).find(|i| d.output.is_char_boundary(*i)).unwrap_or(cut);
                        d.output.drain(..cut);
                    }
                    cx.notify();
                }).is_err() {
                    return;
                }
                cx.background_executor().timer(std::time::Duration::from_millis(60)).await;
            }
            let _ = this.update(cx, |d, cx| {
                d.stream = None;
                if d.phase == Phase::Running {
                    d.phase = match take_exit(&mut d.output) {
                        Some(code) => Phase::Done(code),
                        None if d.output.to_lowercase().contains("a password is required") => Phase::Failed("sudo wants a password. Run it once from the server's terminal or turn off “Run as root”.".into()),
                        None => Phase::Failed("The connection closed before the script finished.".into()),
                    };
                }
                cx.notify();
            });
        }));
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        self.stream.take();
        self._rx.take();
        self.phase = Phase::Stopped;
        cx.notify();
    }
}

impl Render for RunDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        if self.output.len() != self.last_len {
            self.last_len = self.output.len();
            self.scroll.scroll_to_bottom();
        }
        let weak = cx.entity().downgrade();
        let busy = matches!(self.phase, Phase::Connecting | Phase::Running);
        let opts: Vec<(Option<Uuid>, String)> = self.servers.iter().map(|s| {
            let live = live_session(cx, s.id).is_some();
            (Some(s.id), if live { format!("{}  ·  connected", s.name) } else { s.name.clone() })
        }).collect();
        let server_pick = ui::dropdown(&t, "rd-server", Some("on"), opts, &self.server, {
            let w = weak.clone();
            move |v, _, cx| {
                let _ = w.update(cx, |d, cx| {
                    d.server = v;
                    cx.notify();
                });
            }
        });
        let status: AnyElement = match &self.phase {
            Phase::Ready => div().text_size(px(12.)).text_color(t.dim).child("Ready").into_any_element(),
            Phase::Connecting => h_flex().gap(px(6.)).items_center().child(ui::spinner("rd-conn", 12., t.dim)).child(div().text_size(px(12.)).text_color(t.muted).child("Connecting…")).into_any_element(),
            Phase::Running => h_flex().gap(px(6.)).items_center().child(ui::spinner("rd-run", 12., t.accent)).child(div().text_size(px(12.)).text_color(t.accent).child("Running")).into_any_element(),
            Phase::Done(0) => h_flex().gap(px(6.)).items_center().child(ui::icon("circle-check", 13., t.success)).child(div().text_size(px(12.)).text_color(t.success).child("Finished · exit 0")).into_any_element(),
            Phase::Done(c) => h_flex().gap(px(6.)).items_center().child(ui::icon("circle-x", 13., t.danger)).child(div().text_size(px(12.)).text_color(t.danger).child(format!("Failed · exit {c}"))).into_any_element(),
            Phase::Stopped => h_flex().gap(px(6.)).items_center().child(ui::icon("square", 12., t.warn)).child(div().text_size(px(12.)).text_color(t.warn).child("Stopped")).into_any_element(),
            Phase::Failed(e) => div().text_size(px(12.)).text_color(t.danger).child(e.clone()).into_any_element(),
        };
        let show_output = !matches!(self.phase, Phase::Ready) || !self.output.is_empty();
        let preview = self.final_script(cx);
        let content = v_flex()
            .gap(px(12.))
            .child(div().text_size(px(12.5)).line_height(px(18.)).text_color(t.muted).child(if self.script.description.is_empty() { "Runs this script on the server and shows its output.".to_owned() } else { self.script.description.clone() }))
            .when(self.script.changes, |d| d.child(ui::notice(&t, Tone::Warn, "triangle-alert", "This script changes the server.", None)))
            .child(
                h_flex()
                    .gap(px(12.))
                    .items_center()
                    .child(server_pick)
                    .child(h_flex().gap(px(8.)).items_center().child(ui::toggle(&t, "rd-sudo", self.sudo, cx.listener(|d, _, _, cx| {
                        if !matches!(d.phase, Phase::Connecting | Phase::Running) {
                            d.sudo = !d.sudo;
                            cx.notify();
                        }
                    }))).child(div().text_size(px(12.5)).child("Run as root")))
                    .child(div().flex_1())
                    .child(status),
            )
            .when(!self.inputs.is_empty(), |d| {
                d.child(div().grid().grid_cols(2).gap(px(10.)).children(self.inputs.iter().map(|(v, i)| ui::field(&t, &v.name, true, ui::mono_field(&t, SharedString::from(format!("rd-v-{}", v.name)), i)))))
            })
            .when(!show_output, |d| d.child(div().id("rd-prev").max_h(px(220.)).overflow_y_scroll().px(px(12.)).py(px(10.)).rounded(px(6.)).bg(t.rail).border_1().border_color(t.subtle_border).font_family(MONO).text_size(px(11.5)).line_height(px(17.)).text_color(t.muted).child(preview)))
            .when(show_output, |d| {
                d.child(
                    div()
                        .id("rd-out")
                        .h(px(320.))
                        .overflow_y_scroll()
                        .track_scroll(&self.scroll)
                        .px(px(12.))
                        .py(px(10.))
                        .rounded(px(6.))
                        .bg(t.canvas)
                        .border_1()
                        .border_color(t.subtle_border)
                        .font_family(MONO)
                        .text_size(px(11.5))
                        .line_height(px(17.))
                        .text_color(t.foreground)
                        .child(if self.output.trim().is_empty() && self.phase == Phase::Running { "Waiting for output…".to_owned() } else if self.output.trim().is_empty() { "(no output)".to_owned() } else { self.output.trim_end().to_owned() }),
                )
            });
        let out = self.output.clone();
        let mut footer = vec![div().flex_1().text_size(px(11.5)).text_color(t.danger).child(self.error.clone().unwrap_or_default()).into_any_element()];
        if show_output && !self.output.is_empty() {
            footer.push(ui::button("rd-copy", "Copy output").icon("clipboard-copy").on_click(move |_, _, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(out.clone()));
                overlay::ok(cx, "Output copied");
            }).render(&t).into_any_element());
        }
        footer.push(ui::button("rd-close", "Close").on_click(|_, _, cx| overlay::close_modal(cx)).render(&t).into_any_element());
        footer.push(if busy {
            ui::button("rd-stop", "Stop").icon("square").kind(ui::Kind::Danger).disabled(self.phase == Phase::Connecting).on_click(cx.listener(|d, _, _, cx| d.stop(cx))).render(&t).into_any_element()
        } else {
            ui::primary("rd-go", if show_output { "Run again" } else { "Run" }).icon("play").on_click(cx.listener(|d, _, _, cx| d.start(cx))).render(&t).into_any_element()
        });
        overlay::frame(&t, format!("Run “{}”", self.script.name), 720., content, footer)
    }
}

#[cfg(test)]
mod tests {
    use super::{builtins, fill, runner, take_exit, vars, Var};
    use std::collections::HashMap;

    #[test]
    fn variables() {
        let b = "du -h {{path=/var}} | head -n {{ count = 15 }}; echo {{path}} {{who}}";
        assert_eq!(vars(b), vec![Var { name: "path".into(), default: "/var".into() }, Var { name: "count".into(), default: "15".into() }, Var { name: "who".into(), default: "".into() }]);
        let mut v = HashMap::new();
        v.insert("path".to_string(), "/srv".to_string());
        assert_eq!(fill(b, &v), "du -h /srv | head -n 15; echo /srv ");
        assert_eq!(fill("{{ x=1 }}", &HashMap::new()), "1");
        assert!(vars("# use {{name}} here\necho hi").is_empty());
    }

    #[test]
    fn exit_marker() {
        let mut out = "line\nmore\n\n__RIGS_EXIT__ 3\n".to_string();
        assert_eq!(take_exit(&mut out), Some(3));
        assert_eq!(out, "line\nmore\n");
        assert!(runner("echo 'hi'").contains("base64 -d"));
    }

    #[test]
    fn builtins_are_well_formed() {
        let b = builtins();
        let mut ids: Vec<&str> = b.iter().map(|s| s.id.as_str()).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), b.len());
        for s in &b {
            assert!(!s.name.is_empty() && !s.body.trim().is_empty(), "{}", s.id);
            for v in vars(&s.body) {
                assert!(!v.default.is_empty(), "{} {{{{{}}}}} needs a default", s.id, v.name);
            }
        }
    }
}

#[cfg(test)]
mod live {
    use crate::testkit::session;

    #[test]
    #[ignore]
    fn live_scripts_run() {
        let Some(s) = session() else { return };
        // Every read-only built-in runs with its defaults and reports an exit code.
        for sc in super::builtins().into_iter().filter(|b| !b.changes) {
            let mut out = s.exec(&super::runner(&super::with_defaults(&sc.body))).unwrap().stdout;
            let code = super::take_exit(&mut out);
            assert!(code.is_some(), "{}: no exit marker\n{out}", sc.id);
        }
        let mut out = s.exec(&super::runner("echo out; echo err >&2; exit 7")).unwrap().stdout;
        assert_eq!(super::take_exit(&mut out), Some(7));
        assert!(out.contains("out") && out.contains("err"));
        // Streaming with sudo.
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        let _h = s.stream(&super::runner("id -un"), true, move |c| tx.send(c.to_owned()).is_ok()).unwrap();
        let mut all = String::new();
        while let Ok(c) = rx.recv_timeout(std::time::Duration::from_secs(10)) {
            all.push_str(&c);
            if all.contains("__RIGS_EXIT__") {
                break;
            }
        }
        assert_eq!(super::take_exit(&mut all), Some(0));
        assert_eq!(all.trim(), "root");
        s.disconnect();
    }
}

