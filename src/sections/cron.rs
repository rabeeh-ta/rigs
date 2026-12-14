//! Cron Jobs: the server's crontab as a list you can search and filter, with
//! jobs Rigs manages (time limits, overlap protection, run history and logs)
//! next to the crontab's own lines, Backup's schedules and the system cron
//! files. See `cron_model` for how jobs live on the server.

use super::cron_model::{self as m, Job, Line, Listing, Preset, PresetKind, Save};
use super::{Ctx, sudo_exec};
use crate::overlay;
use crate::theme::{MONO, Theme, alpha};
use crate::ui::{self, Tone};
use crate::workspace::Section;
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_base::input::{Editor, EditorState, InputEvent, InputState};
use gpui_base::{h_flex, v_flex};
use jiff::tz::TimeZone;
use std::collections::HashSet;
use std::rc::Rc;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Filter {
    All,
    Active,
    Paused,
    Failing,
    Native,
    System,
}

/// One row of the list, whatever kind of line it came from.
#[derive(Clone)]
enum Row {
    Job(Job),
    Native(Line),
    Backup(Line),
    System(m::SystemLine),
}

impl Row {
    fn expr(&self) -> String {
        match self {
            Row::Job(j) => j.expr.clone(),
            Row::Native(Line::Native { expr, .. }) | Row::Backup(Line::Backup { expr, .. }) => expr.clone(),
            Row::System(s) => s.expr.clone(),
            _ => String::new(),
        }
    }
    fn paused(&self) -> bool {
        match self {
            Row::Job(j) => j.paused || j.orphan,
            Row::Native(Line::Native { paused, .. }) => *paused,
            _ => false,
        }
    }
    fn text(&self) -> String {
        match self {
            Row::Job(j) => format!("{} {} {}", j.name, j.command, j.expr),
            Row::Native(Line::Native { command, expr, .. }) => format!("{command} {expr}"),
            Row::Backup(Line::Backup { raw, .. }) => raw.clone(),
            Row::System(s) => format!("{} {} {} {}", s.file, s.user, s.command, s.expr),
            _ => String::new(),
        }
        .to_lowercase()
    }
    fn matches(&self, f: Filter) -> bool {
        match f {
            Filter::All => !matches!(self, Row::System(_)),
            Filter::Active => matches!(self, Row::Job(_) | Row::Native(_) | Row::Backup(_)) && !self.paused(),
            Filter::Paused => self.paused(),
            Filter::Failing => matches!(self, Row::Job(j) if j.failing()),
            Filter::Native => matches!(self, Row::Native(_)),
            Filter::System => matches!(self, Row::System(_)),
        }
    }
}

pub struct CronView {
    ctx: Ctx,
    /// Showing root's crontab (through sudo) instead of the login user's.
    root: bool,
    listing: Option<Listing>,
    loading: bool,
    error: Option<String>,
    filter: Filter,
    query: Entity<InputState>,
    busy: HashSet<String>,
    /// A run was started from here; poll quickly until it is recorded.
    watching: Option<(String, usize)>,
    _tasks: Vec<Task<()>>,
    _sub: Subscription,
}

impl CronView {
    pub fn new(ctx: Ctx, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let query = ui::input(window, cx, "Search name, schedule or command", "");
        let sub = cx.subscribe(&query, |_: &mut Self, _, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Change) {
                cx.notify();
            }
        });
        let root = ctx.server.user == "root";
        let mut v = CronView { ctx, root, listing: None, loading: false, error: None, filter: Filter::All, query, busy: HashSet::new(), watching: None, _tasks: vec![], _sub: sub };
        v.load(cx);
        // Refresh in the background: every 3 s while something runs, else every 30 s.
        let poll = crate::remote::every(cx, 3, |v: &mut CronView, cx| {
            if v.loading || !super::is_visible(&v.ctx, Section::Cron, cx) {
                return;
            }
            let running = v.listing.as_ref().is_some_and(|l| l.jobs.iter().any(|j| j.running.is_some())) || v.watching.is_some();
            let stale = v.listing.as_ref().is_some_and(|_| crate::store::now() % 30 < 3);
            if running || stale {
                v.load(cx);
            }
        });
        v._tasks.push(poll);
        v
    }

    fn tz(&self) -> TimeZone {
        super::backup::model::tz_of(&self.ctx.info.tz)
    }

    fn server_now(&self) -> i64 {
        crate::store::now() + self.ctx.info.clock_skew
    }

    fn can_root(&self) -> bool {
        self.ctx.server.user != "root" && self.ctx.info.sudo != "no"
    }

    /// Runs a script against the crontab being shown (root through sudo).
    fn exec(&mut self, script: String, cx: &mut Context<Self>, done: impl FnOnce(&mut Self, anyhow::Result<crate::ssh::Output>, &mut Context<Self>) + 'static) {
        if self.root && self.ctx.server.user != "root" {
            sudo_exec(cx, &self.ctx.session.clone(), script, done);
        } else {
            crate::remote::exec(cx, &self.ctx.session, script, done).detach();
        }
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        if self.loading {
            return;
        }
        self.loading = true;
        cx.notify();
        // Root's view skips the system files (they are the same for everyone).
        let script = if self.root && self.ctx.server.user != "root" { format!("set -- nosystem\n{}", m::LIST) } else { m::LIST.to_owned() };
        self.exec(script, cx, |v, out, cx| {
            v.loading = false;
            match out {
                Ok(o) if o.stdout.contains("@@END") => {
                    let l = m::parse_listing(&o.stdout);
                    if let Some((id, n)) = v.watching.clone() {
                        let done = l.jobs.iter().find(|j| j.id == id).is_none_or(|j| j.history.len() > n && j.running.is_none());
                        if done {
                            v.watching = None;
                        }
                    }
                    v.listing = Some(l);
                    v.error = None;
                }
                Ok(o) => v.error = Some(if super::needs_sudo_password(&o) { "Root's crontab needs the sudo password.".into() } else { o.stderr.trim().lines().last().unwrap_or("Could not read the crontab.").to_owned() }),
                Err(e) => v.error = Some(format!("{e:#}")),
            }
            cx.notify();
        });
    }

    fn set_root(&mut self, root: bool, cx: &mut Context<Self>) {
        if self.root == root {
            return;
        }
        self.root = root;
        self.listing = None;
        self.watching = None;
        self.load(cx);
    }

    /// Runs a change script, toasts the outcome and reloads.
    fn change(&mut self, key: String, script: String, ok_msg: String, cx: &mut Context<Self>) {
        if !self.busy.insert(key.clone()) {
            return;
        }
        cx.notify();
        self.exec(script, cx, move |v, out, cx| {
            v.busy.remove(&key);
            match out {
                Ok(o) => match m::outcome(&o) {
                    Ok(()) => overlay::ok(cx, ok_msg),
                    Err(e) => overlay::err(cx, e),
                },
                Err(e) => overlay::err(cx, format!("{e:#}")),
            }
            v.load(cx);
        });
    }

    fn run_now(&mut self, job: &Job, cx: &mut Context<Self>) {
        let n = job.history.len();
        self.watching = Some((job.id.clone(), n));
        self.change(format!("run:{}", job.id), m::run_now_script(&job.id), format!("Started “{}”", job.name), cx);
    }

    fn toggle(&mut self, line: Line, label: String, cx: &mut Context<Self>) {
        let Some((old, new)) = m::toggled(&line) else { return };
        let pausing = new.starts_with(m::PAUSED) || new.starts_with(m::OFF);
        let key = format!("toggle:{old}");
        self.change(key, m::replace_line_script(&old, &new), if pausing { format!("Paused {label}") } else { format!("Resumed {label}") }, cx);
    }

    fn delete_job(&mut self, job: Job, cx: &mut Context<Self>) {
        let weak = cx.entity().downgrade();
        let script = m::delete_script(&job.id, if job.orphan { "" } else { &job.raw });
        let name = job.name.clone();
        overlay::confirm(cx, format!("Delete “{name}”?"), "Removes its crontab line, its script and its run logs from the server. A run in progress finishes first.", Some(format!("{}  ·  {}", m::describe(&job.expr), job.expr)), "Delete job", true, move |_, cx| {
            let (s, n) = (script.clone(), name.clone());
            let _ = weak.update(cx, |v, cx| v.change(format!("del:{n}"), s, format!("Deleted “{n}”"), cx));
        });
    }

    fn delete_line(&mut self, raw: String, cx: &mut Context<Self>) {
        let weak = cx.entity().downgrade();
        overlay::confirm(cx, "Delete this crontab line?", "Removes the line from the crontab. The command it ran is not touched.", Some(raw.clone()), "Delete line", true, move |_, cx| {
            let r = raw.clone();
            let _ = weak.update(cx, |v, cx| v.change(format!("del:{r}"), m::replace_line_script(&r, ""), "Deleted the crontab line".into(), cx));
        });
    }

    #[cfg(debug_assertions)]
    pub(crate) fn debug_action(&mut self, action: &str, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(l) = self.listing.clone() else { return false };
        match action {
            "new" => self.open_editor(EditMode::Job(None), window, cx),
            "runs" => {
                if let Some(j) = l.jobs.first() {
                    self.open_runs(j, window, cx);
                }
            }
            "edit" => {
                if let Some(j) = l.jobs.first() {
                    self.open_editor(EditMode::Job(Some(j.clone())), window, cx);
                }
            }
            _ => {}
        }
        true
    }

    fn open_editor(&mut self, mode: EditMode, window: &mut Window, cx: &mut Context<Self>) {
        let weak = cx.entity().downgrade();
        let tz = self.tz();
        let now = self.server_now();
        let owner = self.listing.as_ref().map(|l| l.user.clone()).unwrap_or_else(|| self.ctx.server.user.clone());
        let d = cx.new(|cx| JobDialog::new(mode, tz, now, owner, Rc::new(move |req: Request, _, cx: &mut App| {
            let _ = weak.update(cx, |v, cx| v.apply(req, cx));
        }), window, cx));
        overlay::open_modal(cx, d.into());
    }

    fn apply(&mut self, req: Request, cx: &mut Context<Self>) {
        overlay::close_modal(cx);
        match req {
            Request::Save(s) => {
                let msg = if !s.adopt_raw.is_empty() { format!("Rigs now manages “{}”", s.name) } else if s.old_raw.is_empty() { format!("Created “{}”", s.name) } else { format!("Saved “{}”", s.name) };
                let script = m::save_script(&s);
                self.change(format!("save:{}", s.id), script, msg, cx);
            }
            Request::Native { old, new } => self.change(format!("edit:{old}"), m::replace_line_script(&old, &new), "Saved the crontab line".into(), cx),
        }
    }

    fn open_runs(&mut self, job: &Job, window: &mut Window, cx: &mut Context<Self>) {
        let parent = cx.entity();
        let newest = job.history.iter().rev().find(|r| r.code.is_some()).map(|r| r.start);
        let d = cx.new(|cx| RunsDialog::new(parent, job.id.clone(), newest, window, cx));
        overlay::open_modal(cx, d.into());
    }

    fn run_native(&mut self, command: String, window: &mut Window, cx: &mut Context<Self>) {
        let script = crate::scripts::Script {
            id: "cron-native".into(),
            name: "Crontab command".into(),
            description: "Runs this crontab line's command once, now, and shows its output.".into(),
            category: String::new(),
            tags: vec![],
            body: format!("{command}\n"),
            sudo: self.root && self.ctx.server.user != "root",
            created_at: 0,
            builtin: true,
            changes: false,
        };
        crate::scripts::open_run(window, cx, script, Some(self.ctx.server.id));
    }

    // ---------------------------------------------------------------- render

    fn rows(&self) -> Vec<Row> {
        let Some(l) = &self.listing else { return vec![] };
        let mut rows: Vec<Row> = l.jobs.iter().cloned().map(Row::Job).collect();
        rows.extend(l.native.iter().cloned().map(Row::Native));
        rows.extend(l.backup.iter().cloned().map(Row::Backup));
        rows.extend(l.system.iter().cloned().map(Row::System));
        rows
    }

    fn schedule_cell(&self, t: &Theme, expr: &str) -> AnyElement {
        v_flex()
            .w(px(190.))
            .flex_none()
            .gap(px(2.))
            .child(div().truncate().text_size(px(12.5)).child(m::describe(expr)))
            .child(div().truncate().text_size(px(11.)).font_family(MONO).text_color(t.dim).child(expr.to_owned()))
            .into_any_element()
    }

    fn next_cell(&self, t: &Theme, expr: &str, paused: bool) -> AnyElement {
        let now = self.server_now();
        let text = if paused {
            "paused".to_owned()
        } else if expr.eq_ignore_ascii_case("@reboot") {
            "next boot".to_owned()
        } else {
            m::next_runs(expr, now, &self.tz(), 1).first().map(|n| format!("in {}", ui::duration((n - now).max(0) as u64))).unwrap_or_else(|| "never".into())
        };
        div().w(px(96.)).flex_none().text_size(px(12.)).text_color(if paused { t.warn } else { t.muted }).child(text).into_any_element()
    }

    fn last_cell(&self, t: &Theme, job: Option<&Job>) -> AnyElement {
        let cell = h_flex().w(px(130.)).flex_none().gap(px(6.)).items_center();
        let Some(j) = job else {
            return cell.child(div().text_size(px(11.5)).text_color(t.dim).child("not tracked")).into_any_element();
        };
        if let Some(start) = j.running {
            return cell.child(ui::spinner(SharedString::from(format!("run-{}", j.id)), 12., t.accent)).child(div().text_size(px(12.)).text_color(t.accent).child(format!("running {}", ui::duration((self.server_now() - start).max(0) as u64)))).into_any_element();
        }
        match j.last() {
            None => cell.child(div().text_size(px(12.)).text_color(t.dim).child("never ran")).into_any_element(),
            Some(r) => {
                let (icon, color, label) = if r.ok() { ("circle-check", t.success, ui::ago(r.start - self.ctx.info.clock_skew)) } else if r.timed_out() { ("timer", t.danger, "timed out".to_owned()) } else { ("circle-x", t.danger, format!("exit {}", r.code.unwrap_or(-1))) };
                cell.child(ui::icon(icon, 13., color)).child(div().truncate().text_size(px(12.)).text_color(if r.ok() { t.muted } else { t.danger }).child(label)).into_any_element()
            }
        }
    }

    fn row(&self, t: &Theme, row: &Row, i: usize, cx: &mut Context<Self>) -> AnyElement {
        type Item = (&'static str, String, bool, Rc<dyn Fn(&mut Window, &mut App)>);
        let weak = cx.entity().downgrade();
        let mut items: Vec<Item> = vec![];
        let tt = t.clone();
        let (dot, title, sub, kind, job): (Hsla, String, String, Option<(&str, Tone)>, Option<&Job>) = match row {
            Row::Job(j) => {
                let color = if j.orphan || j.missing_files { t.warn } else if j.paused { t.idle } else if j.failing() { t.danger } else { t.success };
                if !j.orphan && !j.missing_files {
                    let (w, jj) = (weak.clone(), j.clone());
                    items.push(("play", "Run now".into(), false, Rc::new(move |_, cx: &mut App| {
                        let _ = w.update(cx, |v, cx| v.run_now(&jj, cx));
                    })));
                }
                if !j.missing_files {
                    let (w, jj) = (weak.clone(), j.clone());
                    items.push(("history", "Runs and logs".into(), false, Rc::new(move |window, cx: &mut App| {
                        let _ = w.update(cx, |v, cx| v.open_runs(&jj, window, cx));
                    })));
                    let (w, jj) = (weak.clone(), j.clone());
                    items.push(("pencil", if j.orphan { "Edit and schedule again".into() } else { "Edit".into() }, false, Rc::new(move |window, cx: &mut App| {
                        let _ = w.update(cx, |v, cx| v.open_editor(EditMode::Job(Some(jj.clone())), window, cx));
                    })));
                }
                if !j.orphan {
                    let (w, line, name) = (weak.clone(), Line::Managed { id: j.id.clone(), expr: j.expr.clone(), paused: j.paused, raw: j.raw.clone() }, j.name.clone());
                    items.push((if j.paused { "circle-play" } else { "circle-pause" }, if j.paused { "Resume".into() } else { "Pause".into() }, false, Rc::new(move |_, cx: &mut App| {
                        let _ = w.update(cx, |v, cx| v.toggle(line.clone(), format!("“{name}”"), cx));
                    })));
                }
                let (w, jj) = (weak.clone(), j.clone());
                items.push(("trash-2", "Delete".into(), true, Rc::new(move |_, cx: &mut App| {
                    let _ = w.update(cx, |v, cx| v.delete_job(jj.clone(), cx));
                })));
                let sub = j.command.lines().find(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#')).unwrap_or("").trim().to_owned();
                let kind = if j.orphan {
                    Some(("not scheduled", Tone::Warn))
                } else if j.missing_files {
                    Some(("files missing", Tone::Warn))
                } else if j.paused {
                    Some(("paused", Tone::Muted))
                } else {
                    None
                };
                (color, j.name.clone(), sub, kind, Some(j))
            }
            Row::Native(line @ Line::Native { command, paused, raw, expr }) => {
                {
                    let (w, c) = (weak.clone(), command.clone());
                    items.push(("play", "Run once now".into(), false, Rc::new(move |window, cx: &mut App| {
                        let _ = w.update(cx, |v, cx| v.run_native(c.clone(), window, cx));
                    })));
                }
                {
                    let (w, l) = (weak.clone(), line.clone());
                    items.push(("pencil", "Edit".into(), false, Rc::new(move |window, cx: &mut App| {
                        let _ = w.update(cx, |v, cx| v.open_editor(EditMode::Native(l.clone()), window, cx));
                    })));
                }
                {
                    let (w, l) = (weak.clone(), line.clone());
                    items.push(("zap", "Manage with Rigs…".into(), false, Rc::new(move |window, cx: &mut App| {
                        let _ = w.update(cx, |v, cx| v.open_editor(EditMode::Adopt(l.clone()), window, cx));
                    })));
                }
                {
                    let (w, l) = (weak.clone(), line.clone());
                    items.push((if *paused { "circle-play" } else { "circle-pause" }, if *paused { "Resume".into() } else { "Pause".into() }, false, Rc::new(move |_, cx: &mut App| {
                        let _ = w.update(cx, |v, cx| v.toggle(l.clone(), "the crontab line".into(), cx));
                    })));
                }
                {
                    let (w, r) = (weak.clone(), raw.clone());
                    items.push(("clipboard-copy", "Copy line".into(), false, Rc::new(move |_, cx: &mut App| {
                        cx.write_to_clipboard(ClipboardItem::new_string(r.trim_start_matches(m::OFF).to_owned()));
                        overlay::ok(cx, "Line copied");
                        let _ = &w;
                    })));
                }
                {
                    let (w, r) = (weak.clone(), raw.clone());
                    items.push(("trash-2", "Delete line".into(), true, Rc::new(move |_, cx: &mut App| {
                        let _ = w.update(cx, |v, cx| v.delete_line(r.clone(), cx));
                    })));
                }
                let _ = expr;
                (if *paused { t.idle } else { t.muted }, first_word(command), command.clone(), Some(if *paused { ("paused", Tone::Muted) } else { ("crontab", Tone::Muted) }), None)
            }
            Row::Backup(Line::Backup { id, raw, .. }) => {
                let server = self.ctx.server.id;
                items.push(("archive-restore", "Open Backup".into(), false, Rc::new(move |window, cx: &mut App| crate::model::open_server(window, cx, server, Some(Section::Backup)))));
                let _ = id;
                (t.accent, "Backup job".into(), raw.split(" # ").next().unwrap_or(raw).splitn(6, ' ').nth(5).unwrap_or("").to_owned(), Some(("Backup", Tone::Accent)), None)
            }
            Row::System(s) => {
                let c = s.command.clone();
                items.push(("clipboard-copy", "Copy command".into(), false, Rc::new(move |_, cx: &mut App| {
                    cx.write_to_clipboard(ClipboardItem::new_string(c.clone()));
                    overlay::ok(cx, "Command copied");
                })));
                (t.dim, first_word(&s.command), s.command.clone(), Some(("system", Tone::Muted)), None)
            }
            _ => return div().into_any_element(),
        };
        let system_meta = match row {
            Row::System(s) => Some(format!("{} · runs as {}", s.file, s.user)),
            Row::Native(_) => Some("Not managed by Rigs: no time limit or run history.".to_owned()),
            _ => None,
        };
        let busy = match row {
            Row::Job(j) => self.busy.iter().any(|b| b.ends_with(&j.id) || b.ends_with(&j.raw)) || (self.watching.as_ref().is_some_and(|(id, _)| id == &j.id) && j.running.is_none()),
            Row::Native(Line::Native { raw, .. }) => self.busy.iter().any(|b| b.ends_with(raw.as_str())),
            _ => false,
        };
        let expr = row.expr();
        let paused = row.paused();
        let open = match row {
            Row::Job(j) if !j.missing_files => Some(j.clone()),
            _ => None,
        };
        let hover = t.row_hover;
        h_flex()
            .id(SharedString::from(format!("cr-{i}")))
            .px(px(14.))
            .py(px(10.))
            .gap(px(14.))
            .items_center()
            .hover(move |s| s.bg(hover))
            .when_some(open, |d, j| {
                d.cursor_pointer().on_click(cx.listener(move |v, _, window, cx| v.open_runs(&j, window, cx)))
            })
            .child(ui::dot(dot, 8.))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(2.))
                    .child(h_flex().gap(px(8.)).items_center().child(div().truncate().text_size(px(13.)).font_weight(FontWeight::MEDIUM).child(title)).when_some(kind, |d, (k, tone)| d.child(ui::pill(t, k, tone))))
                    .child(div().truncate().text_size(px(11.5)).font_family(MONO).text_color(t.dim).child(if sub.is_empty() { "(empty command)".to_owned() } else { sub }))
                    .when_some(system_meta, |d, s| d.child(div().truncate().text_size(px(11.)).text_color(t.chrome_dim).child(s))),
            )
            .child(self.schedule_cell(t, &expr))
            .child(self.next_cell(t, &expr, paused))
            .child(match row {
                Row::Job(_) => self.last_cell(t, job),
                _ => self.last_cell(t, None),
            })
            .child(div().w(px(26.)).flex_none().child(if busy {
                ui::spinner(SharedString::from(format!("crb-{i}")), 13., t.dim).into_any_element()
            } else {
                ui::menu(t, format!("crm-{i}"), move |open| ui::icon_trigger(&tt, "ellipsis", open).into_any_element(), items).into_any_element()
            }))
            .into_any_element()
    }
}

fn first_word(command: &str) -> String {
    let c = command.trim();
    let w = c.split_whitespace().next().unwrap_or("");
    let base = w.rsplit('/').next().unwrap_or(w);
    if base.is_empty() { "command".into() } else { base.chars().take(48).collect() }
}

impl Render for CronView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        let tz = if self.ctx.info.tz.is_empty() { "UTC".to_owned() } else { self.ctx.info.tz.clone() };
        let owner = self.listing.as_ref().map(|l| l.user.clone()).unwrap_or_else(|| if self.root { "root".into() } else { self.ctx.server.user.clone() });
        let subtitle = format!("Crontab of {owner} · times in {tz}");
        let mut actions = vec![];
        if self.can_root() {
            let user = self.ctx.server.user.clone();
            actions.push(ui::segmented(&t, "cr-owner", &[(false, user.as_str()), (true, "root")], &self.root, {
                let w = cx.entity().downgrade();
                move |v, _, cx| {
                    let _ = w.update(cx, |c, cx| c.set_root(v, cx));
                }
            }).into_any_element());
        }
        actions.push(ui::button("cr-reload", "Reload").icon("refresh-cw").loading(self.loading).on_click(cx.listener(|v, _, _, cx| v.load(cx))).render(&t).into_any_element());
        actions.push(ui::primary("cr-new", "New cron job").icon("plus").disabled(self.listing.is_none()).on_click(cx.listener(|v, _, window, cx| v.open_editor(EditMode::Job(None), window, cx))).render(&t).into_any_element());
        let header = ui::page_header(&t, "Cron Jobs", Some(subtitle.into()), actions);

        let Some(listing) = self.listing.clone() else {
            let body: AnyElement = match &self.error {
                Some(e) => ui::empty_state(&t, "triangle-alert", "Couldn't read the crontab", e.clone(), vec![ui::button("cr-retry", "Try again").on_click(cx.listener(|v, _, _, cx| v.load(cx))).render(&t).into_any_element()]).into_any_element(),
                None => v_flex().gap(px(8.)).children((0..5).map(|_| ui::skeleton(&t, relative(1.).into(), 48.))).into_any_element(),
            };
            return super::page("cron").child(v_flex().gap(px(18.)).child(header).child(body)).into_any_element();
        };
        let rows = self.rows();
        let count = |f: Filter| rows.iter().filter(|r| r.matches(f)).count();
        let failing = count(Filter::Failing);
        let q = ui::value(&self.query, cx).to_lowercase();
        let shown: Vec<&Row> = rows.iter().filter(|r| r.matches(self.filter) && (q.is_empty() || r.text().contains(&q))).collect();
        let managed = listing.jobs.len();
        let mut filters: Vec<(Filter, String)> = vec![
            (Filter::All, format!("All {}", count(Filter::All))),
            (Filter::Active, format!("Active {}", count(Filter::Active))),
            (Filter::Paused, format!("Paused {}", count(Filter::Paused))),
            (Filter::Failing, format!("Failing {failing}")),
            (Filter::Native, format!("Crontab only {}", count(Filter::Native))),
        ];
        if !listing.system.is_empty() {
            filters.push((Filter::System, format!("System {}", count(Filter::System))));
        }
        let filter_refs: Vec<(Filter, &str)> = filters.iter().map(|(f, s)| (*f, s.as_str())).collect();
        let toolbar = h_flex()
            .gap(px(10.))
            .items_center()
            .child(div().w(px(280.)).child(ui::text_field(&t, "cr-q", &self.query)))
            .child(ui::segmented(&t, "cr-filter", &filter_refs, &self.filter, {
                let w = cx.entity().downgrade();
                move |f, _, cx| {
                    let _ = w.update(cx, |v, cx| {
                        v.filter = f;
                        cx.notify();
                    });
                }
            }))
            .child(div().flex_1())
            .child(div().text_size(px(12.)).text_color(t.dim).child(format!("{} of {} shown", shown.len(), count(self.filter))));
        let mut notices: Vec<AnyElement> = vec![];
        if listing.crontab_missing {
            notices.push(ui::notice(&t, Tone::Danger, "triangle-alert", "This server has no crontab command, so jobs can't be scheduled. Install cron (apt install cron).", None).into_any_element());
        } else if listing.daemon != "active" && listing.daemon != "unknown" {
            notices.push(ui::notice(&t, Tone::Warn, "triangle-alert", format!("The cron service isn't running ({}), so nothing runs on schedule. Start it with: sudo systemctl enable --now cron", listing.daemon), None).into_any_element());
        }
        if failing > 0 && self.filter != Filter::Failing {
            notices.push(ui::notice(&t, Tone::Danger, "circle-x", format!("{failing} job{} failed on {} last run.", if failing == 1 { "" } else { "s" }, if failing == 1 { "its" } else { "their" }), Some(ui::button("cr-show-failing", "Show").small().on_click(cx.listener(|v, _, _, cx| {
                v.filter = Filter::Failing;
                cx.notify();
            })).render(&t).into_any_element())).into_any_element());
        }
        let body: AnyElement = if rows.iter().all(|r| matches!(r, Row::System(_))) && self.filter != Filter::System {
            ui::empty_state(
                &t,
                "calendar-clock",
                format!("No cron jobs for {owner} yet"),
                "Schedule a command or a script from your Script Directory. Rigs adds a time limit, skips a run while the last one is still going, and keeps each run's output.",
                vec![ui::primary("cr-first", "New cron job").icon("plus").on_click(cx.listener(|v, _, window, cx| v.open_editor(EditMode::Job(None), window, cx))).render(&t).into_any_element()],
            )
            .into_any_element()
        } else if shown.is_empty() {
            ui::card(&t, vec![div().p(px(18.)).text_size(px(12.5)).text_color(t.muted).child("Nothing matches.").into_any_element()]).into_any_element()
        } else {
            let head = h_flex()
                .px(px(14.))
                .py(px(8.))
                .gap(px(14.))
                .child(div().w(px(8.)))
                .child(div().flex_1().child(ui::th(&t, "JOB")))
                .child(div().w(px(190.)).child(ui::th(&t, "SCHEDULE")))
                .child(div().w(px(96.)).child(ui::th(&t, "NEXT RUN")))
                .child(div().w(px(130.)).child(ui::th(&t, "LAST RUN")))
                .child(div().w(px(26.)))
                .into_any_element();
            let mut list = vec![head];
            for (i, r) in shown.iter().enumerate() {
                list.push(self.row(&t, r, i, cx));
            }
            ui::card(&t, list).into_any_element()
        };
        let foot = format!(
            "{managed} managed by Rigs · {} crontab line{} · {} from Backup{}",
            listing.native.len(),
            if listing.native.len() == 1 { "" } else { "s" },
            listing.backup.len(),
            if listing.system.is_empty() { String::new() } else { format!(" · {} in /etc (read only)", listing.system.len()) }
        );
        super::page("cron")
            .child(v_flex().gap(px(16.)).child(header).children(notices).child(toolbar).child(body).child(div().text_size(px(11.5)).text_color(t.dim).child(foot)))
            .into_any_element()
    }
}

// ---------------------------------------------------------------- editor

#[derive(Clone)]
enum EditMode {
    /// A managed job: new (None) or existing.
    Job(Option<Job>),
    /// Edit a crontab line in place.
    Native(Line),
    /// Turn a crontab line into a managed job.
    Adopt(Line),
}

enum Request {
    Save(Save),
    Native { old: String, new: String },
}

type OnSave = Rc<dyn Fn(Request, &mut Window, &mut App)>;

struct JobDialog {
    mode: EditMode,
    tz: TimeZone,
    now: i64,
    owner: String,
    name: Entity<InputState>,
    kind: PresetKind,
    n: Entity<InputState>,
    hour: Entity<InputState>,
    minute: Entity<InputState>,
    dom: Entity<InputState>,
    days: Vec<u32>,
    custom: Entity<InputState>,
    command: Option<Entity<EditorState>>,
    pending_command: Option<String>,
    timeout: Entity<InputState>,
    retain: Entity<InputState>,
    skip_overlap: bool,
    error: Option<String>,
    on_save: OnSave,
    _subs: Vec<Subscription>,
}

impl JobDialog {
    fn new(mode: EditMode, tz: TimeZone, now: i64, owner: String, on_save: OnSave, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let (name, expr, command, timeout, retain, skip) = match &mode {
            EditMode::Job(Some(j)) => (j.name.clone(), j.expr.clone(), j.command.clone(), j.timeout, j.retain, j.skip_overlap),
            EditMode::Job(None) => (String::new(), "0 2 * * *".to_owned(), String::new(), 3600, 14, true),
            EditMode::Native(Line::Native { expr, command, .. }) => (String::new(), expr.clone(), command.clone(), 0, 0, true),
            EditMode::Adopt(Line::Native { expr, command, .. }) => (first_word(command), expr.clone(), format!("{command}\n"), 3600, 14, true),
            _ => (String::new(), String::new(), String::new(), 0, 0, true),
        };
        let preset = Preset::from_expr(&expr);
        let (n, h, mi, dom, days) = match &preset {
            Preset::EveryMinutes(n) => (*n, 2, 0, 1, vec![1]),
            Preset::Hourly(mi) => (2, 2, *mi, 1, vec![1]),
            Preset::EveryHours(n, mi) => (*n, 2, *mi, 1, vec![1]),
            Preset::Daily(h, mi) => (2, *h, *mi, 1, vec![1]),
            Preset::EveryDays(n, h, mi) => (*n, *h, *mi, 1, vec![1]),
            Preset::Weekly(d, h, mi) => (2, *h, *mi, 1, d.clone()),
            Preset::Monthly(d, h, mi) => (2, *h, *mi, *d, vec![1]),
            _ => (5, 2, 0, 1, vec![1]),
        };
        let n_default = if matches!(preset, Preset::EveryMinutes(_)) || matches!(preset, Preset::EveryHours(..)) || matches!(preset, Preset::EveryDays(..)) { n } else { 15 };
        let name_in = ui::input(window, cx, "Nightly cleanup", &name);
        let n_in = ui::input(window, cx, "15", &n_default.to_string());
        let hour_in = ui::input(window, cx, "2", &h.to_string());
        let minute_in = ui::input(window, cx, "0", &mi.to_string());
        let dom_in = ui::input(window, cx, "1", &dom.to_string());
        let custom_in = ui::input(window, cx, "*/10 * * * *", &expr);
        let timeout_in = ui::input(window, cx, "3600", &timeout.to_string());
        let retain_in = ui::input(window, cx, "14", &retain.max(1).to_string());
        if matches!(mode, EditMode::Native(_)) { custom_in.update(cx, |s, cx| s.focus(window, cx)) } else { name_in.update(cx, |s, cx| s.focus(window, cx)) }
        let mut subs = vec![];
        for i in [&name_in, &n_in, &hour_in, &minute_in, &dom_in, &custom_in, &timeout_in, &retain_in] {
            subs.push(cx.subscribe(i, |d: &mut Self, _, ev: &InputEvent, cx| {
                if matches!(ev, InputEvent::Change) {
                    d.error = None;
                    cx.notify();
                }
            }));
        }
        JobDialog {
            kind: preset.kind(),
            mode,
            tz,
            now,
            owner,
            name: name_in,
            n: n_in,
            hour: hour_in,
            minute: minute_in,
            dom: dom_in,
            days,
            custom: custom_in,
            command: None,
            pending_command: Some(command),
            timeout: timeout_in,
            retain: retain_in,
            skip_overlap: skip,
            error: None,
            on_save,
            _subs: subs,
        }
    }

    fn managed(&self) -> bool {
        !matches!(self.mode, EditMode::Native(_))
    }

    fn ensure_command(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(text) = self.pending_command.take() else { return };
        let t = ui::t(cx);
        let native = !self.managed();
        let state = cx.new(|cx| {
            let mut s = EditorState::new(window, cx).line_number(!native).soft_wrap(native).default_value(text);
            s.set_editor_style(ui::editor_style(&t));
            s
        });
        self._subs.push(cx.subscribe(&state, |d: &mut Self, _, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Change) {
                d.error = None;
                cx.notify();
            }
        }));
        self.command = Some(state);
    }

    fn command_text(&self, cx: &App) -> String {
        self.command.as_ref().map(|c| c.read(cx).value().to_string()).unwrap_or_default()
    }

    fn num(&self, s: &Entity<InputState>, lo: u32, hi: u32, what: &str, cx: &App) -> Result<u32, String> {
        let v = ui::value(s, cx);
        v.trim().parse::<u32>().ok().filter(|n| (lo..=hi).contains(n)).ok_or_else(|| format!("{what} must be a number from {lo} to {hi}."))
    }

    fn preset(&self, cx: &App) -> Result<Preset, String> {
        Ok(match self.kind {
            PresetKind::EveryMinutes => Preset::EveryMinutes(self.num(&self.n, 1, 59, "Minutes", cx)?),
            PresetKind::Hourly => Preset::Hourly(self.num(&self.minute, 0, 59, "Minute", cx)?),
            PresetKind::EveryHours => Preset::EveryHours(self.num(&self.n, 1, 23, "Hours", cx)?, self.num(&self.minute, 0, 59, "Minute", cx)?),
            PresetKind::Daily => Preset::Daily(self.num(&self.hour, 0, 23, "Hour", cx)?, self.num(&self.minute, 0, 59, "Minute", cx)?),
            PresetKind::EveryDays => Preset::EveryDays(self.num(&self.n, 1, 31, "Days", cx)?, self.num(&self.hour, 0, 23, "Hour", cx)?, self.num(&self.minute, 0, 59, "Minute", cx)?),
            PresetKind::Weekly => {
                if self.days.is_empty() {
                    return Err("Pick at least one day.".into());
                }
                Preset::Weekly(self.days.clone(), self.num(&self.hour, 0, 23, "Hour", cx)?, self.num(&self.minute, 0, 59, "Minute", cx)?)
            }
            PresetKind::Monthly => Preset::Monthly(self.num(&self.dom, 1, 31, "Day of month", cx)?, self.num(&self.hour, 0, 23, "Hour", cx)?, self.num(&self.minute, 0, 59, "Minute", cx)?),
            PresetKind::Reboot => Preset::Reboot,
            PresetKind::Custom => {
                let e = ui::value(&self.custom, cx).trim().to_owned();
                m::normalize(&e)?;
                Preset::Custom(e)
            }
        })
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let expr = match self.preset(cx) {
            Ok(p) => p.to_expr(),
            Err(e) => {
                self.error = Some(e);
                cx.notify();
                return;
            }
        };
        let command = self.command_text(cx);
        if command.trim().is_empty() {
            self.error = Some("Enter the command to run.".into());
            cx.notify();
            return;
        }
        match &self.mode {
            EditMode::Native(Line::Native { raw, paused, .. }) => {
                if command.contains('\n') && command.trim().contains('\n') {
                    self.error = Some("A crontab line holds one command. Use “Manage with Rigs” for multi-line scripts.".into());
                    cx.notify();
                    return;
                }
                let line = format!("{expr} {}", command.trim());
                let new = if *paused { format!("{}{line}", m::OFF) } else { line };
                (self.on_save)(Request::Native { old: raw.clone(), new }, window, cx);
            }
            mode => {
                let name = ui::value(&self.name, cx).trim().to_owned();
                if name.is_empty() {
                    self.error = Some("Give the job a name.".into());
                    cx.notify();
                    return;
                }
                let timeout = match ui::value(&self.timeout, cx).trim().parse::<u64>() {
                    Ok(v) if v <= 7 * 86400 => v,
                    _ => {
                        self.error = Some("The time limit is in seconds, 0 for none (at most a week).".into());
                        cx.notify();
                        return;
                    }
                };
                let retain = match ui::value(&self.retain, cx).trim().parse::<u32>() {
                    Ok(v) if (1..=500).contains(&v) => v,
                    _ => {
                        self.error = Some("Keep between 1 and 500 run logs.".into());
                        cx.notify();
                        return;
                    }
                };
                let (id, old_raw, paused, adopt_raw) = match mode {
                    EditMode::Job(Some(j)) => (j.id.clone(), if j.orphan { String::new() } else { j.raw.clone() }, j.paused && !j.orphan, String::new()),
                    EditMode::Adopt(Line::Native { raw, paused, .. }) => (m::new_id(), String::new(), *paused, raw.clone()),
                    _ => (m::new_id(), String::new(), false, String::new()),
                };
                (self.on_save)(Request::Save(Save { id, name, expr, command, timeout, retain, skip_overlap: self.skip_overlap, paused, old_raw, adopt_raw }), window, cx);
            }
        }
    }

    fn insert_script(&mut self, s: crate::scripts::Script, window: &mut Window, cx: &mut Context<Self>) {
        let body = crate::scripts::with_defaults(&s.body);
        if let Some(c) = &self.command {
            c.update(cx, |c, cx| c.set_value(body, window, cx));
        }
        if self.managed() && ui::value(&self.name, cx).trim().is_empty() {
            self.name.update(cx, |n, cx| n.set_value(s.name.clone(), window, cx));
        }
        cx.notify();
    }

    fn small(t: &Theme, id: &'static str, state: &Entity<InputState>, w: f32) -> Div {
        div().w(px(w)).child(ui::mono_field(t, id, state))
    }
}

impl Render for JobDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.ensure_command(window, cx);
        let t = ui::t(cx);
        let weak = cx.entity().downgrade();
        let kinds = h_flex().gap(px(4.)).flex_wrap().children(PresetKind::ALL.iter().map(|k| {
            let k = *k;
            let sel = self.kind == k;
            let hover = t.control_hover;
            div()
                .id(SharedString::from(format!("pk-{k:?}")))
                .px(px(8.))
                .h(px(26.))
                .flex()
                .items_center()
                .rounded(px(6.))
                .border_1()
                .border_color(if sel { alpha(t.accent, 0.6) } else { t.subtle_border })
                .bg(if sel { alpha(t.accent, 0.14) } else { t.control })
                .text_size(px(12.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(if sel { t.accent } else { t.muted })
                .cursor_pointer()
                .hover(move |s| s.bg(hover))
                .on_click(cx.listener(move |d, _, _, cx| {
                    d.kind = k;
                    d.error = None;
                    cx.notify();
                }))
                .child(k.label())
        }));
        let label = |s: &str| div().text_size(px(12.5)).text_color(t.muted).child(s.to_owned());
        let at = |d: Div| d.child(label("at")).child(Self::small(&t, "jd-h", &self.hour, 56.)).child(div().text_size(px(13.)).text_color(t.dim).child(":")).child(Self::small(&t, "jd-m", &self.minute, 56.));
        let fields: AnyElement = match self.kind {
            PresetKind::EveryMinutes => h_flex().gap(px(8.)).items_center().child(label("every")).child(Self::small(&t, "jd-n", &self.n, 64.)).child(label("minutes")).into_any_element(),
            PresetKind::Hourly => h_flex().gap(px(8.)).items_center().child(label("every hour at minute")).child(Self::small(&t, "jd-m", &self.minute, 64.)).into_any_element(),
            PresetKind::EveryHours => h_flex().gap(px(8.)).items_center().child(label("every")).child(Self::small(&t, "jd-n", &self.n, 64.)).child(label("hours, at minute")).child(Self::small(&t, "jd-m", &self.minute, 64.)).into_any_element(),
            PresetKind::Daily => at(h_flex().gap(px(8.)).items_center().child(label("every day"))).into_any_element(),
            PresetKind::EveryDays => at(h_flex().gap(px(8.)).items_center().child(label("every")).child(Self::small(&t, "jd-n", &self.n, 64.)).child(label("days"))).into_any_element(),
            PresetKind::Weekly => {
                let names = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
                let order = [1u32, 2, 3, 4, 5, 6, 0];
                at(h_flex().gap(px(8.)).items_center().child(h_flex().gap(px(4.)).children(order.iter().map(|d| {
                    let d = *d;
                    let on = self.days.contains(&d);
                    div()
                        .id(("jd-day", d as usize))
                        .w(px(40.))
                        .h(px(26.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(6.))
                        .border_1()
                        .border_color(if on { alpha(t.accent, 0.6) } else { t.subtle_border })
                        .bg(if on { alpha(t.accent, 0.14) } else { t.control })
                        .text_size(px(12.))
                        .text_color(if on { t.accent } else { t.muted })
                        .cursor_pointer()
                        .on_click(cx.listener(move |dd, _, _, cx| {
                            if let Some(i) = dd.days.iter().position(|x| *x == d) {
                                dd.days.remove(i);
                            } else {
                                dd.days.push(d);
                            }
                            dd.error = None;
                            cx.notify();
                        }))
                        .child(names[d as usize])
                }))))
                .into_any_element()
            }
            PresetKind::Monthly => at(h_flex().gap(px(8.)).items_center().child(label("on day")).child(Self::small(&t, "jd-dom", &self.dom, 56.)).child(label("of every month"))).into_any_element(),
            PresetKind::Reboot => label("Runs once each time the server starts (@reboot).").into_any_element(),
            PresetKind::Custom => v_flex()
                .gap(px(6.))
                .child(ui::mono_field(&t, "jd-custom", &self.custom))
                .child(div().text_size(px(11.5)).text_color(t.dim).child("minute hour day-of-month month day-of-week. Names (MON, JAN) and @daily, @hourly … work too."))
                .into_any_element(),
        };
        let preview: AnyElement = match self.preset(cx) {
            Ok(p) => {
                let expr = p.to_expr();
                let runs = m::next_runs(&expr, self.now, &self.tz, 3);
                let now = self.now;
                let tz = self.tz.clone();
                h_flex()
                    .gap(px(12.))
                    .items_start()
                    .child(
                        v_flex()
                            .flex_1()
                            .gap(px(4.))
                            .p(px(12.))
                            .rounded(px(8.))
                            .bg(alpha(t.success, 0.07))
                            .border_1()
                            .border_color(alpha(t.success, 0.25))
                            .child(div().text_size(px(10.5)).font_weight(FontWeight::MEDIUM).text_color(t.dim).child("EXPRESSION"))
                            .child(div().text_size(px(17.)).font_family(MONO).text_color(t.success).child(expr.clone()))
                            .child(div().text_size(px(12.)).text_color(t.muted).child(m::describe(&expr))),
                    )
                    .child(
                        v_flex()
                            .w(px(250.))
                            .gap(px(4.))
                            .p(px(12.))
                            .rounded(px(8.))
                            .bg(t.rail)
                            .border_1()
                            .border_color(t.subtle_border)
                            .child(div().text_size(px(10.5)).font_weight(FontWeight::MEDIUM).text_color(t.dim).child(format!("NEXT RUNS · {}", tz.iana_name().unwrap_or("UTC").to_uppercase())))
                            .when(runs.is_empty(), |d| d.child(div().text_size(px(12.)).text_color(t.muted).child(if p == Preset::Reboot { "At the next boot" } else { "No upcoming run" })))
                            .children(runs.into_iter().map(|r| {
                                h_flex()
                                    .justify_between()
                                    .text_size(px(12.))
                                    .child(div().font_family(MONO).child(super::backup::model::fmt_server_time(r, &tz)))
                                    .child(div().text_color(t.dim).child(format!("in {}", ui::duration((r - now).max(0) as u64))))
                            })),
                    )
                    .into_any_element()
            }
            Err(e) => ui::notice(&t, Tone::Danger, "circle-alert", e, None).into_any_element(),
        };
        let mut scripts: Vec<(String, String)> = crate::scripts::all().into_iter().map(|s| (s.id.clone(), if s.builtin { format!("{} · built in", s.name) } else { s.name.clone() })).collect();
        scripts.insert(0, (String::new(), "Insert a script…".into()));
        let insert = ui::dropdown(&t, "jd-script", None, scripts, &String::new(), {
            let w = weak.clone();
            move |id: String, window, cx| {
                if let Some(s) = crate::scripts::all().into_iter().find(|s| s.id == id) {
                    let _ = w.update(cx, |d, cx| d.insert_script(s, window, cx));
                }
            }
        });
        let managed = self.managed();
        let editor: AnyElement = match &self.command {
            Some(c) => div().h(px(if managed { 130. } else { 64. })).rounded(px(6.)).border_1().border_color(t.border).bg(t.rail).overflow_hidden().font_family(MONO).text_size(px(12.)).child(Editor::new(c)).into_any_element(),
            None => div().h(px(64.)).into_any_element(),
        };
        let line_preview = match self.preset(cx) {
            Ok(p) if managed => Some(m::job_line(&p.to_expr(), "<id>", false)),
            Ok(p) => Some(format!("{} {}", p.to_expr(), self.command_text(cx).trim())),
            Err(_) => None,
        };
        let content = v_flex()
            .gap(px(14.))
            .when(managed, |d| {
                d.child(h_flex().gap(px(12.)).child(div().flex_1().child(ui::field(&t, "Job name", true, ui::text_field(&t, "jd-name", &self.name)))).child(div().w(px(200.)).child(ui::field(&t, "Runs as", false, div().h(px(30.)).px(px(10.)).flex().items_center().rounded(px(6.)).bg(t.rail).border_1().border_color(t.subtle_border).text_size(px(12.5)).font_family(MONO).text_color(t.muted).child(self.owner.clone())))))
            })
            .when(matches!(self.mode, EditMode::Adopt(_)), |d| d.child(ui::notice(&t, Tone::Accent, "zap", "Rigs replaces the crontab line with a managed job: same schedule and command, plus a time limit, overlap protection and run logs.", None)))
            .child(ui::field(&t, "When should it run", true, v_flex().gap(px(10.)).child(kinds).child(fields)))
            .child(preview)
            .child(
                v_flex()
                    .gap(px(6.))
                    .child(h_flex().items_center().child(div().flex_1().child(ui::field(&t, if managed { "Command or script" } else { "Command" }, true, div()))).when(managed, |d| d.child(insert)))
                    .child(editor)
                    .when(managed, |d| d.child(div().text_size(px(11.5)).text_color(t.dim).child("Runs with bash in the account's home folder. Output and errors go to the run's log."))),
            )
            .when(managed, |d| {
                d.child(
                    h_flex()
                        .gap(px(12.))
                        .items_end()
                        .child(div().w(px(150.)).child(ui::field(&t, "Time limit (seconds)", false, ui::mono_field(&t, "jd-timeout", &self.timeout))))
                        .child(div().w(px(150.)).child(ui::field(&t, "Keep last runs", false, ui::mono_field(&t, "jd-retain", &self.retain))))
                        .child(ui::field(&t, "If the last run is still going", false, h_flex().child(ui::segmented(&t, "jd-overlap", &[(true, "Skip this run"), (false, "Run anyway")], &self.skip_overlap, {
                            let w = weak.clone();
                            move |v, _, cx| {
                                let _ = w.update(cx, |d, cx| {
                                    d.skip_overlap = v;
                                    cx.notify();
                                });
                            }
                        })))),
                )
            })
            .when_some(line_preview, |d, l| {
                d.child(v_flex().gap(px(4.)).child(div().text_size(px(10.5)).font_weight(FontWeight::MEDIUM).text_color(t.dim).child("CRONTAB LINE")).child(div().px(px(10.)).py(px(7.)).rounded(px(6.)).bg(t.rail).border_1().border_color(t.subtle_border).font_family(MONO).text_size(px(11.)).text_color(t.muted).child(l)))
            });
        let title = match &self.mode {
            EditMode::Job(None) => "New cron job",
            EditMode::Job(Some(_)) => "Edit cron job",
            EditMode::Native(_) => "Edit crontab line",
            EditMode::Adopt(_) => "Manage with Rigs",
        };
        let footer = vec![
            div().flex_1().text_size(px(11.5)).text_color(t.danger).child(self.error.clone().unwrap_or_default()).into_any_element(),
            ui::button("jd-cancel", "Cancel").on_click(|_, _, cx| overlay::close_modal(cx)).render(&t).into_any_element(),
            ui::primary("jd-save", match &self.mode {
                EditMode::Job(None) => "Create job",
                EditMode::Adopt(_) => "Manage with Rigs",
                _ => "Save",
            })
            .icon("check")
            .on_click(cx.listener(|d, _, window, cx| d.save(window, cx)))
            .render(&t)
            .into_any_element(),
        ];
        overlay::frame(&t, title, 740., content, footer)
    }
}

// ---------------------------------------------------------------- runs

struct RunsDialog {
    parent: Entity<CronView>,
    id: String,
    selected: Option<i64>,
    log: Option<(i64, String, u64)>,
    loading_log: bool,
    scroll: ScrollHandle,
    _sub: Subscription,
}

impl RunsDialog {
    /// Opened from inside a CronView update, so it must not read the parent
    /// here; the first log loads on the next tick.
    fn new(parent: Entity<CronView>, id: String, newest: Option<i64>, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let sub = cx.observe(&parent, |d: &mut Self, _, cx| {
            // Follow the newest run when one finishes while the log is open.
            let newest = d.job(cx).and_then(|j| j.history.iter().rev().find(|r| r.code.is_some()).map(|r| r.start));
            if let Some(n) = newest {
                if d.selected.is_none_or(|s| s < n) && d.log.as_ref().is_none_or(|(s, _, _)| *s != n) {
                    d.select(n, cx);
                }
            }
            cx.notify();
        });
        if let Some(n) = newest {
            cx.spawn(async move |this, cx| {
                let _ = this.update(cx, |d, cx| d.select(n, cx));
            })
            .detach();
        }
        RunsDialog { parent, id, selected: newest, log: None, loading_log: newest.is_some(), scroll: ScrollHandle::new(), _sub: sub }
    }

    fn job(&self, cx: &App) -> Option<Job> {
        self.parent.read(cx).listing.as_ref().and_then(|l| l.jobs.iter().find(|j| j.id == self.id).cloned())
    }

    fn select(&mut self, start: i64, cx: &mut Context<Self>) {
        self.selected = Some(start);
        self.loading_log = true;
        cx.notify();
        let script = m::log_script(&self.id, start);
        let root = { let p = self.parent.read(cx); p.root && p.ctx.server.user != "root" };
        let session = self.parent.read(cx).ctx.session.clone();
        let done = move |d: &mut Self, out: anyhow::Result<crate::ssh::Output>, cx: &mut Context<Self>| {
            d.loading_log = false;
            let text = match out {
                Ok(o) if o.stdout.starts_with("@@GONE") => "This run's log was removed (only the last runs are kept).".to_owned(),
                Ok(o) => {
                    let (head, rest) = o.stdout.split_once('\n').unwrap_or(("", ""));
                    let size = head.strip_prefix("@@SIZE ").and_then(|s| s.trim().parse().ok()).unwrap_or(0);
                    d.log = Some((start, crate::scripts::strip_ansi(rest), size));
                    d.scroll.scroll_to_bottom();
                    cx.notify();
                    return;
                }
                Err(e) => format!("{e:#}"),
            };
            d.log = Some((start, text, 0));
            cx.notify();
        };
        if root {
            sudo_exec(cx, &session, script, done);
        } else {
            crate::remote::exec(cx, &session, script, done).detach();
        }
    }
}

impl Render for RunsDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        let Some(job) = self.job(cx) else {
            return overlay::frame(&t, "Runs", 520., div().text_size(px(12.5)).text_color(t.muted).child("This job is gone."), vec![ui::button("rn-close", "Close").on_click(|_, _, cx| overlay::close_modal(cx)).render(&t).into_any_element()]);
        };
        let (skew, tz) = { let p = self.parent.read(cx); (p.ctx.info.clock_skew, p.tz()) };
        let now = crate::store::now() + skew;
        let runs: Vec<m::Run> = job.history.iter().rev().cloned().collect();
        let list = v_flex()
            .id("rn-list")
            .w(px(250.))
            .flex_none()
            .h_full()
            .overflow_y_scroll()
            .border_r_1()
            .border_color(t.subtle_border)
            .when_some(job.running, |d, s| {
                d.child(h_flex().px(px(12.)).py(px(9.)).gap(px(8.)).items_center().border_b_1().border_color(t.subtle_border).child(ui::spinner("rn-live", 12., t.accent)).child(v_flex().child(div().text_size(px(12.5)).text_color(t.accent).child("Running now")).child(div().text_size(px(11.)).text_color(t.dim).child(format!("for {}", ui::duration((now - s).max(0) as u64))))))
            })
            .when(runs.is_empty() && job.running.is_none(), |d| d.child(div().p(px(14.)).text_size(px(12.)).text_color(t.muted).child("No runs yet. Use Run now to try it.")))
            .children(runs.iter().enumerate().map(|(i, r)| {
                let sel = self.selected == Some(r.start) && r.code.is_some();
                let start = r.start;
                let (icon, color, what) = match r.code {
                    None => ("circle-minus", t.dim, "skipped (still running)".to_owned()),
                    Some(0) => ("circle-check", t.success, format!("ok · {}", super::backup::model::fmt_dur(r.secs))),
                    Some(124) => ("timer", t.danger, format!("timed out · {}", super::backup::model::fmt_dur(r.secs))),
                    Some(c) => ("circle-x", t.danger, format!("exit {c} · {}", super::backup::model::fmt_dur(r.secs))),
                };
                let hover = t.row_hover;
                h_flex()
                    .id(("rn-run", i))
                    .px(px(12.))
                    .py(px(8.))
                    .gap(px(8.))
                    .items_center()
                    .when(sel, |d| d.bg(t.selected))
                    .when(r.code.is_some(), |d| d.cursor_pointer().hover(move |s| s.bg(hover)).on_click(cx.listener(move |d, _, _, cx| d.select(start, cx))))
                    .child(ui::icon(icon, 13., color))
                    .child(
                        v_flex()
                            .min_w_0()
                            .child(div().text_size(px(12.5)).font_family(MONO).child(super::backup::model::fmt_server_time(r.start, &tz)))
                            .child(div().text_size(px(11.)).text_color(t.dim).child(format!("{what}{}", if r.manual { " · manual" } else { "" }))),
                    )
            }));
        let log: AnyElement = match &self.log {
            _ if self.loading_log && self.log.is_none() => div().p(px(16.)).child(ui::spinner("rn-log", 14., t.dim)).into_any_element(),
            Some((_, text, size)) => v_flex()
                .flex_1()
                .min_w_0()
                .h_full()
                .when(*size > 262_144, |d| d.child(div().px(px(12.)).py(px(6.)).text_size(px(11.)).text_color(t.dim).child(format!("Showing the last 256 KB of {}.", ui::bytes(*size as f64)))))
                .child(
                    div()
                        .id("rn-text")
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .track_scroll(&self.scroll)
                        .px(px(12.))
                        .py(px(10.))
                        .font_family(MONO)
                        .text_size(px(11.5))
                        .line_height(px(17.))
                        .child(if text.trim().is_empty() { "(no output)".to_owned() } else { text.trim_end().to_owned() }),
                )
                .into_any_element(),
            None => div().p(px(16.)).text_size(px(12.)).text_color(t.muted).child("Pick a run to see its output.").into_any_element(),
        };
        let body = v_flex()
            .gap(px(10.))
            .child(h_flex().gap(px(10.)).items_center().child(div().text_size(px(12.)).font_family(MONO).text_color(t.muted).child(job.expr.clone())).child(div().text_size(px(12.)).text_color(t.dim).child(m::describe(&job.expr))).when(job.paused, |d| d.child(ui::pill(&t, "paused", Tone::Muted))).child(div().flex_1()).child(div().text_size(px(11.5)).text_color(t.dim).child(format!("time limit {} · keeps {} runs", if job.timeout == 0 { "none".to_owned() } else { super::backup::model::fmt_dur(job.timeout as i64) }, job.retain))))
            .child(h_flex().h(px(420.)).rounded(px(8.)).border_1().border_color(t.subtle_border).bg(t.canvas).overflow_hidden().child(list).child(log));
        let parent = self.parent.clone();
        let jj = job.clone();
        let busy = job.running.is_some() || self.parent.read(cx).watching.as_ref().is_some_and(|(id, _)| *id == job.id);
        let footer = vec![
            div().flex_1().into_any_element(),
            ui::button("rn-close", "Close").on_click(|_, _, cx| overlay::close_modal(cx)).render(&t).into_any_element(),
            ui::primary("rn-run", if busy { "Running…" } else { "Run now" }).icon("play").disabled(busy || job.orphan).on_click(move |_, _, cx| parent.update(cx, |v, cx| v.run_now(&jj, cx))).render(&t).into_any_element(),
        ];
        overlay::frame(&t, job.name.clone(), 860., body, footer)
    }
}
