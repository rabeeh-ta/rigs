//! Workspace → Mods: the installed mods, turning them on and off, installing
//! from a folder or Git, and starting a new one from a template.

use crate::model::{self, HomePage, Route};
use crate::mods::{self, ModInfo, Place};
use crate::overlay;
use crate::theme::{MONO, Theme, alpha};
use crate::ui::{self, Tone};
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_base::input::InputState;
use gpui_base::{h_flex, v_flex};
use std::path::{Path, PathBuf};
use std::rc::Rc;

pub struct ModsPage {
    _sub: Subscription,
}

impl ModsPage {
    pub fn new(_window: &mut Window, cx: &mut Context<Self>) -> Self {
        let sub = cx.observe(&mods::registry(cx), |_, _, cx| cx.notify());
        ModsPage { _sub: sub }
    }

    pub fn install_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions { files: false, directories: true, multiple: false, prompt: Some("Install".into()) });
        cx.spawn_in(window, async move |_, cx| {
            let Ok(Ok(Some(paths))) = rx.await else { return };
            let Some(path) = paths.first().cloned() else { return };
            let _ = cx.update(|_, cx| confirm_install(cx, path, None));
        })
        .detach();
    }

    pub fn open_new(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let v = cx.new(|cx| NewModDialog::new(window, cx));
        overlay::open_modal(cx, v.into());
    }

    pub fn open_git(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let v = cx.new(|cx| GitDialog::new(window, cx));
        overlay::open_modal(cx, v.into());
    }

    fn row(&self, t: &Theme, m: &ModInfo, _cx: &mut Context<Self>) -> AnyElement {
        let name = m.name.clone();
        let on = m.enabled;
        let place = match m.place {
            Place::Server => "Inside servers",
            Place::Workspace => "Workspace",
        };
        let dir = m.dir.clone();
        let mut items: Vec<(&'static str, String, bool, Rc<dyn Fn(&mut Window, &mut App)>)> = vec![];
        if m.place == Place::Workspace && on && m.error.is_none() {
            let id = m.id;
            items.push(("arrow-up-right", "Open".into(), false, Rc::new(move |_, cx| model::go(cx, Route::Home(HomePage::Mod(id))))));
        }
        let main = dir.join("main.js");
        items.push(("folder-open", "Show in Finder".into(), false, Rc::new(move |_, cx| cx.reveal_path(&main))));
        let id = m.id;
        items.push(("refresh-cw", "Reload open pages".into(), false, Rc::new(move |_, cx| {
            mods::drop_pages(cx, id);
            overlay::ok(cx, "Reloaded");
        })));
        let (title, rdir) = (m.title.clone(), dir.clone());
        items.push(("trash-2", "Remove…".into(), true, Rc::new(move |_, cx| confirm_remove(cx, title.clone(), rdir.clone()))));
        let toggle_name = name.clone();
        h_flex()
            .px(px(14.))
            .py(px(12.))
            .gap(px(14.))
            .items_start()
            .child(
                div()
                    .size(px(34.))
                    .flex_none()
                    .rounded(px(8.))
                    .bg(if on { alpha(t.accent, 0.12) } else { t.control })
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(svg().path(m.icon_path()).size(px(17.)).text_color(if on { t.accent } else { t.dim })),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(3.))
                    .child(
                        h_flex()
                            .gap(px(8.))
                            .items_center()
                            .child(div().text_size(px(13.5)).font_weight(FontWeight::SEMIBOLD).text_color(if on { t.foreground } else { t.muted }).child(m.title.clone()))
                            .when(!m.version.is_empty(), |d| d.child(div().text_size(px(11.)).font_family(MONO).text_color(t.dim).child(format!("v{}", m.version))))
                            .child(ui::pill(t, place, Tone::Muted))
                            .when(!on, |d| d.child(ui::pill(t, "Off", Tone::Muted))),
                    )
                    .child(match &m.error {
                        Some(e) => div().text_size(px(12.)).text_color(t.danger).child(e.clone()),
                        None => div().text_size(px(12.)).text_color(t.muted).child(if m.description.is_empty() { "No description.".to_owned() } else { m.description.clone() }),
                    })
                    .child(
                        h_flex()
                            .gap(px(10.))
                            .text_size(px(11.))
                            .font_family(MONO)
                            .text_color(t.dim)
                            .child(format!("mods/{}", m.name))
                            .when_some(m.when.clone(), |d, w| d.child(div().min_w_0().truncate().child(format!("shows where: {w}"))))
                            .when(!m.author.is_empty(), |d| d.child(format!("by {}", m.author))),
                    ),
            )
            .child(
                h_flex()
                    .flex_none()
                    .gap(px(10.))
                    .items_center()
                    .child(ui::toggle(t, SharedString::from(format!("mod-on-{name}")), on, move |_, _, cx| mods::set_enabled(cx, &toggle_name, !on)))
                    .child(ui::menu(t, format!("mod-menu-{name}"), {
                        let t = t.clone();
                        move |open| ui::icon_trigger(&t, "ellipsis", open).into_any_element()
                    }, items)),
            )
            .into_any_element()
    }
}

impl Render for ModsPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        let reg = mods::registry(cx);
        let (list, runtime_error) = {
            let r = reg.read(cx);
            (r.mods.clone(), r.runtime_error.clone())
        };
        let install_items: Vec<(&'static str, String, bool, Rc<dyn Fn(&mut Window, &mut App)>)> = {
            let me = cx.entity().downgrade();
            let me2 = me.clone();
            vec![
                ("folder-open", "From a folder…".into(), false, Rc::new(move |window, cx| {
                    let _ = me.update(cx, |p, cx| p.install_folder(window, cx));
                })),
                ("git-branch", "From Git…".into(), false, Rc::new(move |window, cx| {
                    let _ = me2.update(cx, |p, cx| p.open_git(window, cx));
                })),
            ]
        };
        let header = ui::page_header(
            &t,
            "Mods",
            Some("Add your own pages to Rigs, inside each server or here under Workspace. A mod is a folder of JavaScript; saving it reloads the page.".into()),
            vec![
                ui::button("mods-folder", "Open folder").icon("folder-open").on_click(|_, _, cx| cx.reveal_path(&mods::mods_dir().join("AGENTS.md"))).render(&t).into_any_element(),
                ui::menu(&t, "mods-install", {
                    let t = t.clone();
                    move |_open| ui::button("mods-install-btn", "Install").icon("download").trigger().render(&t).into_any_element()
                }, install_items)
                .into_any_element(),
                ui::primary("mods-new", "New mod").icon("plus").on_click(cx.listener(|p, _, window, cx| p.open_new(window, cx))).render(&t).into_any_element(),
            ],
        );
        let body: AnyElement = if list.is_empty() {
            ui::empty_state(
                &t,
                "puzzle",
                "No mods yet",
                "Start from a working example with New mod, or install one someone shared. The guide for writing mods (for you or your AI agent) is AGENTS.md in the mods folder.",
                vec![
                    ui::primary("mods-first", "New mod").icon("plus").on_click(cx.listener(|p, _, window, cx| p.open_new(window, cx))).render(&t).into_any_element(),
                    ui::button("mods-guide", "Show the guide").icon("book-open").on_click(|_, _, cx| cx.reveal_path(&mods::mods_dir().join("AGENTS.md"))).render(&t).into_any_element(),
                ],
            )
            .into_any_element()
        } else {
            let rows = list.iter().map(|m| self.row(&t, m, cx)).collect();
            ui::card(&t, rows).into_any_element()
        };
        div()
            .id("mods-scroll")
            .size_full()
            .overflow_y_scroll()
            .child(
                v_flex()
                    .px(px(28.))
                    .py(px(24.))
                    .gap(px(16.))
                    .child(header)
                    .when_some(runtime_error, |d, e| d.child(ui::notice(&t, Tone::Danger, "triangle-alert", format!("Mods can't run: {e}"), None)))
                    .child(ui::notice(&t, Tone::Warn, "shield-alert", "Mods run with your SSH access to your servers. Install only mods you trust.", None))
                    .child(body),
            )
    }
}

fn confirm_remove(cx: &mut App, title: String, dir: PathBuf) {
    overlay::confirm(cx, format!("Remove {title}?"), "Its folder moves to the Trash, so you can put it back. Nothing on your servers changes.", Some(dir.display().to_string()), "Remove", true, move |_, cx| {
        match mods::trash(&dir) {
            Ok(()) => overlay::ok(cx, format!("Removed {title}")),
            Err(e) => overlay::err(cx, format!("Couldn't remove it: {e}")),
        }
        mods::registry(cx).update(cx, |r, cx| r.force_rescan(cx));
    });
}

/// Checks a folder (picked, or cloned into `tmp`) and asks before copying it in.
fn confirm_install(cx: &mut App, src: PathBuf, name: Option<String>) {
    let m = match mods::check_folder(&src) {
        Ok(m) => m,
        Err(e) => {
            overlay::err(cx, e);
            cleanup(&src, name.is_some());
            return;
        }
    };
    let name = name.unwrap_or_else(|| m.name.clone());
    let replacing = mods::registry(cx).read(cx).by_name(&name).map(|o| o.title.clone());
    let place = match m.place {
        Place::Server => match &m.when {
            Some(w) => format!("A page inside servers where `{w}` succeeds."),
            None => "A page inside every server.".to_owned(),
        },
        Place::Workspace => "A page under Workspace.".to_owned(),
    };
    let mut body = String::new();
    if !m.description.is_empty() {
        body.push_str(&m.description);
        body.push(' ');
    }
    body.push_str(&place);
    body.push_str(" It can run commands on your servers through Rigs: install it only if you trust where it came from.");
    if let Some(old) = &replacing {
        body.push_str(&format!(" It replaces the installed {old}; the old folder goes to the Trash."));
    }
    let title = m.title.clone();
    let tmp = src.clone();
    let cloned = src.parent().is_some_and(|p| p == std::env::temp_dir().join("rigs-mod-clone"));
    overlay::confirm(cx, format!("Install {}?", m.title), body, Some(format!("mods/{name}")), if replacing.is_some() { "Replace" } else { "Install" }, false, move |_, cx| {
        match mods::install_from(&tmp, &name) {
            Ok(_) => overlay::ok(cx, format!("Installed {title}")),
            Err(e) => overlay::err(cx, format!("Couldn't install it: {e}")),
        }
        cleanup(&tmp, cloned);
        mods::registry(cx).update(cx, |r, cx| r.force_rescan(cx));
    });
}

fn cleanup(dir: &Path, cloned: bool) {
    if cloned {
        let _ = std::fs::remove_dir_all(dir);
    }
}

// ---------------------------------------------------------------- new mod

struct NewModDialog {
    title: Entity<InputState>,
    place: Place,
    error: Option<String>,
}

impl NewModDialog {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let title = ui::input(window, cx, "Disk usage", "");
        title.update(cx, |s, cx| s.focus(window, cx));
        NewModDialog { title, place: Place::Server, error: None }
    }

    fn create(&mut self, cx: &mut Context<Self>) {
        let title = ui::value(&self.title, cx).trim().to_owned();
        if title.is_empty() {
            self.error = Some("Give it a name.".into());
            cx.notify();
            return;
        }
        let name = mods::sanitize(&title);
        match mods::create(&name, &title, self.place) {
            Ok(_dir) => {
                overlay::close_modal(cx);
                mods::registry(cx).update(cx, |r, cx| r.force_rescan(cx));
                let id = mods::registry(cx).read(cx).by_name(&name).map(|m| m.id);
                match (self.place, id) {
                    (Place::Workspace, Some(id)) => {
                        model::go(cx, Route::Home(HomePage::Mod(id)));
                        overlay::ok(cx, format!("Created {title}. Edit main.js and save to see it change."));
                    }
                    _ => overlay::ok(cx, format!("Created {title}. It's in the sidebar under each open server.")),
                }
            }
            Err(e) => {
                self.error = Some(e.to_string());
                cx.notify();
            }
        }
    }
}

impl Render for NewModDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        let name = mods::sanitize(&ui::value(&self.title, cx));
        let me = cx.entity().downgrade();
        let content = v_flex()
            .gap(px(14.))
            .child(ui::field(&t, "Name", true, ui::text_field(&t, "nm-title", &self.title)))
            .child(div().text_size(px(11.5)).font_family(MONO).text_color(t.dim).child(format!("mods/{name}/main.js")))
            .child(ui::field(
                &t,
                "Where it shows",
                false,
                h_flex().child(ui::segmented(&t, "nm-place", &[(Place::Server, "Inside each server"), (Place::Workspace, "Under Workspace")], &self.place, move |v, _, cx| {
                    let _ = me.update(cx, |d, cx| {
                        d.place = v;
                        cx.notify();
                    });
                })),
            ))
            .child(div().text_size(px(12.)).text_color(t.muted).child(match self.place {
                Place::Server => "Starts as a working page that shows the server's disk use. Add \"when\" to mod.json to show it only on some servers.",
                Place::Workspace => "Starts as a working page that lists your servers and runs uptime on one when clicked.",
            }))
            .when_some(self.error.clone(), |d, e| d.child(ui::notice(&t, Tone::Danger, "circle-alert", e, None)));
        let footer = vec![
            div().flex_1().into_any_element(),
            ui::button("nm-cancel", "Cancel").on_click(|_, _, cx| overlay::close_modal(cx)).render(&t).into_any_element(),
            ui::primary("nm-go", "Create mod").icon("plus").on_click(cx.listener(|d, _, _, cx| d.create(cx))).render(&t).into_any_element(),
        ];
        overlay::frame(&t, "New mod", 520., content, footer)
    }
}

// ---------------------------------------------------------------- install from Git

struct GitDialog {
    url: Entity<InputState>,
    busy: bool,
    error: Option<String>,
}

impl GitDialog {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let url = ui::input(window, cx, "https://github.com/you/rigs-mod-name", "");
        url.update(cx, |s, cx| s.focus(window, cx));
        GitDialog { url, busy: false, error: None }
    }

    fn clone_repo(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let url = ui::value(&self.url, cx).trim().to_owned();
        if !(url.starts_with("https://") || url.starts_with("git@") || url.starts_with("ssh://")) {
            self.error = Some("Paste an https:// or git@ address of a Git repository.".into());
            cx.notify();
            return;
        }
        let name = mods::sanitize(url.trim_end_matches('/').rsplit(['/', ':']).next().unwrap_or("mod"));
        let name = name.strip_prefix("rigs-mod-").map(str::to_owned).unwrap_or(name);
        self.busy = true;
        self.error = None;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let dest = std::env::temp_dir().join("rigs-mod-clone").join(format!("{name}-{}", std::process::id()));
            let d2 = dest.clone();
            let out = cx
                .background_executor()
                .spawn(async move {
                    let _ = std::fs::remove_dir_all(&d2);
                    let _ = std::fs::create_dir_all(d2.parent().unwrap());
                    std::process::Command::new("git")
                        .args(["clone", "--depth", "1", "--", &url])
                        .arg(&d2)
                        .env("GIT_TERMINAL_PROMPT", "0")
                        .stdin(std::process::Stdio::null())
                        .output()
                })
                .await;
            let _ = this.update_in(cx, |d, _, cx| {
                d.busy = false;
                match out {
                    Ok(o) if o.status.success() => {
                        overlay::close_modal(cx);
                        confirm_install(cx, dest, Some(name));
                    }
                    Ok(o) => {
                        let err = String::from_utf8_lossy(&o.stderr);
                        let line = err.lines().filter(|l| !l.trim().is_empty()).last().unwrap_or("git clone failed");
                        // "fatal: unable to access '<url>': Failed to connect…" → the reason.
                        let reason = line.rsplit("': ").next().unwrap_or(line).trim_start_matches("fatal: ");
                        d.error = Some(format!("Couldn't get it: {reason}"));
                    }
                    Err(e) => d.error = Some(format!("Couldn't run git: {e}. Install Xcode's command line tools.")),
                }
                cx.notify();
            });
        })
        .detach();
    }
}

impl Render for GitDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        let content = v_flex()
            .gap(px(12.))
            .child(ui::field(&t, "Repository", true, ui::mono_field(&t, "git-url", &self.url)))
            .child(div().text_size(px(12.)).text_color(t.muted).child("Rigs clones it with your Git setup (private repositories work if git on this Mac can reach them), shows you what it is, and asks before installing."))
            .when_some(self.error.clone(), |d, e| d.child(ui::notice(&t, Tone::Danger, "circle-alert", e, None)));
        let footer = vec![
            div().flex_1().into_any_element(),
            ui::button("git-cancel", "Cancel").on_click(|_, _, cx| overlay::close_modal(cx)).render(&t).into_any_element(),
            ui::primary("git-go", "Get mod").icon("download").loading(self.busy).on_click(cx.listener(|d, _, window, cx| d.clone_repo(window, cx))).render(&t).into_any_element(),
        ];
        overlay::frame(&t, "Install from Git", 560., content, footer)
    }
}
