//! Files (CtrlOps "File Manager"): browse the server, edit text files, change
//! permissions, and move files between this Mac and the server.
//!
//! Rigs has no SFTP. Each directory is listed with one shell command whose
//! output is NUL-separated (files_model.rs); transfers stream through the SSH
//! master with progress (files_transfer.rs); the editor and permissions dialog
//! live in files_dialogs.rs. Anything that hits "permission denied" is retried
//! as root through `sudo_exec`.
//!
//! Folders the login user can't open are shown in a read-only root view:
//! listed, read and downloaded with sudo, with every write refused (see
//! `RootView` and `read_only`).

#[path = "files_dialogs.rs"]
mod dialogs;
#[path = "files_model.rs"]
mod model;
#[path = "files_transfer.rs"]
mod transfer;

use super::{Ctx, sudo_exec};
use crate::overlay;
use crate::ssh::sh_quote;
use crate::theme::{MONO, Theme, alpha};
use crate::ui::{self, Tone};
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_base::input::{InputEvent, InputState};
use gpui_base::{h_flex, v_flex};
use model::{Entry, FileKind, ListError, SizeState};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::Duration;
use transfer::Progress;

const ROW_H: f32 = 28.;
const MAX_PARALLEL: usize = 3;
const GRID_CAP: usize = 1500;
const W_SIZE: f32 = 84.;
const W_MOD: f32 = 116.;
const W_PERM: f32 = 92.;
const W_OWNER: f32 = 130.;

#[derive(Clone, Copy, PartialEq, Eq)]
enum SortKey {
    Name,
    Size,
    Modified,
    Perms,
    Owner,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ViewMode {
    List,
    Grid,
}

#[derive(Clone)]
enum Job {
    Down { remote: String, is_dir: bool },
    /// Read-only root view: streamed straight out of `sudo -n cat` / `tar`,
    /// so nothing (not even a temp file) is written on the server.
    RootDown { remote: String, is_dir: bool },
    /// A root-only file or folder, copied to a temp file with sudo first.
    Staged { tmp: String, is_dir: bool },
    Up { local: PathBuf, dir: String, via_tmp: bool },
}

enum TState {
    Queued,
    Running,
    WaitingSudo,
    Done { local: Option<PathBuf>, skipped: usize },
    Failed(String),
    Cancelled,
}

struct Transfer {
    id: u64,
    name: String,
    remote: String,
    is_dir: bool,
    up: bool,
    total: Option<u64>,
    progress: Progress,
    state: TState,
    job: Job,
}

impl Transfer {
    fn active(&self) -> bool {
        matches!(self.state, TState::Queued | TState::Running | TState::WaitingSudo)
    }
}

/// Browsing as root, read-only. `Auto` starts when the login user can't open
/// a folder and lasts while you stay inside it; `Manual` is the "View as root"
/// button and lasts until turned off.
#[derive(Clone, PartialEq, Eq)]
enum RootView {
    Off,
    Auto(String),
    Manual,
}

/// Actions that change the server. All of them are refused in the root view.
fn writes(a: Act) -> bool {
    matches!(a, Act::Upload | Act::NewFolder | Act::NewFile | Act::Rename | Act::Duplicate | Act::Compress | Act::Extract | Act::Perms | Act::Delete)
}

const READ_ONLY_MSG: &str = "This is a read-only root view. Nothing on the server can be changed from here.";

struct Menu {
    pos: Point<Pixels>,
    on_item: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Act {
    Open,
    Download,
    Upload,
    NewFolder,
    NewFile,
    Rename,
    Duplicate,
    Compress,
    Extract,
    Perms,
    CopyPath,
    CopyCwd,
    Delete,
    CalcSize,
    Refresh,
    ToggleHidden,
    SelectAll,
}

struct MenuItem {
    act: Act,
    icon: &'static str,
    label: String,
    danger: bool,
    disabled: bool,
}

fn item(act: Act, icon: &'static str, label: impl Into<String>) -> Option<MenuItem> {
    Some(MenuItem { act, icon, label: label.into(), danger: false, disabled: false })
}

pub struct FilesView {
    ctx: Ctx,
    focus: FocusHandle,
    home: String,
    path: String,
    back: Vec<String>,
    fwd: Vec<String>,
    entries: Vec<Entry>,
    visible: Vec<usize>,
    disk: Option<model::Disk>,
    loading: bool,
    /// `entries` belong to `path` (from cache or a finished listing).
    loaded: bool,
    error: Option<ListError>,
    seq: u64,
    cache: HashMap<String, Vec<Entry>>,
    sort: SortKey,
    desc: bool,
    show_hidden: bool,
    view: ViewMode,
    query: String,
    search: Entity<InputState>,
    path_input: Entity<InputState>,
    editing_path: bool,
    /// Bookmarked folders on this server, in the order they were added.
    bookmarks: Vec<String>,
    selected: HashSet<String>,
    anchor: Option<String>,
    pending_select: Option<String>,
    sizes: HashMap<String, SizeState>,
    du_queue: Vec<String>,
    /// The streaming `du` run and the folders it is measuring.
    du_stream: Option<crate::ssh::StreamHandle>,
    /// Folders being measured, with what has come back for each so far.
    du_inflight: HashMap<String, DuTally>,
    du_buf: String,
    _du_rx: Option<Task<()>>,
    du_running: bool,
    menu: Option<Menu>,
    transfers: Vec<Transfer>,
    next_id: u64,
    batch: (usize, usize, usize),
    ticking: bool,
    _ticker: Option<Task<()>>,
    editor: Option<Entity<dialogs::EditorDialog>>,
    busy: Option<String>,
    list_scroll: UniformListScrollHandle,
    grid_scroll: ScrollHandle,
    root: RootView,
    _subs: Vec<Subscription>,
}

impl FilesView {
    pub fn new(ctx: Ctx, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let ctx_id = ctx.server.id.to_string();
        let search = ui::input(window, cx, "Filter this folder…", "");
        let path_input = ui::input(window, cx, "/path/to/folder", "");
        let subs = vec![
            cx.subscribe_in(&search, window, |v: &mut Self, s, ev: &InputEvent, window, cx| match ev {
                InputEvent::Change => {
                    v.query = ui::value(s, cx);
                    v.recompute();
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => window.focus(&v.focus, cx),
                _ => {}
            }),
            cx.subscribe_in(&path_input, window, |v: &mut Self, s, ev: &InputEvent, window, cx| match ev {
                InputEvent::PressEnter { .. } => {
                    let p = model::normalize(&ui::value(s, cx), &v.path, &v.home);
                    v.editing_path = false;
                    window.focus(&v.focus, cx);
                    v.go(p, window, cx);
                }
                InputEvent::Blur => {
                    v.editing_path = false;
                    cx.notify();
                }
                _ => {}
            }),
        ];
        let v = FilesView {
            ctx,
            focus: cx.focus_handle(),
            home: String::new(),
            path: String::new(),
            back: vec![],
            fwd: vec![],
            entries: vec![],
            visible: vec![],
            disk: None,
            loading: true,
            loaded: false,
            error: None,
            seq: 0,
            cache: HashMap::new(),
            sort: SortKey::Name,
            desc: false,
            show_hidden: false,
            view: ViewMode::List,
            query: String::new(),
            search,
            path_input,
            editing_path: false,
            selected: HashSet::new(),
            anchor: None,
            pending_select: None,
            sizes: HashMap::new(),
            du_queue: vec![],
            du_stream: None,
            du_inflight: HashMap::new(),
            du_buf: String::new(),
            _du_rx: None,
            du_running: false,
            menu: None,
            transfers: vec![],
            next_id: 0,
            batch: (0, 0, 0),
            ticking: false,
            _ticker: None,
            editor: None,
            busy: None,
            list_scroll: UniformListScrollHandle::new(),
            grid_scroll: ScrollHandle::new(),
            root: RootView::Off,
            bookmarks: load_bookmarks(&ctx_id),
            _subs: subs,
        };
        v.find_home(cx);
        v
    }

    fn find_home(&self, cx: &mut Context<Self>) {
        crate::remote::exec(cx, &self.ctx.session, "printf '__HOME__%s\\n' \"$HOME\"", |v: &mut Self, out, cx| {
            let home = out.ok().and_then(|o| o.stdout.lines().find_map(|l| l.trim().strip_prefix("__HOME__").map(str::to_owned))).filter(|h| h.starts_with('/'));
            let user = v.ctx.server.user.clone();
            v.home = home.unwrap_or_else(|| if user == "root" { "/root".into() } else { format!("/home/{user}") });
            if v.path.is_empty() {
                let h = v.home.clone();
                v.open_dir(h, cx);
            }
        })
        .detach();
    }

    // ---- navigation ----

    fn go(&mut self, path: String, window: &mut Window, cx: &mut Context<Self>) {
        if !self.path.is_empty() && path != self.path {
            self.back.push(self.path.clone());
            if self.back.len() > 100 {
                self.back.remove(0);
            }
            self.fwd.clear();
        }
        self.clear_search(window, cx);
        self.open_dir(path, cx);
    }

    fn go_back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(p) = self.back.pop() {
            self.fwd.push(self.path.clone());
            self.pending_select = None;
            self.clear_search(window, cx);
            self.open_dir(p, cx);
        }
    }

    fn go_forward(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(p) = self.fwd.pop() {
            self.back.push(self.path.clone());
            self.clear_search(window, cx);
            self.open_dir(p, cx);
        }
    }

    fn go_up(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.path != "/" && !self.path.is_empty() {
            self.pending_select = Some(model::basename(&self.path));
            let p = model::parent(&self.path);
            self.go(p, window, cx);
        }
    }

    fn clear_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.query.is_empty() {
            self.query.clear();
            self.search.update(cx, |s, cx| s.set_value("", window, cx));
        }
    }

    fn open_dir(&mut self, path: String, cx: &mut Context<Self>) {
        if matches!(self.root, RootView::Auto(_)) && !self.root_for(&path) {
            self.root = RootView::Off;
        }
        self.path = path.clone();
        self.selected.clear();
        self.anchor = None;
        self.menu = None;
        self.editing_path = false;
        self.error = None;
        match self.cache.get(&path) {
            Some(c) => {
                self.entries = c.clone();
                self.loaded = true;
            }
            None => {
                self.entries.clear();
                self.loaded = false;
            }
        }
        // Folder sizes still being measured for the old folder aren't needed
        // any more: stop du on the server too.
        self.stop_du();
        for p in std::mem::take(&mut self.du_queue) {
            self.sizes.remove(&p);
        }
        self.recompute();
        self.list_scroll.scroll_to_item(0, ScrollStrategy::Top);
        self.grid_scroll.set_offset(point(px(0.), px(0.)));
        self.load(cx);
    }

    /// Re-reads the current folder (keeps the selection where names survive).
    pub fn reload(&mut self, cx: &mut Context<Self>) {
        self.load(cx);
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        if self.path.is_empty() {
            return;
        }
        self.seq += 1;
        let seq = self.seq;
        self.loading = true;
        cx.notify();
        let path = self.path.clone();
        let as_root = self.read_only();
        let done = move |v: &mut Self, out: anyhow::Result<crate::ssh::Output>, cx: &mut Context<Self>| {
            if v.seq != seq {
                return;
            }
            // The login user can't open it: show it read-only as root instead.
            if !as_root && v.can_root() && v.path == path {
                if let Ok(o) = &out {
                    if matches!(model::parse_listing(&o.stdout), Err(ListError::Denied | ListError::NoTraverse)) {
                        v.root = RootView::Auto(path.clone());
                        v.cache.remove(&path);
                        v.load(cx);
                        return;
                    }
                }
            }
            v.loading = false;
            v.loaded = true;
            match out {
                Ok(o) => match model::parse_listing(&o.stdout) {
                    Ok(l) => {
                        v.error = None;
                        v.entries = l.entries;
                        if l.disk.is_some() {
                            v.disk = l.disk;
                        }
                        if v.cache.len() > 60 {
                            v.cache.clear();
                        }
                        v.cache.insert(path.clone(), v.entries.clone());
                        let names: HashSet<&str> = v.entries.iter().map(|e| e.name.as_str()).collect();
                        v.selected.retain(|n| names.contains(n.as_str()));
                        if let Some(sel) = v.pending_select.take().filter(|n| names.contains(n.as_str())) {
                            v.selected = [sel.clone()].into_iter().collect();
                            v.anchor = Some(sel);
                        }
                        v.recompute();
                        if let Some(a) = v.anchor.clone().filter(|_| v.selected.len() == 1) {
                            if let Some(ix) = v.visible.iter().position(|&i| v.entries[i].name == a) {
                                v.list_scroll.scroll_to_item(ix, ScrollStrategy::Nearest);
                            }
                        }
                    }
                    Err(ListError::Other(_)) if !o.ok() || !o.stderr.trim().is_empty() => {
                        v.fail(ListError::Other(if o.stderr.trim().is_empty() { "The server returned no listing.".into() } else { o.stderr.trim().to_owned() }), &path);
                    }
                    Err(e) => v.fail(e, &path),
                },
                Err(e) => v.fail(ListError::Other(format!("{e:#}")), &path),
            }
            cx.notify();
        };
        // The listing script only reads (cd, find, stat, df), so running it
        // with sudo can't change anything.
        if as_root {
            sudo_exec(cx, &self.ctx.session.clone(), model::list_script(&self.path), done);
        } else {
            crate::remote::exec(cx, &self.ctx.session, model::list_script(&self.path), done).detach();
        }
    }

    /// The login user isn't root and may use sudo.
    fn can_root(&self) -> bool {
        self.ctx.server.user != "root" && matches!(self.ctx.info.sudo.as_str(), "yes" | "password")
    }

    fn root_for(&self, path: &str) -> bool {
        match &self.root {
            RootView::Off => false,
            RootView::Manual => true,
            RootView::Auto(base) => path == base || base == "/" || path.starts_with(&format!("{base}/")),
        }
    }

    /// Everything shown here is read as root, and nothing may be written.
    fn read_only(&self) -> bool {
        self.root_for(&self.path)
    }

    fn refuse(&self, cx: &mut App) {
        overlay::toast(cx, Tone::Muted, READ_ONLY_MSG);
    }

    fn toggle_bookmark(&mut self, cx: &mut Context<Self>) {
        if self.path.is_empty() {
            return;
        }
        let p = self.path.clone();
        if let Some(i) = self.bookmarks.iter().position(|b| *b == p) {
            self.bookmarks.remove(i);
            overlay::toast(cx, Tone::Muted, format!("Removed bookmark {p}"));
        } else {
            self.bookmarks.push(p.clone());
            overlay::ok(cx, format!("Bookmarked {p}"));
        }
        save_bookmarks(&self.ctx.server.id.to_string(), &self.bookmarks);
        cx.notify();
    }

    fn toggle_bookmarks_bar(&mut self, cx: &mut Context<Self>) {
        crate::model::update_settings(cx, |s| s.bookmarks_bar = !s.bookmarks_bar);
        cx.notify();
    }

    /// The bookmarks button at the right of the toolbar, with its dropdown.
    fn bookmarks_menu(&self, t: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let weak = cx.entity().downgrade();
        let t2 = t.clone();
        let trigger_t = t.clone();
        gpui_base::Popover::new("fm-bm-menu")
            .anchor(gpui::Anchor::TopRight)
            .offset(px(4.))
            .trigger_with(move |open, _, _| {
                ui::icon_trigger(&trigger_t, "bookmark", open).into_any_element()
            })
            .content(move |_, _, cx| {
                let t = t2.clone();
                let popover = cx.entity().downgrade();
                let Some(view) = weak.upgrade() else { return div().into_any_element() };
                let v = view.read(cx);
                let (path, marks, bar_on) = (v.path.clone(), v.bookmarks.clone(), crate::model::settings(cx).bookmarks_bar);
                let labels = bookmark_labels(&marks);
                let here = marks.iter().any(|b| *b == path);
                let (hover, fg, muted, dim, accent) = (t.hover, t.foreground, t.muted, t.dim, t.accent);
                let row = |id: SharedString| h_flex().id(id).h(px(28.)).px(px(8.)).gap(px(8.)).items_center().rounded(px(5.)).cursor_pointer().hover(move |s| s.bg(hover)).text_size(px(12.5));
                let kbd = |k: &'static str| div().ml_auto().pl(px(12.)).text_size(px(11.)).text_color(dim).child(k);
                let close = {
                    let popover = popover.clone();
                    move |window: &mut Window, cx: &mut App| {
                        let _ = popover.update(cx, |p, cx| p.dismiss(window, cx));
                    }
                };
                let mut list = v_flex()
                    .w(px(300.))
                    .p(px(4.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(t.border)
                    .bg(t.popover)
                    .shadow_lg()
                    .child(div().px(px(8.)).pt(px(4.)).pb(px(6.)).text_size(px(11.)).font_weight(FontWeight::MEDIUM).text_color(dim).child("Bookmarks"));
                {
                    let (weak, close) = (view.downgrade(), close.clone());
                    list = list.child(
                        row("bm-toggle-here".into())
                            .text_color(fg)
                            .child(if here { ui::icon("star-filled", 13., accent) } else { ui::icon("star", 13., muted) })
                            .child(if here { "Remove this folder" } else { "Bookmark this folder" })
                            .child(kbd("⌘D"))
                            .on_click(move |_, window, cx| {
                                close(window, cx);
                                let _ = weak.update(cx, |v, cx| v.toggle_bookmark(cx));
                            }),
                    );
                }
                list = list.child(div().h(px(1.)).mx(px(4.)).my(px(4.)).bg(t.border));
                if marks.is_empty() {
                    list = list.child(div().px(px(8.)).py(px(8.)).text_size(px(12.)).text_color(dim).child("No bookmarks yet. Open a folder and press ⌘D."));
                }
                for (i, (p, label)) in marks.iter().zip(labels).enumerate() {
                    let current = *p == path;
                    let group: SharedString = format!("bmm-{i}").into();
                    let (go, rm) = (p.clone(), p.clone());
                    let (weak_go, weak_rm, close) = (view.downgrade(), view.downgrade(), close.clone());
                    list = list.child(
                        row(format!("bmm-{i}").into())
                            .group(group.clone())
                            .h(px(36.))
                            .child(ui::icon("folder", 14., if current { accent } else { muted }))
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .child(div().truncate().text_color(fg).when(current, |d| d.font_weight(FontWeight::MEDIUM)).child(label))
                                    .child(div().truncate().font_family(MONO).text_size(px(10.5)).text_color(dim).child(p.clone())),
                            )
                            .child(
                                div()
                                    .id(SharedString::from(format!("bmm-x-{i}")))
                                    .flex_none()
                                    .size(px(20.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(px(4.))
                                    .invisible()
                                    .group_hover(group, |s| s.visible())
                                    .hover(move |s| s.bg(t.control_hover))
                                    .tooltip(|_, cx| cx.new(|_| ui::Tip("Remove bookmark".into())).into())
                                    .on_click(move |_, _, cx| {
                                        cx.stop_propagation();
                                        let _ = weak_rm.update(cx, |v, cx| v.remove_bookmark(&rm, cx));
                                    })
                                    .child(ui::icon("x", 12., dim)),
                            )
                            .on_click(move |_, window, cx| {
                                close(window, cx);
                                let _ = weak_go.update(cx, |v, cx| v.go(go.clone(), window, cx));
                            }),
                    );
                }
                list = list.child(div().h(px(1.)).mx(px(4.)).my(px(4.)).bg(t.border));
                {
                    let weak = view.downgrade();
                    list = list.child(
                        row("bm-bar".into())
                            .text_color(fg)
                            .child(if bar_on { ui::icon("check", 13., accent).into_any_element() } else { div().size(px(13.)).into_any_element() })
                            .child("Show bookmarks bar")
                            .child(kbd("⌘⇧B"))
                            .on_click(move |_, _, cx| {
                                let _ = weak.update(cx, |v, cx| v.toggle_bookmarks_bar(cx));
                            }),
                    );
                }
                list.into_any_element()
            })
            .into_any_element()
    }

    fn remove_bookmark(&mut self, path: &str, cx: &mut Context<Self>) {
        self.bookmarks.retain(|b| b != path);
        save_bookmarks(&self.ctx.server.id.to_string(), &self.bookmarks);
        cx.notify();
    }

    fn bookmarks_bar(&self, t: &Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.bookmarks.is_empty() || !crate::model::model(cx).read(cx).settings.bookmarks_bar {
            return None;
        }
        let (hover, fg, muted, dim, accent, active_bg) = (t.control_hover, t.foreground, t.muted, t.dim, t.accent, t.control);
        let labels = bookmark_labels(&self.bookmarks);
        let mut row = h_flex().id("fm-bookmarks").gap(px(4.)).items_center().overflow_x_scroll().child(div().flex_none().pr(px(2.)).child(ui::icon("star", 12., dim)));
        for (i, (path, label)) in self.bookmarks.iter().zip(labels).enumerate() {
            let here = *path == self.path;
            let (go, rm, tip) = (path.clone(), path.clone(), path.clone());
            let group: SharedString = format!("bm-{i}").into();
            row = row.child(
                h_flex()
                    .id(SharedString::from(format!("bm-{i}")))
                    .group(group.clone())
                    .flex_none()
                    .max_w(px(220.))
                    .h(px(24.))
                    .pl(px(8.))
                    .pr(px(4.))
                    .gap(px(6.))
                    .items_center()
                    .rounded(px(6.))
                    .border_1()
                    .border_color(if here { t.border } else { gpui::transparent_black() })
                    .when(here, |d| d.bg(active_bg))
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover))
                    .text_size(px(12.))
                    .text_color(if here { fg } else { muted })
                    .tooltip(move |_, cx| cx.new(|_| ui::Tip(tip.clone().into())).into())
                    .on_click(cx.listener(move |v, _, window, cx| v.go(go.clone(), window, cx)))
                    .child(ui::icon("folder", 13., if here { accent } else { dim }))
                    .child(div().min_w_0().truncate().child(label))
                    .child(
                        div()
                            .id(SharedString::from(format!("bm-x-{i}")))
                            .flex_none()
                            .size(px(16.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(4.))
                            .invisible()
                            .group_hover(group, |s| s.visible())
                            .hover(move |s| s.bg(hover))
                            .tooltip(|_, cx| cx.new(|_| ui::Tip("Remove bookmark".into())).into())
                            .on_click(cx.listener(move |v, _, _, cx| {
                                cx.stop_propagation();
                                v.remove_bookmark(&rm, cx);
                            }))
                            .child(ui::icon("x", 11., dim)),
                    ),
            );
        }
        Some(row.into_any_element())
    }

    fn toggle_root(&mut self, cx: &mut Context<Self>) {
        self.root = if self.root == RootView::Manual { RootView::Off } else { RootView::Manual };
        self.cache.clear();
        self.sizes.clear();
        self.selected.clear();
        self.menu = None;
        self.load(cx);
    }

    fn fail(&mut self, e: ListError, path: &str) {
        self.error = Some(e);
        self.entries.clear();
        self.cache.remove(path);
        self.selected.clear();
        self.recompute();
    }

    fn recompute(&mut self) {
        let q = self.query.to_lowercase();
        let e = &self.entries;
        let mut idx: Vec<usize> = (0..e.len()).filter(|&i| (self.show_hidden || !e[i].hidden()) && (q.is_empty() || e[i].name.to_lowercase().contains(&q))).collect();
        let sizes = &self.sizes;
        let path = &self.path;
        let size_of = |x: &Entry| -> u64 {
            if x.is_dir {
                match sizes.get(&model::join(path, &x.name)) {
                    Some(SizeState::Done(n) | SizeState::Partial(n) | SizeState::Calc(n)) => *n,
                    None => 0,
                }
            } else {
                x.size
            }
        };
        let (key, desc) = (self.sort, self.desc);
        idx.sort_by(|&a, &b| {
            let (x, y) = (&e[a], &e[b]);
            y.is_dir.cmp(&x.is_dir).then_with(|| {
                let o = match key {
                    SortKey::Name => natural_cmp(&x.name, &y.name),
                    SortKey::Size => size_of(x).cmp(&size_of(y)),
                    SortKey::Modified => x.mtime.cmp(&y.mtime),
                    SortKey::Perms => (x.mode & 0o7777).cmp(&(y.mode & 0o7777)),
                    SortKey::Owner => x.owner.cmp(&y.owner).then_with(|| x.group.cmp(&y.group)),
                }
                .then_with(|| natural_cmp(&x.name, &y.name));
                if desc { o.reverse() } else { o }
            })
        });
        self.visible = idx;
    }

    fn set_sort(&mut self, key: SortKey, cx: &mut Context<Self>) {
        if self.sort == key {
            self.desc = !self.desc;
        } else {
            self.sort = key;
            // Size and date read best biggest / newest first.
            self.desc = matches!(key, SortKey::Size | SortKey::Modified);
        }
        self.recompute();
        cx.notify();
    }

    fn skew(&self, cx: &App) -> i64 {
        self.ctx.workspace.upgrade().map(|w| w.read(cx).info.clock_skew).unwrap_or(self.ctx.info.clock_skew)
    }

    fn entry(&self, name: &str) -> Option<&Entry> {
        self.entries.iter().find(|e| e.name == name)
    }

    /// Selected entries, in on-screen order.
    fn selection(&self) -> Vec<Entry> {
        let mut v: Vec<Entry> = self.visible.iter().map(|&i| &self.entries[i]).filter(|e| self.selected.contains(&e.name)).cloned().collect();
        // Selected but filtered out (rare): keep them too.
        for n in &self.selected {
            if !v.iter().any(|e| &e.name == n) {
                if let Some(e) = self.entry(n) {
                    v.push(e.clone());
                }
            }
        }
        v
    }

    fn abs(&self, name: &str) -> String {
        model::join(&self.path, name)
    }

    fn taken(&self) -> HashSet<String> {
        self.entries.iter().map(|e| e.name.clone()).collect()
    }

    // ---- selection ----

    fn click_row(&mut self, name: &str, mods: Modifiers, count: usize, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        self.menu = None;
        if count >= 2 && !mods.platform && !mods.shift {
            self.selected = [name.to_owned()].into_iter().collect();
            self.anchor = Some(name.to_owned());
            if let Some(e) = self.entry(name).cloned() {
                self.open_entry(e, window, cx);
            }
            cx.notify();
            return;
        }
        if mods.platform {
            if !self.selected.remove(name) {
                self.selected.insert(name.to_owned());
            }
            self.anchor = Some(name.to_owned());
        } else if mods.shift && self.anchor.is_some() {
            let pos = |n: &str| self.visible.iter().position(|&i| self.entries[i].name == n);
            if let (Some(a), Some(b)) = (pos(self.anchor.as_deref().unwrap_or("")), pos(name)) {
                let (lo, hi) = (a.min(b), a.max(b));
                self.selected = self.visible[lo..=hi].iter().map(|&i| self.entries[i].name.clone()).collect();
            } else {
                self.selected = [name.to_owned()].into_iter().collect();
                self.anchor = Some(name.to_owned());
            }
        } else {
            self.selected = [name.to_owned()].into_iter().collect();
            self.anchor = Some(name.to_owned());
        }
        cx.notify();
    }

    fn context_row(&mut self, name: &str, pos: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        if !self.selected.contains(name) {
            self.selected = [name.to_owned()].into_iter().collect();
            self.anchor = Some(name.to_owned());
        }
        self.menu = Some(Menu { pos, on_item: true });
        cx.notify();
    }

    fn move_selection(&mut self, delta: i32, extend: bool, cx: &mut Context<Self>) {
        if self.visible.is_empty() {
            return;
        }
        let cur = self.anchor.as_deref().and_then(|a| self.visible.iter().position(|&i| self.entries[i].name == a));
        let next = match cur {
            Some(c) => (c as i32 + delta).clamp(0, self.visible.len() as i32 - 1) as usize,
            None => {
                if delta > 0 {
                    0
                } else {
                    self.visible.len() - 1
                }
            }
        };
        let name = self.entries[self.visible[next]].name.clone();
        if extend {
            self.selected.insert(name.clone());
        } else {
            self.selected = [name.clone()].into_iter().collect();
        }
        self.anchor = Some(name);
        self.list_scroll.scroll_to_item(next, ScrollStrategy::Nearest);
        cx.notify();
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !self.focus.is_focused(window) {
            return;
        }
        let k = &ev.keystroke;
        let (cmd, shift) = (k.modifiers.platform, k.modifiers.shift);
        match k.key.as_str() {
            "a" if cmd => self.act(Act::SelectAll, window, cx),
            "escape" => {
                if self.menu.is_some() {
                    self.menu = None;
                } else {
                    self.selected.clear();
                }
                cx.notify();
            }
            "backspace" if cmd => self.act(Act::Delete, window, cx),
            "delete" => self.act(Act::Delete, window, cx),
            "enter" | "down" if !shift && (k.key == "enter" || cmd) => self.act(Act::Open, window, cx),
            "f2" => self.act(Act::Rename, window, cx),
            "up" if cmd => self.go_up(window, cx),
            "up" => self.move_selection(-1, shift, cx),
            "down" => self.move_selection(1, shift, cx),
            "[" if cmd => self.go_back(window, cx),
            "]" if cmd => self.go_forward(window, cx),
            "r" if cmd => self.reload(cx),
            "d" if cmd => self.toggle_bookmark(cx),
            "b" if cmd && shift => self.toggle_bookmarks_bar(cx),
            "c" if cmd && !self.selected.is_empty() => self.act(Act::CopyPath, window, cx),
            _ => return,
        }
        cx.stop_propagation();
    }

    // ---- actions ----

    fn act(&mut self, a: Act, window: &mut Window, cx: &mut Context<Self>) {
        self.menu = None;
        if writes(a) && self.read_only() {
            self.refuse(cx);
            cx.notify();
            return;
        }
        let sel = self.selection();
        let single = (sel.len() == 1).then(|| sel[0].clone());
        match a {
            Act::Open => {
                if let Some(e) = single {
                    self.open_entry(e, window, cx);
                }
            }
            Act::Download => {
                let items: Vec<(String, bool)> = sel.iter().filter(|e| !e.broken).map(|e| (self.abs(&e.name), e.is_dir)).collect();
                if items.is_empty() {
                    overlay::err(cx, "Those are broken links; there's nothing to download.");
                } else {
                    self.download_paths(items, cx);
                }
            }
            Act::Upload => self.pick_upload(cx),
            Act::NewFolder | Act::NewFile => self.ask_new(a == Act::NewFolder, window, cx),
            Act::Rename => {
                if let Some(e) = single {
                    self.ask_rename(e, window, cx);
                }
            }
            Act::Duplicate => self.duplicate(sel, cx),
            Act::Compress => self.ask_compress(sel, window, cx),
            Act::Extract => {
                if let Some(e) = single {
                    self.confirm_extract(e, cx);
                }
            }
            Act::Perms => {
                if let Some(e) = single {
                    let path = self.abs(&e.name);
                    if e.is_link() {
                        overlay::err(cx, "That's a link. Change permissions on the file it points to.");
                    } else if model::protected(&path) {
                        overlay::err(cx, format!("{path} is a protected system location."));
                    } else {
                        let weak = cx.entity().downgrade();
                        let d = cx.new(|cx| dialogs::PermsDialog::new(weak, &e, path, window, cx));
                        overlay::open_modal(cx, d.into());
                    }
                }
            }
            Act::CopyPath => {
                let paths: Vec<String> = sel.iter().map(|e| self.abs(&e.name)).collect();
                if !paths.is_empty() {
                    cx.write_to_clipboard(ClipboardItem::new_string(paths.join("\n")));
                    overlay::ok(cx, if paths.len() == 1 { format!("Copied {}", paths[0]) } else { format!("Copied {} paths", paths.len()) });
                }
            }
            Act::CopyCwd => {
                cx.write_to_clipboard(ClipboardItem::new_string(self.path.clone()));
                overlay::ok(cx, format!("Copied {}", self.path));
            }
            Act::Delete => self.ask_delete(sel, cx),
            Act::CalcSize => {
                let dirs: Vec<String> = if sel.is_empty() {
                    self.visible.iter().map(|&i| &self.entries[i]).filter(|e| e.ftype == 'd').map(|e| self.abs(&e.name)).collect()
                } else {
                    sel.iter().filter(|e| e.ftype == 'd').map(|e| self.abs(&e.name)).collect()
                };
                self.calc_sizes(dirs, cx);
            }
            Act::Refresh => self.reload(cx),
            Act::ToggleHidden => {
                self.show_hidden = !self.show_hidden;
                self.recompute();
            }
            Act::SelectAll => {
                self.selected = self.visible.iter().map(|&i| self.entries[i].name.clone()).collect();
            }
        }
        cx.notify();
    }

    fn open_entry(&mut self, e: Entry, window: &mut Window, cx: &mut Context<Self>) {
        if e.is_dir {
            let p = self.abs(&e.name);
            self.go(p, window, cx);
        } else if e.broken {
            overlay::err(cx, format!("{} points to {}, which doesn't exist.", e.name, e.link.unwrap_or_default()));
        } else if model::archive_kind(&e.name).is_some() && !self.read_only() {
            self.confirm_extract(e, cx);
        } else if model::archive_kind(&e.name).is_some() {
            overlay::toast(cx, Tone::Muted, format!("{} is an archive. In the read-only view you can download it, not extract it.", e.name));
        } else if matches!(e.ftype, 'f' | 'l') {
            self.open_viewer(self.abs(&e.name), e.size, cx);
        } else {
            overlay::toast(cx, Tone::Muted, format!("{} is a {}; it can't be opened.", e.name, model::kind_label(&e).to_lowercase()));
        }
    }

    fn open_viewer(&mut self, path: String, size: u64, cx: &mut Context<Self>) {
        let weak = cx.entity().downgrade();
        let session = self.ctx.session.clone();
        let read_only = self.read_only();
        let d = cx.new(|cx| dialogs::EditorDialog::new(session, weak, path, size, read_only, cx));
        self.editor = Some(d.clone());
        overlay::open_modal(cx, d.into());
    }

    /// Runs `script`; on "permission denied" runs `sudo_script` (or the same
    /// script) as root. Toasts the result and re-lists the folder.
    #[allow(clippy::too_many_arguments)]
    fn run_op(
        &mut self,
        busy: &str,
        script: String,
        sudo_script: Option<String>,
        verb: &'static str,
        name: String,
        ok: String,
        after: Option<Box<dyn FnOnce(&mut Self, &mut Context<Self>)>>,
        cx: &mut Context<Self>,
    ) {
        // Last line of defence: every file operation goes through here.
        if self.read_only() {
            return self.refuse(cx);
        }
        self.busy = Some(busy.to_owned());
        cx.notify();
        let s = self.ctx.session.clone();
        let sc = script.clone();
        let root = self.ctx.server.user == "root";
        crate::remote::run(cx, move || s.exec(&sc), move |v: &mut Self, out, cx| match out {
            Ok(o) if o.ok() => v.op_done(Ok(ok), after, cx),
            Ok(o) if model::is_denied(&o.stderr) && !root => {
                let session = v.ctx.session.clone();
                v.busy = Some("Waiting for sudo…".into());
                sudo_exec(cx, &session, sudo_script.unwrap_or(script), move |v: &mut Self, out, cx| match out {
                    Ok(o) if o.ok() => v.op_done(Ok(ok), after, cx),
                    Ok(o) => v.op_done(Err(op_error(&o, verb, &name)), None, cx),
                    Err(e) => v.op_done(Err(format!("{e:#}")), None, cx),
                });
            }
            Ok(o) => v.op_done(Err(op_error(&o, verb, &name)), None, cx),
            Err(e) => v.op_done(Err(format!("{e:#}")), None, cx),
        })
        .detach();
    }

    fn op_done(&mut self, r: Result<String, String>, after: Option<Box<dyn FnOnce(&mut Self, &mut Context<Self>)>>, cx: &mut Context<Self>) {
        self.busy = None;
        match r {
            Ok(m) => {
                if !m.is_empty() {
                    overlay::ok(cx, m);
                }
                if let Some(f) = after {
                    f(self, cx);
                }
            }
            Err(e) => overlay::err(cx, e),
        }
        self.load(cx);
    }

    fn ask_new(&mut self, folder: bool, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_write_here(cx) {
            return;
        }
        let weak = cx.entity().downgrade();
        let (title, label, submit) = if folder { ("New folder", "Folder name", "Create") } else { ("New file", "File name", "Create") };
        overlay::prompt(window, cx, title, format!("In {}", self.path), label, "", false, submit, move |name, _, cx| {
            let _ = weak.update(cx, |v, cx| v.create(name, folder, cx));
        });
    }

    fn can_write_here(&self, cx: &mut App) -> bool {
        if self.read_only() {
            self.refuse(cx);
            return false;
        }
        if !self.loaded || self.error.is_some() || self.path.is_empty() {
            overlay::err(cx, "Open a folder first.");
            return false;
        }
        true
    }

    fn create(&mut self, raw: String, folder: bool, cx: &mut Context<Self>) {
        let name = match model::validate_name(&raw) {
            Ok(n) => n,
            Err(e) => return overlay::err(cx, e),
        };
        if let Some(e) = self.entry(&name) {
            return overlay::err(cx, format!("A {} named \"{name}\" already exists here.", if e.is_dir { "folder" } else { "file" }));
        }
        let path = self.abs(&name);
        let q = sh_quote(&path);
        let script = if folder { format!("mkdir -- {q}") } else { format!("if [ -e {q} ] || [ -L {q} ]; then echo 'File exists' >&2; exit 1; fi; : > {q}") };
        self.pending_select = Some(name.clone());
        let after: Option<Box<dyn FnOnce(&mut Self, &mut Context<Self>)>> = (!folder).then(|| Box::new(move |v: &mut Self, cx: &mut Context<Self>| v.open_viewer(path, 0, cx)) as Box<dyn FnOnce(&mut Self, &mut Context<Self>)>);
        let ok = if folder { format!("Created folder {name}") } else { String::new() };
        self.run_op(if folder { "Creating folder…" } else { "Creating file…" }, script, None, "create", name, ok, after, cx);
    }

    fn ask_rename(&mut self, e: Entry, window: &mut Window, cx: &mut Context<Self>) {
        let path = self.abs(&e.name);
        if model::protected(&path) {
            return overlay::err(cx, format!("{path} is a protected system location."));
        }
        let weak = cx.entity().downgrade();
        let old = e.name.clone();
        let body = if e.is_link() { "This renames the link, not the file it points to.".to_owned() } else { String::new() };
        overlay::prompt(window, cx, format!("Rename {}", e.name), body, "New name", &e.name, false, "Rename", move |name, _, cx| {
            let old = old.clone();
            let _ = weak.update(cx, |v, cx| v.rename(old, name, cx));
        });
    }

    fn rename(&mut self, old: String, raw: String, cx: &mut Context<Self>) {
        let name = match model::validate_name(&raw) {
            Ok(n) => n,
            Err(e) => return overlay::err(cx, e),
        };
        if name == old {
            return;
        }
        if self.entry(&name).is_some() {
            return overlay::err(cx, format!("\"{name}\" already exists here. Choose a different name."));
        }
        let (a, b) = (sh_quote(&self.abs(&old)), sh_quote(&self.abs(&name)));
        let script = format!("if [ -e {b} ] || [ -L {b} ]; then echo 'File exists' >&2; exit 1; fi; mv -- {a} {b}");
        self.pending_select = Some(name.clone());
        self.run_op("Renaming…", script, None, "rename", old, format!("Renamed to {name}"), None, cx);
    }

    fn ask_delete(&mut self, sel: Vec<Entry>, cx: &mut Context<Self>) {
        if sel.is_empty() {
            return;
        }
        let paths: Vec<String> = sel.iter().map(|e| self.abs(&e.name)).collect();
        if let Some(p) = paths.iter().find(|p| model::protected(p)) {
            return overlay::err(cx, format!("{p} is a protected system location and can't be deleted here."));
        }
        let busy: Vec<&String> = paths.iter().filter(|p| self.transfers.iter().any(|t| t.active() && !t.up && &t.remote == *p)).collect();
        if !busy.is_empty() {
            return overlay::err(cx, "Some of these are being downloaded. Wait for that to finish first.");
        }
        let n = sel.len();
        let title = if n == 1 { format!("Delete {}?", sel[0].name) } else { format!("Delete {n} items?") };
        let has_dir = sel.iter().any(|e| e.ftype == 'd');
        let body = if has_dir { "This can't be undone. Folders are deleted with everything inside them." } else { "This can't be undone." };
        let mut detail = paths.iter().take(8).cloned().collect::<Vec<_>>().join("\n");
        if n > 8 {
            detail.push_str(&format!("\n…and {} more", n - 8));
        }
        let weak = cx.entity().downgrade();
        overlay::confirm(cx, title, body, Some(detail), if n == 1 { "Delete" } else { "Delete all" }, true, move |_, cx| {
            let paths = paths.clone();
            let _ = weak.update(cx, |v, cx| v.delete(paths, cx));
        });
    }

    fn delete(&mut self, paths: Vec<String>, cx: &mut Context<Self>) {
        let args = paths.iter().map(|p| sh_quote(p)).collect::<Vec<_>>().join(" ");
        let label = if paths.len() == 1 { model::basename(&paths[0]) } else { format!("{} items", paths.len()) };
        let ok = if paths.len() == 1 { format!("Deleted {label}") } else { format!("Deleted {label}") };
        for p in &paths {
            self.sizes.remove(p);
        }
        self.run_op("Deleting…", format!("rm -rf -- {args}"), None, "delete", label, ok, None, cx);
    }

    fn duplicate(&mut self, sel: Vec<Entry>, cx: &mut Context<Self>) {
        if sel.is_empty() {
            return;
        }
        let mut taken = self.taken();
        let mut plain = vec!["rc=0".to_owned()];
        let mut sudo = vec!["rc=0".to_owned()];
        let mut first = None;
        for e in &sel {
            let target = model::unique_copy_name(&taken, &e.name, e.is_dir);
            taken.insert(target.clone());
            first.get_or_insert(target.clone());
            let (a, b) = (sh_quote(&self.abs(&e.name)), sh_quote(&self.abs(&target)));
            plain.push(format!("cp -a -- {a} {b} || rc=1"));
            // A denied first attempt may have left a partial copy behind.
            sudo.push(format!("rm -rf -- {b}; cp -a -- {a} {b} || rc=1"));
        }
        plain.push("exit $rc".into());
        sudo.push("exit $rc".into());
        let label = if sel.len() == 1 { sel[0].name.clone() } else { format!("{} items", sel.len()) };
        if sel.len() == 1 {
            self.pending_select = first;
        }
        self.run_op("Duplicating…", plain.join("; "), Some(sudo.join("; ")), "duplicate", label.clone(), format!("Duplicated {label}"), None, cx);
    }

    fn ask_compress(&mut self, sel: Vec<Entry>, window: &mut Window, cx: &mut Context<Self>) {
        if sel.is_empty() {
            return;
        }
        let base = if sel.len() == 1 { format!("{}.tar.gz", sel[0].name) } else { "Archive.tar.gz".to_owned() };
        let default = model::unique_name(&self.taken(), &base);
        let names: Vec<String> = sel.iter().map(|e| e.name.clone()).collect();
        let weak = cx.entity().downgrade();
        let body = if names.len() == 1 { format!("Packs {} into a .tar.gz in this folder.", names[0]) } else { format!("Packs {} items into a .tar.gz in this folder.", names.len()) };
        overlay::prompt(window, cx, "Compress", body, "Archive name", &default, false, "Compress", move |name, _, cx| {
            let names = names.clone();
            let _ = weak.update(cx, |v, cx| v.compress(names, name, cx));
        });
    }

    fn compress(&mut self, names: Vec<String>, raw: String, cx: &mut Context<Self>) {
        let mut name = match model::validate_name(&raw) {
            Ok(n) => n,
            Err(e) => return overlay::err(cx, e),
        };
        let l = name.to_lowercase();
        if !l.ends_with(".tar.gz") && !l.ends_with(".tgz") {
            name.push_str(".tar.gz");
        }
        if self.entry(&name).is_some() {
            return overlay::err(cx, format!("\"{name}\" already exists here. Choose a different name."));
        }
        let files = names.iter().map(|n| sh_quote(n)).collect::<Vec<_>>().join(" ");
        let script = format!("cd -- {} && tar czf {} -- {files}", sh_quote(&self.path), sh_quote(&name));
        self.pending_select = Some(name.clone());
        self.run_op("Compressing…", script, None, "compress", name.clone(), format!("Created {name}"), None, cx);
    }

    fn confirm_extract(&mut self, e: Entry, cx: &mut Context<Self>) {
        let Some(kind) = model::archive_kind(&e.name) else {
            return overlay::err(cx, format!("{} isn't a .tar.gz, .tgz, .tar or .zip archive.", e.name));
        };
        let weak = cx.entity().downgrade();
        let name = e.name.clone();
        overlay::confirm(
            cx,
            format!("Extract {}?", e.name),
            "An archive with one top-level folder is extracted here; anything else goes into a new folder named after it. Files with the same names are overwritten.",
            Some(self.path.clone()),
            "Extract",
            false,
            move |_, cx| {
                let name = name.clone();
                let _ = weak.update(cx, |v, cx| v.extract(name, kind, cx));
            },
        );
    }

    fn extract(&mut self, name: String, kind: model::Archive, cx: &mut Context<Self>) {
        if self.read_only() {
            return self.refuse(cx);
        }
        let script = model::extract_script(&self.path, &name, kind);
        self.busy = Some(format!("Extracting {name}…"));
        cx.notify();
        let s = self.ctx.session.clone();
        let sc = script.clone();
        let root = self.ctx.server.user == "root";
        let done = move |v: &mut Self, out: anyhow::Result<crate::ssh::Output>, cx: &mut Context<Self>| {
            let r = match out {
                Ok(o) if o.ok() => Ok(format!("Extracted {name}")),
                Ok(o) if o.stderr.contains("RIGS_NO_ZIP_TOOL") => Err(format!("Can't open {name}: this server has no tool that reads zip files (unzip, bsdtar, python3 or busybox). Install one, for example apt install unzip.")),
                Ok(o) => Err(op_error(&o, "extract", &name)),
                Err(e) => Err(format!("{e:#}")),
            };
            v.op_done(r, None, cx);
        };
        crate::remote::run(cx, move || s.exec(&sc), move |v: &mut Self, out, cx| match out {
            Ok(o) if !o.ok() && model::is_denied(&o.stderr) && !root => {
                let session = v.ctx.session.clone();
                sudo_exec(cx, &session, script, done);
            }
            other => done(v, other, cx),
        })
        .detach();
    }

    /// Called by the permissions dialog.
    pub fn apply_chmod(&mut self, path: String, mode: u32, recursive: bool, cx: &mut Context<Self>) {
        let q = sh_quote(&path);
        let m = format!("{:04o}", mode & 0o7777);
        let script = if recursive {
            let files = format!("{:04o}", mode & 0o777);
            let dirs = format!("{:04o}", dialogs::dir_mode(mode & 0o777));
            format!("chmod {m} {q} && find {q} -mindepth 1 -type d -exec chmod {dirs} {{}} + && find {q} -mindepth 1 -type f -exec chmod {files} {{}} +")
        } else {
            format!("chmod {m} {q}")
        };
        let name = model::basename(&path);
        let shown = if mode & 0o7000 != 0 { format!("{:04o}", mode & 0o7777) } else { format!("{:03o}", mode & 0o777) };
        let ok = if recursive { format!("Applied {shown} to {name} and everything inside") } else { format!("Permissions of {name} set to {shown}") };
        self.run_op("Changing permissions…", script, None, "change permissions of", name, ok, None, cx);
    }

    // ---- folder sizes ----

    fn calc_sizes(&mut self, paths: Vec<String>, cx: &mut Context<Self>) {
        let mut added = 0;
        for p in paths {
            if p == "/" || ["/proc", "/sys", "/dev"].iter().any(|r| p == *r || p.starts_with(&format!("{r}/"))) {
                continue;
            }
            if self.du_queue.contains(&p) {
                continue;
            }
            self.sizes.insert(p.clone(), SizeState::Calc(0));
            self.du_queue.push(p);
            added += 1;
        }
        if added == 0 {
            overlay::toast(cx, Tone::Muted, "No folders to measure here.");
        }
        self.du_next(cx);
        cx.notify();
    }

    fn du_next(&mut self, cx: &mut Context<Self>) {
        if self.du_running || self.du_queue.is_empty() {
            return;
        }
        let batch: Vec<String> = std::mem::take(&mut self.du_queue);
        self.du_running = true;
        self.du_inflight = batch.iter().map(|p| (p.clone(), DuTally::default())).collect();
        self.du_buf.clear();
        let as_root = self.read_only();
        // du only reads.
        let script = model::du_script(&batch);
        let session = self.ctx.session.clone();
        if as_root && self.ctx.info.sudo != "yes" && !session.has_sudo_password() {
            // sudo needs a password Rigs doesn't have yet: ask once, without streaming.
            sudo_exec(cx, &session, script, move |v: &mut Self, out, cx| {
                if let Ok(o) = out {
                    v.du_ingest(&format!("{}\n", o.stdout), cx);
                }
                v.du_finished(cx);
            });
            return;
        }
        let (tx, rx) = async_channel::unbounded::<String>();
        match session.stream(&script, as_root, move |c| tx.send_blocking(c.to_owned()).is_ok()) {
            Ok(h) => self.du_stream = Some(h),
            Err(e) => {
                overlay::toast(cx, Tone::Danger, format!("Couldn't measure folders: {e:#}"));
                self.du_finished(cx);
                return;
            }
        }
        self._du_rx = Some(cx.spawn(async move |this, cx| {
            while let Ok(mut chunk) = rx.recv().await {
                while let Ok(more) = rx.try_recv() {
                    chunk.push_str(&more);
                }
                if this.update(cx, |v, cx| v.du_ingest(&chunk, cx)).is_err() {
                    return;
                }
                cx.background_executor().timer(Duration::from_millis(100)).await;
            }
            let _ = this.update(cx, |v, cx| v.du_finished(cx));
        }));
        cx.notify();
    }

    /// Takes the whole lines of `du` output received so far.
    fn du_ingest(&mut self, chunk: &str, cx: &mut Context<Self>) {
        self.du_buf.push_str(chunk);
        let mut changed = false;
        while let Some(i) = self.du_buf.find('\n') {
            let line: String = self.du_buf.drain(..=i).collect();
            let Some(l) = model::parse_du_line(line.trim_end_matches('\n')) else { continue };
            let path = match &l {
                model::DuLine::Dir { path, .. } | model::DuLine::Part { path, .. } => path.clone(),
                model::DuLine::Fail(p) => p.clone(),
            };
            let Some(tally) = self.du_inflight.get_mut(&path) else { continue };
            let result = match l {
                model::DuLine::Dir { parts, own, .. } => {
                    tally.parts = Some(parts);
                    tally.bytes += own;
                    tally.result()
                }
                model::DuLine::Part { bytes, .. } => {
                    tally.done += 1;
                    tally.bytes += bytes;
                    tally.result()
                }
                model::DuLine::Fail(_) => Some(None),
            };
            match result {
                Some(state) => {
                    match state {
                        Some(st) => self.sizes.insert(path.clone(), st),
                        None => self.sizes.remove(&path),
                    };
                    self.du_inflight.remove(&path);
                }
                None => {
                    let so_far = tally.bytes;
                    self.sizes.insert(path.clone(), SizeState::Calc(so_far));
                }
            }
            changed = true;
        }
        if changed {
            if self.sort == SortKey::Size {
                self.recompute();
            }
            cx.notify();
        }
    }

    /// The run ended: anything that never reported counts as too slow.
    fn du_finished(&mut self, cx: &mut Context<Self>) {
        for (p, tally) in std::mem::take(&mut self.du_inflight) {
            if matches!(self.sizes.get(&p), Some(SizeState::Calc(_))) {
                self.sizes.insert(p, SizeState::Partial(tally.bytes));
            }
        }
        self.du_stream = None;
        self._du_rx = None;
        self.du_running = false;
        if self.sort == SortKey::Size {
            self.recompute();
        }
        self.du_next(cx);
        cx.notify();
    }

    fn stop_du(&mut self) {
        self.du_stream = None;
        self._du_rx = None;
        for (p, _) in std::mem::take(&mut self.du_inflight) {
            if matches!(self.sizes.get(&p), Some(SizeState::Calc(_))) {
                self.sizes.remove(&p);
            }
        }
        self.du_buf.clear();
        self.du_running = false;
    }

    fn size_label(&self, e: &Entry) -> Option<String> {
        if !e.is_dir {
            return Some(ui::bytes(e.size as f64));
        }
        match self.sizes.get(&self.abs(&e.name)) {
            Some(SizeState::Done(n)) => Some(ui::bytes(*n as f64)),
            // Took too long: show what was counted as a lower bound.
            Some(SizeState::Partial(0)) => Some(format!("> {} s", model::DU_LIMIT)),
            Some(SizeState::Partial(n)) => Some(format!("≥ {}", ui::bytes(*n as f64))),
            // Still counting: the running total once there is one.
            Some(SizeState::Calc(0)) => None,
            Some(SizeState::Calc(n)) => Some(format!("{}…", ui::bytes(*n as f64))),
            None => Some("—".into()),
        }
    }

    // ---- transfers ----

    /// Queues downloads of remote paths to ~/Downloads.
    pub fn download_paths(&mut self, items: Vec<(String, bool)>, cx: &mut Context<Self>) {
        for (remote, is_dir) in items {
            if self.transfers.iter().any(|t| t.active() && !t.up && t.remote == remote) {
                overlay::toast(cx, Tone::Muted, format!("{} is already downloading.", model::basename(&remote)));
                continue;
            }
            let total = if is_dir {
                match self.sizes.get(&remote) {
                    Some(SizeState::Done(n)) => Some(*n),
                    _ => None,
                }
            } else {
                self.entries.iter().find(|e| self.abs(&e.name) == remote && !e.is_link()).map(|e| e.size)
            };
            self.next_id += 1;
            self.batch.0 += 1;
            let root = self.read_only() && self.ctx.info.sudo == "yes";
            self.transfers.push(Transfer {
                id: self.next_id,
                name: model::basename(&remote),
                remote: remote.clone(),
                is_dir,
                up: false,
                total,
                progress: Progress::default(),
                state: TState::Queued,
                job: if root { Job::RootDown { remote, is_dir } } else { Job::Down { remote, is_dir } },
            });
        }
        self.pump(cx);
    }

    fn pick_upload(&mut self, cx: &mut Context<Self>) {
        if !self.can_write_here(cx) {
            return;
        }
        let rx = cx.prompt_for_paths(PathPromptOptions { files: true, directories: true, multiple: true, prompt: Some("Upload".into()) });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await {
                let _ = this.update(cx, |v, cx| v.upload(paths, cx));
            }
        })
        .detach();
    }

    fn upload(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        if paths.is_empty() || !self.can_write_here(cx) {
            return;
        }
        let dir = self.path.clone();
        let paths: Vec<PathBuf> = paths
            .into_iter()
            .filter(|p| {
                let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                let busy = self.transfers.iter().any(|t| t.active() && t.up && t.remote == model::join(&dir, &name));
                if busy {
                    overlay::toast(cx, Tone::Muted, format!("{name} is already being uploaded."));
                }
                !busy && p.exists()
            })
            .collect();
        if paths.is_empty() {
            return;
        }
        let conflicts: Vec<String> = paths.iter().filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned())).filter(|n| self.entry(n).is_some()).collect();
        let probe = format!("[ -w {} ] && echo __W1 || echo __W0", sh_quote(&dir));
        crate::remote::exec(cx, &self.ctx.session, probe, move |v: &mut Self, out, cx| {
            let writable = matches!(&out, Ok(o) if o.stdout.contains("__W1"));
            let via_tmp = !writable && v.ctx.server.user != "root";
            if conflicts.is_empty() {
                v.enqueue_uploads(paths, dir, via_tmp, cx);
                return;
            }
            let weak = cx.entity().downgrade();
            let n = conflicts.len();
            let title = if n == 1 { format!("Replace {}?", conflicts[0]) } else { format!("Replace {n} items?") };
            let body = if n == 1 { "An item with this name already exists here. Uploading replaces it (folders are merged).".to_owned() } else { format!("{n} items with these names already exist here. Uploading replaces them (folders are merged).") };
            let detail = conflicts.iter().take(8).cloned().collect::<Vec<_>>().join("\n");
            overlay::confirm(cx, title, body, Some(detail), "Replace", true, move |_, cx| {
                let (paths, dir) = (paths.clone(), dir.clone());
                let _ = weak.update(cx, |v, cx| v.enqueue_uploads(paths, dir, via_tmp, cx));
            });
        })
        .detach();
    }

    fn enqueue_uploads(&mut self, paths: Vec<PathBuf>, dir: String, via_tmp: bool, cx: &mut Context<Self>) {
        if self.read_only() || self.root_for(&dir) {
            return self.refuse(cx);
        }
        if via_tmp {
            overlay::toast(cx, Tone::Muted, format!("{} isn't writable by {}; files go through /tmp and are moved in with sudo.", dir, self.ctx.server.user));
        }
        for local in paths {
            let name = local.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let is_dir = local.is_dir();
            let l2 = local.clone();
            self.next_id += 1;
            self.batch.0 += 1;
            self.transfers.push(Transfer {
                id: self.next_id,
                name: name.clone(),
                remote: model::join(&dir, &name),
                is_dir,
                up: true,
                total: Some(transfer::local_size(&l2)),
                progress: Progress::default(),
                state: TState::Queued,
                job: Job::Up { local, dir: dir.clone(), via_tmp },
            });
        }
        self.pump(cx);
    }

    fn pump(&mut self, cx: &mut Context<Self>) {
        let running = self.transfers.iter().filter(|t| matches!(t.state, TState::Running | TState::WaitingSudo)).count();
        let slots = MAX_PARALLEL.saturating_sub(running);
        let ids: Vec<u64> = self.transfers.iter().filter(|t| matches!(t.state, TState::Queued)).map(|t| t.id).take(slots).collect();
        for id in ids {
            self.start(id, cx);
        }
        self.ensure_ticker(cx);
        cx.notify();
    }

    fn start(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some(t) = self.transfers.iter_mut().find(|t| t.id == id) else { return };
        t.state = TState::Running;
        let (job, p, name, s) = (t.job.clone(), t.progress.clone(), t.name.clone(), self.ctx.session.clone());
        match job {
            Job::Down { remote, is_dir } => {
                crate::remote::run(
                    cx,
                    move || {
                        let dest = transfer::downloads_dir();
                        if is_dir { transfer::download_tree(&s, &transfer::tar_producer(&remote), &dest, &name, &p) } else { transfer::download_file(&s, &remote, &dest, &name, &p) }
                    },
                    move |v: &mut Self, res, cx| v.finish_down(id, res, cx),
                )
                .detach();
            }
            Job::RootDown { remote, is_dir } => {
                crate::remote::run(
                    cx,
                    move || {
                        let dest = transfer::downloads_dir();
                        if is_dir {
                            transfer::download_tree(&s, &format!("sudo -n bash -c {}", sh_quote(&transfer::tar_producer(&remote))), &dest, &name, &p)
                        } else {
                            transfer::download_stream(&s, &format!("sudo -n cat -- {}", sh_quote(&remote)), &dest, &name, &p)
                        }
                    },
                    move |v: &mut Self, res, cx| v.finish_down(id, res, cx),
                )
                .detach();
            }
            Job::Staged { tmp, is_dir } => {
                crate::remote::run(
                    cx,
                    move || {
                        let dest = transfer::downloads_dir();
                        let r = if is_dir { transfer::download_tree(&s, &format!("cat -- {}", sh_quote(&tmp)), &dest, &name, &p) } else { transfer::download_file(&s, &tmp, &dest, &name, &p) };
                        let _ = s.exec(&format!("rm -f -- {}", sh_quote(&tmp)));
                        r
                    },
                    move |v: &mut Self, res, cx| v.finish_down(id, res, cx),
                )
                .detach();
            }
            Job::Up { local, dir, via_tmp } => {
                crate::remote::run(
                    cx,
                    move || -> anyhow::Result<Option<String>> {
                        if via_tmp {
                            let o = s.exec("mktemp -d /tmp/.rigs-up.XXXXXX")?;
                            let tmp = o.stdout.trim().to_owned();
                            if !o.ok() || !tmp.starts_with('/') {
                                anyhow::bail!("Couldn't create a temp folder: {}", o.stderr.trim());
                            }
                            if let Err(e) = transfer::upload(&s, &local, &tmp, &p) {
                                let _ = s.exec(&format!("rm -rf -- {}", sh_quote(&tmp)));
                                return Err(e);
                            }
                            Ok(Some(tmp))
                        } else {
                            transfer::upload(&s, &local, &dir, &p).map(|_| None)
                        }
                    },
                    move |v: &mut Self, res, cx| v.finish_up(id, res, cx),
                )
                .detach();
            }
        }
    }

    fn ensure_ticker(&mut self, cx: &mut Context<Self>) {
        if self.ticking || !self.transfers.iter().any(|t| t.active()) {
            return;
        }
        self.ticking = true;
        self._ticker = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(250)).await;
                let keep = this
                    .update(cx, |v, cx| {
                        let active = v.transfers.iter().any(|t| t.active());
                        if active {
                            cx.notify();
                        } else {
                            v.ticking = false;
                        }
                        active
                    })
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        }));
    }

    fn finish_down(&mut self, id: u64, res: anyhow::Result<transfer::Fetched>, cx: &mut Context<Self>) {
        let small = self.batch.0 <= 3;
        let root = self.ctx.server.user == "root";
        let Some(t) = self.transfers.iter_mut().find(|t| t.id == id) else { return };
        let mut escalate = false;
        match res {
            Ok(f) => {
                self.batch.1 += 1;
                let label = f.local.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| t.name.clone());
                if f.skipped > 0 {
                    overlay::toast(cx, Tone::Warn, format!("Downloaded {label}, but {} file{} couldn't be read and {} left out. Use Retry with sudo to include them.", f.skipped, plural(f.skipped), if f.skipped == 1 { "was" } else { "were" }));
                } else if small {
                    overlay::ok(cx, format!("Downloaded {label} to Downloads"));
                }
                t.state = TState::Done { local: Some(f.local), skipped: f.skipped };
            }
            Err(_) if t.progress.cancel.load(std::sync::atomic::Ordering::Relaxed) => t.state = TState::Cancelled,
            Err(e) => {
                let msg = format!("{e:#}");
                if model::is_denied(&msg) && matches!(t.job, Job::Down { .. }) && !root {
                    escalate = true;
                } else {
                    self.batch.2 += 1;
                    overlay::err(cx, format!("Couldn't download {}: {}", t.name, first_line(&msg)));
                    t.state = TState::Failed(first_line(&msg));
                }
            }
        }
        if escalate {
            self.escalate(id, cx);
        }
        self.after_transfer(cx);
    }

    /// Copies a root-only file or folder to a temp file with sudo, then
    /// downloads that.
    fn escalate(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some(t) = self.transfers.iter_mut().find(|t| t.id == id) else { return };
        t.state = TState::WaitingSudo;
        let (remote, is_dir) = (t.remote.clone(), t.is_dir);
        let q = sh_quote(&remote);
        let script = if is_dir {
            format!(
                "t=$(mktemp /tmp/.rigs-dl.XXXXXX) || exit 1; p=$(readlink -f -- {q} 2>/dev/null || echo {q}); cd -- \"$(dirname -- \"$p\")\" && tar cf \"$t\" -- \"$(basename -- \"$p\")\" 2>/dev/null; chown \"${{SUDO_USER:-$(id -un)}}\" \"$t\"; printf '__TMP__%s\\n' \"$t\""
            )
        } else {
            format!("t=$(mktemp /tmp/.rigs-dl.XXXXXX) || exit 1; cat -- {q} > \"$t\" || {{ rm -f \"$t\"; exit 1; }}; chown \"${{SUDO_USER:-$(id -un)}}\" \"$t\"; printf '__TMP__%s\\n' \"$t\"")
        };
        let session = self.ctx.session.clone();
        sudo_exec(cx, &session, script, move |v: &mut Self, out, cx| {
            let tmp = match &out {
                Ok(o) => o.stdout.lines().find_map(|l| l.trim().strip_prefix("__TMP__").map(str::to_owned)),
                Err(_) => None,
            };
            let Some(t) = v.transfers.iter_mut().find(|t| t.id == id) else { return };
            if matches!(t.state, TState::Cancelled) {
                if let Some(tmp) = tmp {
                    let _ = v.ctx.session.exec(&format!("rm -f -- {}", sh_quote(&tmp)));
                }
                return;
            }
            match tmp {
                Some(tmp) => {
                    t.job = Job::Staged { tmp, is_dir };
                    t.progress = Progress::default();
                    t.state = TState::Queued;
                    v.pump(cx);
                }
                None => {
                    let why = match out {
                        Ok(o) => op_error(&o, "download", &t.name),
                        Err(e) => format!("{e:#}"),
                    };
                    v.batch.2 += 1;
                    t.state = TState::Failed(why.clone());
                    overlay::err(cx, why);
                    v.after_transfer(cx);
                }
            }
        });
    }

    fn finish_up(&mut self, id: u64, res: anyhow::Result<Option<String>>, cx: &mut Context<Self>) {
        let small = self.batch.0 <= 3;
        let Some(t) = self.transfers.iter_mut().find(|t| t.id == id) else { return };
        match res {
            Ok(None) => {
                self.batch.1 += 1;
                if small {
                    overlay::ok(cx, format!("Uploaded {}", t.name));
                }
                t.state = TState::Done { local: None, skipped: 0 };
                self.pending_select = Some(t.name.clone());
            }
            Ok(Some(tmp)) => {
                // Staged in /tmp: move it into place as root.
                t.state = TState::WaitingSudo;
                let Job::Up { dir, .. } = t.job.clone() else { return };
                let (src, dst, d, tq) = (sh_quote(&model::join(&tmp, &t.name)), sh_quote(&model::join(&dir, &t.name)), sh_quote(&dir), sh_quote(&tmp));
                let script = format!("if [ -d {dst} ] && [ -d {src} ]; then cp -a {src}/. {dst}/ && rm -rf -- {tq}; else mv -f -- {src} {d}/ && rmdir -- {tq}; fi");
                let session = self.ctx.session.clone();
                sudo_exec(cx, &session, script, move |v: &mut Self, out, cx| {
                    let Some(t) = v.transfers.iter_mut().find(|t| t.id == id) else { return };
                    match out {
                        Ok(o) if o.ok() => {
                            v.batch.1 += 1;
                            if small {
                                overlay::ok(cx, format!("Uploaded {} with sudo", t.name));
                            }
                            t.state = TState::Done { local: None, skipped: 0 };
                        }
                        other => {
                            let why = match other {
                                Ok(o) => op_error(&o, "upload", &t.name),
                                Err(e) => format!("{e:#}"),
                            };
                            let _ = v.ctx.session.exec(&format!("rm -rf -- {tq}"));
                            v.batch.2 += 1;
                            overlay::err(cx, why.clone());
                            t.state = TState::Failed(why);
                        }
                    }
                    v.after_transfer(cx);
                });
                return;
            }
            Err(_) if t.progress.cancel.load(std::sync::atomic::Ordering::Relaxed) => t.state = TState::Cancelled,
            Err(e) => {
                let msg = first_line(&format!("{e:#}"));
                let why = if model::is_denied(&msg) { format!("Couldn't upload {}: permission denied.", t.name) } else { format!("Couldn't upload {}: {msg}", t.name) };
                self.batch.2 += 1;
                overlay::err(cx, why);
                t.state = TState::Failed(msg);
            }
        }
        self.after_transfer(cx);
    }

    fn after_transfer(&mut self, cx: &mut Context<Self>) {
        if self.transfers.iter().any(|t| t.active()) {
            self.pump(cx);
            return;
        }
        let (total, ok, failed) = self.batch;
        if total > 3 {
            if failed == 0 {
                overlay::ok(cx, format!("{ok} transfers finished"));
            } else {
                overlay::toast(cx, Tone::Warn, format!("{ok} transfers finished, {failed} failed"));
            }
        }
        self.batch = (0, 0, 0);
        if self.transfers.iter().any(|t| t.up) {
            self.load(cx);
        }
        cx.notify();
    }

    fn abort(&mut self, id: u64, cx: &mut Context<Self>) {
        if let Some(t) = self.transfers.iter_mut().find(|t| t.id == id) {
            t.progress.abort();
            if matches!(t.state, TState::Queued | TState::WaitingSudo) {
                t.state = TState::Cancelled;
            }
        }
        self.after_transfer(cx);
    }

    // ---- rendering ----

    fn toolbar(&self, t: &Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let nav = |id: &'static str, icon: &'static str, tip: &str, enabled: bool, f: fn(&mut Self, &mut Window, &mut Context<Self>), cx: &mut Context<Self>| {
            ui::icon_button(t, id, icon, tip, cx.listener(move |v, _, window, cx| f(v, window, cx))).when(!enabled, |d| d.opacity(0.35))
        };
        let path_bar = if self.editing_path {
            div().flex_1().min_w_0().child(ui::mono_field(t, "fm-path", &self.path_input)).into_any_element()
        } else {
            self.breadcrumb(t, cx).into_any_element()
        };
        h_flex()
            .gap(px(2.))
            .items_center()
            .child(nav("fm-back", "arrow-left", "Back (⌘[)", !self.back.is_empty(), Self::go_back, cx))
            .child(nav("fm-fwd", "arrow-right", "Forward (⌘])", !self.fwd.is_empty(), Self::go_forward, cx))
            .child(nav("fm-up", "arrow-up", "Up one level (⌘↑)", self.path != "/", Self::go_up, cx))
            .child(div().w(px(6.)))
            .child(path_bar)
            .child(div().w(px(6.)))
            .child(ui::icon_button(
                t,
                "fm-home",
                "home",
                "Home folder",
                cx.listener(|v, _, window, cx| {
                    let h = v.home.clone();
                    if !h.is_empty() {
                        v.go(h, window, cx);
                    }
                }),
            ))
            .child(if self.loading && self.loaded {
                div().size(px(26.)).flex().items_center().justify_center().child(ui::spinner("fm-refreshing", 14., t.dim)).into_any_element()
            } else {
                ui::icon_button(t, "fm-refresh", "refresh-cw", "Refresh (⌘R)", cx.listener(|v, _, _, cx| v.reload(cx))).into_any_element()
            })
            .child(self.bookmarks_menu(t, cx))
    }

    fn breadcrumb(&self, t: &Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let segs: Vec<&str> = self.path.split('/').filter(|s| !s.is_empty()).collect();
        let n = segs.len();
        let prefix = |i: usize| format!("/{}", segs[..=i].join("/"));
        let shown: Vec<Option<usize>> = if n > 5 { vec![Some(0), None, Some(n - 3), Some(n - 2), Some(n - 1)] } else { (0..n).map(Some).collect() };
        let (hover, fg, muted, dim) = (t.control_hover, t.foreground, t.muted, t.dim);
        let crumb = |id: SharedString, label: String, target: Option<String>, last: bool, cx: &mut Context<Self>| {
            div()
                .id(id)
                .flex_none()
                .max_w(px(220.))
                .truncate()
                .px(px(6.))
                .h(px(22.))
                .flex()
                .items_center()
                .rounded(px(4.))
                .text_color(if last { fg } else { muted })
                .when(last, |d| d.font_weight(FontWeight::MEDIUM))
                .when_some(target, |d, p| {
                    d.cursor_pointer().hover(move |s| s.bg(hover).text_color(fg)).on_click(cx.listener(move |v, _, window, cx| v.go(p.clone(), window, cx)))
                })
                .child(label)
        };
        let mut row = h_flex()
            .id("fm-crumbs")
            .flex_1()
            .min_w_0()
            .h(px(30.))
            .px(px(4.))
            .gap(px(1.))
            .items_center()
            .rounded(px(6.))
            .bg(t.control)
            .border_1()
            .border_color(t.border)
            .overflow_hidden()
            .font_family(MONO)
            .text_size(px(12.))
            .child(
                div()
                    .id("crumb-root")
                    .flex_none()
                    .size(px(22.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(4.))
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover))
                    .on_click(cx.listener(|v, _, window, cx| v.go("/".into(), window, cx)))
                    .child(ui::icon("hard-drive", 13., if n == 0 { fg } else { muted })),
            );
        for (k, s) in shown.into_iter().enumerate() {
            row = row.child(ui::icon("chevron-right", 12., dim));
            row = match s {
                None => row.child(div().px(px(4.)).text_color(dim).child("…")),
                Some(i) => {
                    let last = i + 1 == n;
                    row.child(crumb(SharedString::from(format!("crumb-{k}")), segs[i].to_owned(), (!last).then(|| prefix(i)), last, cx))
                }
            };
        }
        row.child(
            div()
                .id("crumb-edit")
                .flex_1()
                .min_w(px(28.))
                .h_full()
                .flex()
                .items_center()
                .justify_end()
                .pr(px(4.))
                .cursor_text()
                .on_click(cx.listener(|v, _, window, cx| v.edit_path(window, cx)))
                .tooltip(|_, cx| cx.new(|_| ui::Tip("Type a path".into())).into())
                .child(ui::icon("square-pen", 12., dim)),
        )
        .child({
            let on = self.bookmarks.iter().any(|b| *b == self.path);
            let accent = t.accent;
            div()
                .id("crumb-star")
                .flex_none()
                .size(px(22.))
                .mr(px(2.))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(4.))
                .cursor_pointer()
                .hover(move |s| s.bg(hover))
                .tooltip(move |_, cx| cx.new(|_| ui::Tip(if on { "Remove bookmark (⌘D)" } else { "Bookmark this folder (⌘D)" }.into())).into())
                .on_click(cx.listener(|v, _, _, cx| v.toggle_bookmark(cx)))
                .child(if on { ui::icon("star-filled", 13., accent) } else { ui::icon("star", 13., dim) })
        })
    }

    fn edit_path(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editing_path = true;
        let p = self.path.clone();
        self.path_input.update(cx, |s, cx| {
            s.set_value(p, window, cx);
            s.focus(window, cx);
            s.select_all(window, cx);
        });
        cx.notify();
    }

    fn filter_row(&self, t: &Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let weak = cx.entity().downgrade();
        // Until the listing is back we don't know whether this folder needs the
        // read-only root view, so write controls stay hidden while loading.
        let ro = self.read_only() || !self.loaded;
        let n = self.selected.len();
        let mut right: Vec<AnyElement> = vec![];
        if n > 0 {
            right.push(ui::pill(t, format!("{n} selected"), Tone::Accent).into_any_element());
            right.push(ui::button("fm-dl", "Download").icon("download").small().on_click(cx.listener(|v, _, w, cx| v.act(Act::Download, w, cx))).render(t).into_any_element());
            if !ro {
                right.push(ui::button("fm-del", "Delete").icon("trash-2").small().kind(ui::Kind::Danger).on_click(cx.listener(|v, _, w, cx| v.act(Act::Delete, w, cx))).render(t).into_any_element());
            }
            right.push(
                ui::button("fm-more", "")
                    .icon("ellipsis")
                    .small()
                    .tooltip("More actions")
                    .on_click(cx.listener(|v, ev: &ClickEvent, _, cx| {
                        v.menu = Some(Menu { pos: ev.position(), on_item: true });
                        cx.notify();
                    }))
                    .render(t)
                    .into_any_element(),
            );
            right.push(ui::icon_button(t, "fm-clear", "x", "Clear selection (Esc)", cx.listener(|v, _, _, cx| {
                v.selected.clear();
                cx.notify();
            }))
            .into_any_element());
        } else {
            right.push(ui::button("fm-sizes", "Folder sizes").icon("hard-drive").small().loading(self.du_running).tooltip("Measure every folder here, in parallel on the server").on_click(cx.listener(|v, _, w, cx| v.act(Act::CalcSize, w, cx))).render(t).into_any_element());
            if !ro {
                right.push(ui::icon_button(t, "fm-newdir", "folder-plus", "New folder", cx.listener(|v, _, w, cx| v.act(Act::NewFolder, w, cx))).into_any_element());
                right.push(ui::icon_button(t, "fm-newfile", "file-plus", "New file", cx.listener(|v, _, w, cx| v.act(Act::NewFile, w, cx))).into_any_element());
                right.push(ui::primary("fm-upload", "Upload").icon("upload").small().tooltip("Upload files or folders here. You can also drop them from Finder.").on_click(cx.listener(|v, _, w, cx| v.act(Act::Upload, w, cx))).render(t).into_any_element());
            }
        }
        if self.can_root() {
            let manual = self.root == RootView::Manual;
            let btn = ui::button("fm-root", if manual { "Viewing as root" } else { "View as root" }).icon("shield").small();
            let btn = if manual { btn.kind(ui::Kind::Primary) } else { btn };
            right.push(
                btn
                    .tooltip(if manual { "Turn off to browse as the login user again" } else { "Browse every folder as root, read-only. Nothing can be changed." })
                    .on_click(cx.listener(|v, _, _, cx| v.toggle_root(cx)))
                    .render(t)
                    .into_any_element(),
            );
        }
        h_flex()
            .gap(px(8.))
            .items_center()
            .child(div().w(px(240.)).child(ui::text_field(t, "fm-search", &self.search)))
            .child(
                ui::icon_button(t, "fm-hidden", if self.show_hidden { "eye" } else { "eye-off" }, if self.show_hidden { "Hide hidden files" } else { "Show hidden files" }, cx.listener(|v, _, w, cx| v.act(Act::ToggleHidden, w, cx)))
                    .when(self.show_hidden, |d| d.bg(t.control)),
            )
            .child(ui::segmented(t, "fm-view", &[(ViewMode::List, "List"), (ViewMode::Grid, "Grid")], &self.view, move |m, _, cx| {
                let _ = weak.update(cx, |v, cx| {
                    v.view = m;
                    cx.notify();
                });
            }))
            .child(div().flex_1())
            .children(right)
    }

    fn header(&self, t: &Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let col = |id: &'static str, label: &'static str, key: SortKey, w: Option<f32>, right: bool, cx: &mut Context<Self>| {
            let active = self.sort == key;
            let arrow = if self.desc { "arrow-down" } else { "arrow-up" };
            let hover = t.foreground;
            h_flex()
                .id(id)
                .gap(px(4.))
                .items_center()
                .when_some(w, |d, w| d.w(px(w)).flex_none())
                .when(w.is_none(), |d| d.flex_1().min_w_0())
                .when(right, |d| d.justify_end())
                .cursor_pointer()
                .hover(move |s| s.text_color(hover))
                .on_click(cx.listener(move |v, _, _, cx| v.set_sort(key, cx)))
                .child(ui::th(t, label).when(active, |d| d.text_color(t.foreground)))
                .when(active, |d| d.child(ui::icon(arrow, 11., t.muted)))
        };
        h_flex()
            .id("fm-head")
            .h(px(30.))
            .px(px(10.))
            .gap(px(10.))
            .items_center()
            .border_b_1()
            .border_color(t.subtle_border)
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(div().w(px(16.)))
            .child(col("fm-h-name", "NAME", SortKey::Name, None, false, cx))
            .child(col("fm-h-size", "SIZE", SortKey::Size, Some(W_SIZE), true, cx))
            .child(col("fm-h-mod", "MODIFIED", SortKey::Modified, Some(W_MOD), false, cx))
            .child(col("fm-h-perm", "PERMISSIONS", SortKey::Perms, Some(W_PERM), false, cx))
            .child(col("fm-h-owner", "OWNER", SortKey::Owner, Some(W_OWNER), false, cx))
    }

    fn icon_for(&self, t: &Theme, e: &Entry, size: f32) -> AnyElement {
        let kind = model::kind_of(e);
        let color = match kind {
            FileKind::Folder => t.accent,
            FileKind::Image => t.ansi[5],
            FileKind::Code => t.ansi[2],
            FileKind::Config => t.ansi[3],
            FileKind::Archive => t.working,
            _ => t.muted,
        };
        let color = if e.broken { t.danger } else { color };
        let base = ui::icon(model::kind_icon(kind), size, color);
        if e.is_link() {
            div()
                .relative()
                .flex_none()
                .size(px(size))
                .child(base)
                .child(div().absolute().right(px(-4.)).bottom(px(-3.)).rounded(px(3.)).bg(t.card).child(ui::icon("link-2", size * 0.6, if e.broken { t.danger } else { t.muted })))
                .into_any_element()
        } else {
            base.into_any_element()
        }
    }

    fn render_rows(&mut self, range: std::ops::Range<usize>, _: &mut Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let t = ui::t(cx);
        let skew = self.skew(cx);
        range.filter_map(|ix| self.visible.get(ix).map(|&i| self.entries[i].clone())).enumerate().map(|(k, e)| self.row(&t, k, e, skew, cx)).collect()
    }

    fn row(&self, t: &Theme, _k: usize, e: Entry, skew: i64, cx: &mut Context<Self>) -> AnyElement {
        let sel = self.selected.contains(&e.name);
        let (n1, n2) = (e.name.clone(), e.name.clone());
        let hover = t.row_hover;
        let size = self.size_label(&e);
        let name_color = if e.hidden() { t.muted } else { t.foreground };
        h_flex()
            .id(SharedString::from(format!("fm-row-{}", e.name)))
            .w_full()
            .h(px(ROW_H))
            .px(px(10.))
            .gap(px(10.))
            .items_center()
            .text_size(px(12.5))
            .when(sel, |d| d.bg(t.selected))
            .when(!sel, |d| d.hover(move |s| s.bg(hover)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |v, ev: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    v.click_row(&n1, ev.modifiers, ev.click_count, window, cx);
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |v, ev: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    v.context_row(&n2, ev.position, window, cx);
                }),
            )
            .child(div().w(px(16.)).flex_none().flex().justify_center().child(self.icon_for(t, &e, 15.)))
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(8.))
                    .items_center()
                    .child(div().min_w_0().truncate().text_color(name_color).when(e.is_dir, |d| d.font_weight(FontWeight::MEDIUM)).child(e.name.clone()))
                    .when_some(e.link.clone(), |d, target| {
                        d.child(div().min_w(px(40.)).truncate().text_size(px(11.5)).text_color(if e.broken { t.danger } else { t.dim }).when(e.broken, |d| d.line_through()).child(format!("→ {target}")))
                    }),
            )
            .child(
                h_flex().w(px(W_SIZE)).flex_none().justify_end().font_family(MONO).text_size(px(11.5)).text_color(t.muted).child(match size {
                    Some(s) => div().child(s).into_any_element(),
                    None => ui::spinner(SharedString::from(format!("du-{}", e.name)), 12., t.dim).into_any_element(),
                }),
            )
            .child(div().w(px(W_MOD)).flex_none().truncate().text_size(px(12.)).text_color(t.muted).child(model::fmt_time(e.mtime, skew)))
            .child(div().w(px(W_PERM)).flex_none().font_family(MONO).text_size(px(11.5)).text_color(t.dim).child(model::perm_string(e.ftype, e.mode)))
            .child(div().w(px(W_OWNER)).flex_none().truncate().text_size(px(12.)).text_color(t.muted).child(if e.owner == e.group { e.owner.clone() } else { format!("{}:{}", e.owner, e.group) }))
            .into_any_element()
    }

    fn grid(&self, t: &Theme, skew: i64, cx: &mut Context<Self>) -> impl IntoElement {
        let hover = t.row_hover;
        let cards = self.visible.iter().take(GRID_CAP).map(|&i| {
            let e = &self.entries[i];
            let sel = self.selected.contains(&e.name);
            let (n1, n2) = (e.name.clone(), e.name.clone());
            let meta = if e.is_dir { self.size_label(e).filter(|s| s != "—").unwrap_or_else(|| model::fmt_time(e.mtime, skew)) } else { ui::bytes(e.size as f64) };
            v_flex()
                .id(SharedString::from(format!("fm-card-{}", e.name)))
                .w(px(116.))
                .h(px(108.))
                .p(px(8.))
                .gap(px(6.))
                .items_center()
                .justify_center()
                .rounded(px(8.))
                .border_1()
                .border_color(if sel { alpha(t.accent, 0.6) } else { gpui::transparent_black() })
                .when(sel, |d| d.bg(t.selected))
                .when(!sel, |d| d.hover(move |s| s.bg(hover)))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |v, ev: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        v.click_row(&n1, ev.modifiers, ev.click_count, window, cx);
                    }),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |v, ev: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        v.context_row(&n2, ev.position, window, cx);
                    }),
                )
                .child(div().size(px(44.)).rounded(px(10.)).bg(t.control).flex().items_center().justify_center().child(self.icon_for(t, e, 22.)))
                .child(div().w_full().text_center().truncate().text_size(px(12.)).text_color(if e.hidden() { t.muted } else { t.foreground }).child(e.name.clone()))
                .child(div().w_full().text_center().truncate().text_size(px(10.5)).text_color(t.dim).child(meta))
        });
        div()
            .id("fm-grid")
            .size_full()
            .overflow_y_scroll()
            .track_scroll(&self.grid_scroll)
            .p(px(10.))
            .child(div().flex().flex_wrap().gap(px(6.)).children(cards))
            .when(self.visible.len() > GRID_CAP, |d| {
                d.child(div().pt(px(10.)).text_size(px(12.)).text_color(t.muted).child(format!("Showing the first {GRID_CAP} of {} items. Switch to List to see them all.", self.visible.len())))
            })
    }

    fn body(&self, t: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let user = self.ctx.server.user.clone();
        if let Some(e) = &self.error {
            let mut actions = vec![ui::button("fm-retry", "Try again").icon("refresh-cw").on_click(cx.listener(|v, _, _, cx| v.reload(cx))).render(t).into_any_element()];
            if !self.back.is_empty() {
                actions.push(ui::button("fm-goback", "Go back").icon("arrow-left").on_click(cx.listener(|v, _, w, cx| v.go_back(w, cx))).render(t).into_any_element());
            }
            if self.path != self.home {
                actions.push(ui::button("fm-gohome", "Home").icon("home").on_click(cx.listener(|v, _, w, cx| {
                    let h = v.home.clone();
                    v.go(h, w, cx)
                }))
                .render(t)
                .into_any_element());
            }
            let icon = match e {
                ListError::Missing => "folder",
                ListError::Denied | ListError::NoTraverse => "lock",
                _ => "triangle-alert",
            };
            return div().size_full().flex().items_center().justify_center().child(ui::empty_state(t, icon, e.title(), e.body(&user), actions)).into_any_element();
        }
        if !self.loaded {
            return v_flex()
                .p(px(10.))
                .gap(px(10.))
                .children((0..10).map(|i| {
                    h_flex()
                        .gap(px(10.))
                        .items_center()
                        .child(ui::skeleton(t, px(16.).into(), 14.))
                        .child(ui::skeleton(t, px(140. + (i * 37 % 160) as f32).into(), 12.))
                        .child(div().flex_1())
                        .child(ui::skeleton(t, px(60.).into(), 12.))
                        .child(ui::skeleton(t, px(90.).into(), 12.))
                }))
                .into_any_element();
        }
        if self.visible.is_empty() {
            let (title, body) = if !self.query.is_empty() {
                (format!("No matches for “{}”", self.query), "Try a different name or clear the filter.".to_owned())
            } else if !self.entries.is_empty() {
                ("Only hidden files here".to_owned(), format!("{} hidden item{}. Use the eye button to show them.", self.entries.len(), plural(self.entries.len())))
            } else {
                ("This folder is empty".to_owned(), if self.read_only() { "Nothing in here.".to_owned() } else { "Drop files here from Finder, or use Upload.".to_owned() })
            };
            return div().size_full().flex().items_center().justify_center().child(ui::empty_state(t, "folder-open", title, body, vec![])).into_any_element();
        }
        match self.view {
            ViewMode::List => v_flex()
                .size_full()
                .child(self.header(t, cx))
                .child(
                    uniform_list("fm-list", self.visible.len(), cx.processor(|v: &mut Self, range: std::ops::Range<usize>, window, cx| v.render_rows(range, window, cx)))
                        .track_scroll(&self.list_scroll)
                        .flex_1()
                        .pb(px(8.)),
                )
                .into_any_element(),
            ViewMode::Grid => self.grid(t, self.skew(cx), cx).into_any_element(),
        }
    }

    fn menu_items(&self) -> Vec<Option<MenuItem>> {
        let items = self.all_menu_items();
        if !self.read_only() {
            return items;
        }
        // Read-only: no write actions, and no stray separators left behind.
        let mut out: Vec<Option<MenuItem>> = vec![];
        for i in items {
            match i {
                Some(m) if writes(m.act) => {}
                Some(mut m) => {
                    if m.act == Act::Open && m.label == "Open in editor" {
                        m.label = "View".into();
                        m.icon = "eye";
                    }
                    out.push(Some(m));
                }
                None if out.last().is_some_and(|l| l.is_some()) => out.push(None),
                None => {}
            }
        }
        while out.last().is_some_and(|l| l.is_none()) {
            out.pop();
        }
        out
    }

    fn all_menu_items(&self) -> Vec<Option<MenuItem>> {
        let Some(menu) = &self.menu else { return vec![] };
        if !menu.on_item {
            return vec![
                item(Act::NewFolder, "folder-plus", "New folder"),
                item(Act::NewFile, "file-plus", "New file"),
                item(Act::Upload, "upload", "Upload…"),
                None,
                item(Act::CalcSize, "hard-drive", "Calculate folder sizes"),
                item(Act::ToggleHidden, if self.show_hidden { "eye-off" } else { "eye" }, if self.show_hidden { "Hide hidden files" } else { "Show hidden files" }),
                item(Act::SelectAll, "square-check", "Select all"),
                item(Act::CopyCwd, "copy", "Copy folder path"),
                None,
                item(Act::Refresh, "refresh-cw", "Refresh"),
            ];
        }
        let sel = self.selection();
        let n = sel.len();
        let mut v = vec![];
        if n == 1 {
            let e = &sel[0];
            let archive = model::archive_kind(&e.name).is_some();
            if e.is_dir {
                v.push(item(Act::Open, "folder-open", "Open"));
            } else if archive {
                v.push(item(Act::Extract, "archive-restore", "Extract here…"));
            } else {
                let label = match model::kind_of(e) {
                    FileKind::Image => "View",
                    FileKind::Media | FileKind::Doc => "Info",
                    _ => "Open in editor",
                };
                v.push(item(Act::Open, if label == "Open in editor" { "square-pen" } else { "eye" }, label));
            }
            v.push(item(Act::Download, "download", if e.is_dir { "Download folder" } else { "Download" }).map(|mut m| {
                m.disabled = e.broken;
                m
            }));
            if e.ftype == 'd' {
                v.push(item(Act::CalcSize, "hard-drive", "Calculate size"));
            }
            v.push(None);
            v.push(item(Act::Rename, "pencil", "Rename…"));
            v.push(item(Act::Duplicate, "copy", "Duplicate"));
            v.push(item(Act::Compress, "archive", "Compress to .tar.gz…"));
            v.push(item(Act::Perms, "lock", "Permissions…").map(|mut m| {
                m.disabled = e.is_link();
                m
            }));
            v.push(item(Act::CopyPath, "clipboard-copy", "Copy path"));
            v.push(None);
            v.push(item(Act::Delete, "trash-2", "Delete…").map(|mut m| {
                m.danger = true;
                m
            }));
        } else if n > 1 {
            v.push(item(Act::Download, "download", format!("Download {n} items")));
            v.push(item(Act::Compress, "archive", format!("Compress {n} items…")));
            v.push(item(Act::Duplicate, "copy", format!("Duplicate {n} items")));
            if sel.iter().any(|e| e.ftype == 'd') {
                v.push(item(Act::CalcSize, "hard-drive", "Calculate sizes"));
            }
            v.push(item(Act::CopyPath, "clipboard-copy", format!("Copy {n} paths")));
            v.push(None);
            v.push(item(Act::Delete, "trash-2", format!("Delete {n} items…")).map(|mut m| {
                m.danger = true;
                m
            }));
        }
        v
    }

    fn render_menu(&self, t: &Theme, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let menu = self.menu.as_ref()?;
        let items = self.menu_items();
        if items.is_empty() {
            return None;
        }
        let hover = t.hover;
        let header = if menu.on_item {
            let sel = self.selection();
            Some(if sel.len() == 1 { sel[0].name.clone() } else { format!("{} items", sel.len()) })
        } else {
            None
        };
        let el = v_flex()
            .id("fm-menu")
            .occlude()
            .w(px(224.))
            .py(px(4.))
            .rounded(px(8.))
            .bg(t.popover)
            .border_1()
            .border_color(t.border)
            .shadow_lg()
            .on_mouse_down_out(cx.listener(|v, _, _, cx| {
                v.menu = None;
                cx.notify();
            }))
            .when_some(header, |d, h| d.child(div().px(px(12.)).pt(px(4.)).pb(px(6.)).text_size(px(11.)).font_weight(FontWeight::MEDIUM).text_color(t.dim).truncate().child(h)))
            .children(items.into_iter().enumerate().map(|(i, it)| match it {
                None => div().h(px(1.)).mx(px(8.)).my(px(4.)).bg(t.subtle_border).into_any_element(),
                Some(mi) => {
                    let color = if mi.danger { t.danger } else { t.foreground };
                    let act = mi.act;
                    h_flex()
                        .id(("fm-mi", i))
                        .h(px(26.))
                        .mx(px(4.))
                        .px(px(8.))
                        .gap(px(9.))
                        .items_center()
                        .rounded(px(5.))
                        .text_size(px(12.5))
                        .text_color(color)
                        .when(mi.disabled, |d| d.opacity(0.4))
                        .when(!mi.disabled, |d| d.cursor_pointer().hover(move |s| s.bg(hover)).on_click(cx.listener(move |v, _, window, cx| v.act(act, window, cx))))
                        .child(ui::icon(mi.icon, 13., if mi.danger { t.danger } else { t.muted }))
                        .child(mi.label)
                        .into_any_element()
                }
            }));
        Some(deferred(anchored().position(menu.pos).snap_to_window_with_margin(px(8.)).child(el)).with_priority(1))
    }

    fn transfers_panel(&self, t: &Theme, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if self.transfers.is_empty() {
            return None;
        }
        let finished = self.transfers.iter().any(|x| !x.active());
        let rows = self.transfers.iter().rev().map(|x| {
            let id = x.id;
            let done = x.progress.done();
            let (status, color): (String, Hsla) = match &x.state {
                TState::Queued => ("Waiting…".into(), t.dim),
                TState::WaitingSudo => ("Waiting for sudo…".into(), t.warn),
                TState::Running => (
                    match x.total.filter(|n| *n > 0) {
                        Some(n) => format!("{} of {}", ui::bytes(done.min(n) as f64), ui::bytes(n as f64)),
                        None => format!("{} {}", ui::bytes(done as f64), if x.up { "sent" } else { "received" }),
                    },
                    t.muted,
                ),
                TState::Done { skipped, .. } if *skipped > 0 => (format!("Done · {skipped} unreadable file{} left out", plural(*skipped)), t.warn),
                TState::Done { .. } => (if x.up { "Uploaded".into() } else { "Saved to Downloads".into() }, t.success),
                TState::Failed(e) => (e.clone(), t.danger),
                TState::Cancelled => ("Cancelled".into(), t.dim),
            };
            let frac = match (&x.state, x.total) {
                (TState::Running, Some(n)) if n > 0 => Some((done as f32 / n as f32).min(1.)),
                (TState::Done { .. }, _) => Some(1.),
                _ => None,
            };
            let mut actions: Vec<AnyElement> = vec![];
            match &x.state {
                TState::Queued | TState::Running | TState::WaitingSudo => {
                    actions.push(ui::icon_button(t, ("tr-abort", id as usize), "circle-x", "Stop", cx.listener(move |v, _, _, cx| v.abort(id, cx))).into_any_element());
                }
                TState::Done { local, skipped } => {
                    if *skipped > 0 {
                        actions.push(ui::button(("tr-sudo", id as usize), "Retry with sudo").small().on_click(cx.listener(move |v, _, _, cx| {
                            v.batch.0 += 1;
                            v.escalate(id, cx);
                            v.ensure_ticker(cx);
                        }))
                        .render(t)
                        .into_any_element());
                    }
                    if let Some(p) = local.clone() {
                        actions.push(ui::button(("tr-reveal", id as usize), "Show in Finder").small().on_click(move |_, _, cx| cx.reveal_path(&p)).render(t).into_any_element());
                    }
                }
                _ => {}
            }
            h_flex()
                .h(px(30.))
                .px(px(16.))
                .gap(px(10.))
                .items_center()
                .child(ui::icon(if x.up { "upload" } else { "download" }, 13., t.muted))
                .child(div().w(px(200.)).flex_none().truncate().text_size(px(12.5)).text_color(t.foreground).child(if x.is_dir { format!("{}/", x.name) } else { x.name.clone() }))
                .child(div().w(px(160.)).flex_none().child(match frac {
                    Some(f) => ui::meter(t, f, if matches!(x.state, TState::Done { .. }) { t.success } else { t.accent }, 0.).into_any_element(),
                    None if matches!(x.state, TState::Running) => ui::spinner(("tr-spin", id as usize), 12., t.dim).into_any_element(),
                    None => div().into_any_element(),
                }))
                .child(div().flex_1().min_w_0().truncate().text_size(px(11.5)).text_color(color).child(status))
                .children(actions)
        });
        Some(
            v_flex()
                .flex_none()
                .border_t_1()
                .border_color(t.subtle_border)
                .bg(t.card)
                .child(
                    h_flex()
                        .h(px(28.))
                        .px(px(16.))
                        .items_center()
                        .justify_between()
                        .child(div().text_size(px(11.)).font_weight(FontWeight::MEDIUM).text_color(t.dim).child("TRANSFERS"))
                        .when(finished, |d| {
                            d.child(ui::button("tr-clear", "Clear finished").small().kind(ui::Kind::Ghost).on_click(cx.listener(|v, _, _, cx| {
                                v.transfers.retain(|x| x.active());
                                cx.notify();
                            }))
                            .render(t))
                        }),
                )
                .child(div().id("tr-list").max_h(px(150.)).overflow_y_scroll().child(v_flex().children(rows))),
        )
    }

    fn status_bar(&self, t: &Theme) -> impl IntoElement {
        let total = self.visible.len();
        let all = self.entries.len();
        let mut left = if total == 1 { "1 item".to_owned() } else { format!("{total} items") };
        if total != all && self.loaded && self.error.is_none() {
            left.push_str(&format!(" (of {all})"));
        }
        let n = self.selected.len();
        if n > 0 {
            let sel = self.selection();
            let bytes: u64 = sel
                .iter()
                .map(|e| {
                    if e.is_dir {
                        match self.sizes.get(&self.abs(&e.name)) {
                            Some(SizeState::Done(n) | SizeState::Partial(n)) => *n,
                            _ => 0,
                        }
                    } else {
                        e.size
                    }
                })
                .sum();
            left.push_str(&format!(" · {n} selected"));
            if bytes > 0 {
                left.push_str(&format!(" ({})", ui::bytes(bytes as f64)));
            }
        }
        h_flex()
            .flex_none()
            .h(px(30.))
            .px(px(16.))
            .gap(px(12.))
            .items_center()
            .border_t_1()
            .border_color(t.subtle_border)
            .text_size(px(11.5))
            .text_color(t.muted)
            .child(left)
            .when_some(self.busy.clone(), |d, b| d.child(h_flex().gap(px(6.)).items_center().child(ui::spinner("fm-busy", 12., t.muted)).child(b)))
            .child(div().flex_1())
            .when_some(self.disk.clone(), |d, k| {
                let frac = if k.total > 0. { (k.used / k.total) as f32 } else { 0. };
                d.child(
                    h_flex()
                        .gap(px(8.))
                        .items_center()
                        .child(ui::icon("hard-drive", 12., t.dim))
                        .child(ui::meter(t, frac, ui::load_color(t, frac), 70.))
                        .child(format!("{} of {} used ({:.0}%) · {} free", ui::bytes(k.used), ui::bytes(k.total), frac * 100., ui::bytes(k.avail)))
                        .child(div().font_family(MONO).text_color(t.dim).child(k.mount.clone())),
                )
            })
    }
}

impl Render for FilesView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        let accent = t.accent;
        let ro = self.read_only();
        let banner = ro.then(|| {
            let (text, action) = if self.root == RootView::Manual {
                ("Read-only · viewing as root. Folders are listed with sudo, and nothing on the server can be changed while this is on.".to_owned(), Some(ui::button("fm-root-off", "Stop viewing as root").small().on_click(cx.listener(|v, _, _, cx| v.toggle_root(cx))).render(&t).into_any_element()))
            } else {
                (format!("Read-only · viewing as root. {} can't open this folder, so Rigs reads it with sudo. Uploads, edits, renames and deletes are switched off here.", self.ctx.server.user), None)
            };
            ui::notice(&t, Tone::Accent, "shield", text, action)
        });
        let card = v_flex()
            .id("fm-body")
            .flex_1()
            .min_h_0()
            .rounded(px(8.))
            .border_1()
            .border_color(t.subtle_border)
            .bg(t.card)
            .overflow_hidden()
            .when(!ro, |d| d.drag_over::<ExternalPaths>(move |s, _, _, _| s.border_color(accent).bg(alpha(accent, 0.06))))
            .on_drop(cx.listener(|v, paths: &ExternalPaths, _, cx| v.upload(paths.paths().to_vec(), cx)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|v, _, window, cx| {
                    window.focus(&v.focus, cx);
                    if v.menu.is_none() && !v.selected.is_empty() {
                        v.selected.clear();
                        cx.notify();
                    }
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|v, ev: &MouseDownEvent, window, cx| {
                    window.focus(&v.focus, cx);
                    if v.loaded && v.error.is_none() {
                        v.selected.clear();
                        v.menu = Some(Menu { pos: ev.position, on_item: false });
                        cx.notify();
                    }
                }),
            )
            .child(self.body(&t, cx));
        v_flex()
            .id("files")
            .key_context("Files")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key))
            .size_full()
            .child(v_flex().flex_none().px(px(16.)).pt(px(14.)).pb(px(10.)).gap(px(10.)).child(self.toolbar(&t, cx)).children(self.bookmarks_bar(&t, cx)).child(self.filter_row(&t, cx)).children(banner))
            .child(div().flex_1().min_h_0().px(px(16.)).pb(px(12.)).flex().flex_col().child(card))
            .children(self.transfers_panel(&t, cx))
            .child(self.status_bar(&t))
            .children(self.render_menu(&t, cx))
    }
}

fn op_error(o: &crate::ssh::Output, verb: &str, name: &str) -> String {
    let text = if o.stderr.trim().is_empty() { o.stdout.as_str() } else { o.stderr.as_str() };
    model::friendly_error(text, verb, name)
}

fn first_line(s: &str) -> String {
    s.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("").chars().take(200).collect()
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

/// Case-insensitive compare where digit runs compare by value (file2 < file10).
fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let (mut x, mut y) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (x.peek().copied(), y.peek().copied()) {
            (None, None) => return a.cmp(b),
            (None, _) => return Ordering::Less,
            (_, None) => return Ordering::Greater,
            (Some(c), Some(d)) if c.is_ascii_digit() && d.is_ascii_digit() => {
                let mut na = String::new();
                while let Some(c) = x.peek().copied().filter(|c| c.is_ascii_digit()) {
                    na.push(c);
                    x.next();
                }
                let mut nb = String::new();
                while let Some(d) = y.peek().copied().filter(|c| c.is_ascii_digit()) {
                    nb.push(d);
                    y.next();
                }
                let (ta, tb) = (na.trim_start_matches('0'), nb.trim_start_matches('0'));
                let o = ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb));
                if o != Ordering::Equal {
                    return o;
                }
            }
            (Some(c), Some(d)) => {
                let o = c.to_lowercase().cmp(d.to_lowercase());
                if o != Ordering::Equal {
                    return o;
                }
                x.next();
                y.next();
            }
        }
    }
}

const BOOKMARKS_FILE: &str = "bookmarks.json";

/// Bookmarked folders, keyed by server id, in bookmarks.json on this Mac.
fn load_bookmarks(server: &str) -> Vec<String> {
    let all: HashMap<String, Vec<String>> = serde_json::from_value(crate::store::load_json(BOOKMARKS_FILE)).unwrap_or_default();
    all.get(server).cloned().unwrap_or_default()
}

fn save_bookmarks(server: &str, list: &[String]) {
    let mut all: HashMap<String, Vec<String>> = serde_json::from_value(crate::store::load_json(BOOKMARKS_FILE)).unwrap_or_default();
    if list.is_empty() {
        all.remove(server);
    } else {
        all.insert(server.to_owned(), list.to_vec());
    }
    if let Ok(v) = serde_json::to_value(&all) {
        crate::store::save_json(BOOKMARKS_FILE, &v);
    }
}

/// Short chip labels: the folder name, or parent/name when two bookmarks
/// share a name.
fn bookmark_labels(paths: &[String]) -> Vec<String> {
    let name = |p: &str| model::basename(p);
    paths
        .iter()
        .map(|p| {
            if p == "/" {
                return "/".to_owned();
            }
            let n = name(p);
            let clash = paths.iter().filter(|o| *o != p && name(o) == n).count() > 0;
            if clash {
                let parent = model::parent(p);
                let pn = name(&parent);
                if pn.is_empty() { n } else { format!("{pn}/{n}") }
            } else {
                n
            }
        })
        .collect()
}

#[cfg(test)]
mod bookmark_tests {
    use super::bookmark_labels;

    #[test]
    fn labels_disambiguate_shared_names() {
        let v: Vec<String> = ["/", "/var/lib/craftit", "/home/ubuntu/app/logs", "/var/log/app/logs"].iter().map(|s| s.to_string()).collect();
        assert_eq!(bookmark_labels(&v), ["/", "craftit", "app/logs", "app/logs"]);
    }
}

/// What has come back for one folder while its size is being measured.
#[derive(Default)]
struct DuTally {
    /// Subfolders it was split into; known once its `__DIR__` line arrives.
    parts: Option<usize>,
    done: usize,
    bytes: u64,
}

impl DuTally {
    /// `Some(Some(Done))` once every piece is in.
    fn result(&self) -> Option<Option<SizeState>> {
        (self.parts? <= self.done).then_some(Some(SizeState::Done(self.bytes)))
    }
}
