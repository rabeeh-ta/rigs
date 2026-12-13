//! Terminal: tabs of interactive shells on the server. Each tab is a local PTY
//! running `ssh -tt` over the session's ControlMaster socket (no new login),
//! emulated by alacritty_terminal and painted by `element::TerminalElement`.

#[path = "terminal_element.rs"]
mod element;
#[path = "terminal_input.rs"]
mod input;
#[path = "terminal_keys.rs"]
mod keys;
#[path = "terminal_pty.rs"]
mod pty;
#[cfg(test)]
#[path = "terminal_tests.rs"]
mod tests;

use super::{Ctx, is_visible};
use crate::overlay;
use crate::theme::{MONO, Theme, alpha};
use crate::ui::{self, Tone};
use crate::workspace::Section;
use alacritty_terminal::event::Event as TermEvent;
use alacritty_terminal::event_loop::EventLoopSender;
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Point as GridPoint, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::TermMode;
use element::{Geom, MouseInput, Palette, TerminalElement, grid_point};
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_base::{h_flex, v_flex};
use pty::{GridSize, Listener, Pty, SharedTerm, Tagged};
use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const MAX_TABS: usize = 6;
const WARN_TABS: usize = 4;
const PADDING: f32 = 8.;
const BLINK: Duration = Duration::from_millis(530);

#[derive(Clone, PartialEq)]
enum State {
    /// Waiting for the first layout so the PTY starts at the right size.
    Pending,
    Live,
    Ended(String),
}

#[derive(Clone, Copy, PartialEq)]
enum Drag {
    Select,
    Report(keys::MouseButton),
}

struct Tab {
    id: u64,
    number: usize,
    title: Option<String>,
    custom: Option<String>,
    term: SharedTerm,
    listener: Listener,
    generation: Arc<AtomicU64>,
    pty: Option<Pty>,
    sender: Option<EventLoopSender>,
    state: State,
    exit_code: Option<i32>,
    focus: FocusHandle,
    geom: Rc<Cell<Option<Geom>>>,
    drag: Option<Drag>,
    scroll_px: f32,
    /// IME composition in progress (drawn, not yet sent).
    marked: String,
    scrollback: usize,
}

impl Tab {
    fn name(&self) -> String {
        self.custom.clone().or_else(|| self.title.clone()).unwrap_or_else(|| format!("Shell {}", self.number))
    }

    fn write(&self, bytes: Vec<u8>) {
        if let Some(p) = &self.pty {
            p.write(bytes);
        }
    }

    fn mode(&self) -> TermMode {
        *self.term.lock().mode()
    }
}

pub struct TerminalSection {
    ctx: Ctx,
    tabs: Vec<Tab>,
    active: usize,
    /// The tab shown in the right pane while split.
    split: Option<u64>,
    next_id: u64,
    tx: async_channel::Sender<Tagged>,
    font_delta: f32,
    blink_on: bool,
    blink_wanted: bool,
    last_input: Instant,
    pending_focus: bool,
    /// Focus this pane instead of the active one on the next render.
    focus_next: Option<FocusHandle>,
    /// The pane the toolbar acts on.
    last_focused: Option<u64>,
    was_visible: bool,
    _events: Task<()>,
    _blink: Task<()>,
    _subs: Vec<Subscription>,
}

impl TerminalSection {
    pub fn new(ctx: Ctx, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let (tx, rx) = async_channel::unbounded::<Tagged>();
        // Coalesce PTY events: drain what is queued, repaint once, then wait a frame.
        let events = cx.spawn(async move |this, cx| {
            while let Ok(first) = rx.recv().await {
                let mut batch = vec![first];
                while let Ok(more) = rx.try_recv() {
                    batch.push(more);
                }
                if this.update(cx, |v, cx| v.on_events(batch, cx)).is_err() {
                    break;
                }
                cx.background_executor().timer(Duration::from_millis(8)).await;
            }
        });
        let blink = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(BLINK).await;
                if this.update(cx, |v, cx| v.blink_tick(cx)).is_err() {
                    break;
                }
            }
        });
        let mut subs = vec![cx.observe(&crate::model::model(cx), |v: &mut Self, _, cx| v.check_visible(cx))];
        if let Some(ws) = ctx.workspace.upgrade() {
            subs.push(cx.observe(&ws, |v: &mut Self, _, cx| v.check_visible(cx)));
        }
        let mut v = TerminalSection {
            ctx,
            tabs: vec![],
            active: 0,
            split: None,
            next_id: 1,
            tx,
            font_delta: 0.,
            blink_on: true,
            blink_wanted: false,
            last_input: Instant::now(),
            pending_focus: true,
            focus_next: None,
            last_focused: None,
            was_visible: true,
            _events: events,
            _blink: blink,
            _subs: subs,
        };
        v.add_tab(cx);
        v
    }

    // ---- tabs ----------------------------------------------------------

    fn add_tab(&mut self, cx: &mut Context<Self>) -> Option<u64> {
        if self.tabs.len() >= MAX_TABS {
            overlay::toast(cx, Tone::Warn, format!("{MAX_TABS} terminals are open. Close one to open another."));
            return None;
        }
        let id = self.next_id;
        self.next_id += 1;
        let number = (1..).find(|n| !self.tabs.iter().any(|t| t.number == *n)).unwrap_or(1);
        let generation = Arc::new(AtomicU64::new(0));
        let listener = Listener { tab: id, current: generation.clone(), fixed: None, tx: self.tx.clone() };
        let settings = crate::model::settings(cx);
        // Start at the current pane's size so a new tab can spawn at once.
        let geom = self.tabs.get(self.active).and_then(|t| t.geom.get());
        let (cols, rows) = geom.map(|g| (g.cols, g.rows)).unwrap_or((80, 24));
        let term = pty::new_term(listener.clone(), cols, rows, settings.terminal_scrollback);
        let tab = Tab {
            id,
            number,
            title: None,
            custom: None,
            term,
            listener,
            generation,
            pty: None,
            sender: None,
            state: State::Pending,
            exit_code: None,
            focus: cx.focus_handle(),
            geom: Rc::new(Cell::new(geom)),
            drag: None,
            scroll_px: 0.,
            marked: String::new(),
            scrollback: settings.terminal_scrollback,
        };
        self.tabs.push(tab);
        let idx = self.tabs.len() - 1;
        if geom.is_some() {
            self.spawn(idx, false, cx);
        }
        self.active = idx;
        self.pending_focus = true;
        if self.tabs.len() == WARN_TABS {
            overlay::toast(cx, Tone::Warn, format!("{WARN_TABS} terminals open. Each is a channel on this server's connection."));
        }
        cx.notify();
        Some(id)
    }

    fn index_of(&self, id: u64) -> Option<usize> {
        self.tabs.iter().position(|t| t.id == id)
    }

    /// Starts (or restarts) the PTY for a tab, keeping its scrollback.
    fn spawn(&mut self, idx: usize, restart: bool, cx: &mut Context<Self>) {
        let session = self.ctx.session.clone();
        let Some(tab) = self.tabs.get_mut(idx) else { return };
        let Some(g) = tab.geom.get() else { return };
        tab.pty = None;
        tab.sender = None;
        tab.exit_code = None;
        tab.generation.fetch_add(1, Ordering::Relaxed);
        {
            let mut term = tab.term.lock();
            term.resize(GridSize { cols: g.cols as usize, rows: g.rows as usize });
            if restart {
                // Undo modes the old program left on, then start below the old output.
                let mut parser: alacritty_terminal::vte::ansi::Processor = alacritty_terminal::vte::ansi::Processor::new();
                parser.advance(&mut *term, b"\x1b[?1049l\x1b[?1l\x1b[?2004l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?25h\x1b[0m\r\n");
            }
        }
        let size = pty::window_size(g.cols, g.rows, f32::from(g.cell.width), f32::from(g.cell.height));
        match Pty::spawn(&session, tab.term.clone(), tab.listener.clone(), size) {
            Ok(p) => {
                tab.sender = Some(p.sender());
                tab.pty = Some(p);
                tab.state = State::Live;
            }
            Err(e) => tab.state = State::Ended(format!("Could not start ssh: {e:#}")),
        }
        cx.notify();
    }

    fn request_close(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some(idx) = self.index_of(id) else { return };
        let tab = &self.tabs[idx];
        if tab.state == State::Live && crate::model::settings(cx).confirm_destructive {
            let weak = cx.entity().downgrade();
            overlay::confirm(cx, format!("Close {}?", tab.name()), "Any command still running in it will be stopped.", None, "Close", true, move |_, cx| {
                let _ = weak.update(cx, |v, cx| v.close_tab(id, cx));
            });
        } else {
            self.close_tab(id, cx);
        }
    }

    fn close_tab(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some(idx) = self.index_of(id) else { return };
        let active_id = self.tabs.get(self.active).map(|t| t.id);
        self.tabs.remove(idx); // dropping the Pty shuts its loop down and hangs up ssh
        if self.split == Some(id) || self.tabs.len() < 2 {
            self.split = None;
        }
        self.active = match active_id {
            Some(a) if a != id => self.index_of(a).unwrap_or(0),
            _ => idx.saturating_sub(1).min(self.tabs.len().saturating_sub(1)),
        };
        if self.split.is_some() && self.split == self.tabs.get(self.active).map(|t| t.id) {
            self.split = None;
        }
        self.pending_focus = true;
        cx.notify();
    }

    fn select_tab(&mut self, idx: usize, cx: &mut Context<Self>) {
        if idx >= self.tabs.len() {
            return;
        }
        let new_id = self.tabs[idx].id;
        // Picking the tab shown on the right swaps the panes.
        if self.split == Some(new_id) {
            self.split = self.tabs.get(self.active).map(|t| t.id);
        }
        self.active = idx;
        self.pending_focus = true;
        cx.notify();
    }

    fn rename(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(idx) = self.index_of(id) else { return };
        let current = self.tabs[idx].custom.clone().unwrap_or_default();
        let weak = cx.entity().downgrade();
        overlay::prompt(window, cx, "Rename terminal", "Leave empty to use the shell's title.", "Name", &current, false, "Rename", move |name, _, cx| {
            let _ = weak.update(cx, |v, cx| {
                if let Some(i) = v.index_of(id) {
                    let name: String = name.trim().chars().take(50).collect();
                    let auto = name.strip_prefix("Shell ").is_some_and(|n| n.parse::<usize>().is_ok());
                    v.tabs[i].custom = (!name.is_empty() && !auto).then_some(name);
                    v.pending_focus = true;
                    cx.notify();
                }
            });
        });
    }

    fn toggle_split(&mut self, cx: &mut Context<Self>) {
        if self.split.take().is_some() {
            self.pending_focus = true;
            cx.notify();
            return;
        }
        let active = self.active;
        let other = (0..self.tabs.len()).map(|i| (active + 1 + i) % self.tabs.len()).find(|&i| i != active).map(|i| self.tabs[i].id);
        let right = match other {
            Some(id) => Some(id),
            None => {
                let id = self.add_tab(cx);
                self.active = active;
                id
            }
        };
        if let Some(id) = right {
            self.split = Some(id);
            self.last_focused = Some(id);
            if let Some(i) = self.index_of(id) {
                let h = self.tabs[i].focus.clone();
                self.focus_next = Some(h);
            }
        }
        cx.notify();
    }

    // ---- events from the PTYs -------------------------------------------

    fn on_events(&mut self, batch: Vec<Tagged>, cx: &mut Context<Self>) {
        let palette = Palette::from_theme(&ui::t(cx));
        for (id, generation, ev) in batch {
            let Some(tab) = self.tabs.iter_mut().find(|t| t.id == id) else { continue };
            if generation != tab.generation.load(Ordering::Relaxed) {
                continue;
            }
            match ev {
                TermEvent::Title(s) => {
                    let s = s.trim().to_owned();
                    tab.title = (!s.is_empty()).then_some(s);
                }
                TermEvent::ResetTitle => tab.title = None,
                TermEvent::PtyWrite(s) => tab.write(s.into_bytes()),
                TermEvent::ClipboardStore(_, text) => cx.write_to_clipboard(ClipboardItem::new_string(text)),
                TermEvent::ColorRequest(i, reply) => {
                    let c = {
                        let term = tab.term.lock();
                        let colors = *term.colors();
                        let color = match i {
                            256 => alacritty_terminal::vte::ansi::Color::Named(alacritty_terminal::vte::ansi::NamedColor::Foreground),
                            257 => alacritty_terminal::vte::ansi::Color::Named(alacritty_terminal::vte::ansi::NamedColor::Background),
                            258 => alacritty_terminal::vte::ansi::Color::Named(alacritty_terminal::vte::ansi::NamedColor::Cursor),
                            i => alacritty_terminal::vte::ansi::Color::Indexed(i.min(255) as u8),
                        };
                        element::resolve(color, &colors, &palette)
                    };
                    let rgba = Rgba::from(c);
                    let rgb = alacritty_terminal::vte::ansi::Rgb { r: (rgba.r * 255.) as u8, g: (rgba.g * 255.) as u8, b: (rgba.b * 255.) as u8 };
                    tab.write(reply(rgb).into_bytes());
                }
                TermEvent::TextAreaSizeRequest(reply) => {
                    if let Some(g) = tab.geom.get() {
                        tab.write(reply(pty::window_size(g.cols, g.rows, f32::from(g.cell.width), f32::from(g.cell.height))).into_bytes());
                    }
                }
                TermEvent::ChildExit(code) => tab.exit_code = Some(code),
                TermEvent::Exit => {
                    if tab.state == State::Live {
                        tab.pty = None;
                        tab.sender = None;
                        tab.drag = None;
                        tab.marked.clear();
                        let msg = match tab.exit_code {
                            Some(255) if !self.ctx.session.is_alive() => "The connection to the server dropped.".to_owned(),
                            Some(0) | None => "The shell exited.".to_owned(),
                            Some(code) => format!("The shell exited with code {code}."),
                        };
                        tab.state = State::Ended(msg);
                    }
                }
                // Clipboard reads by remote programs are not allowed.
                TermEvent::ClipboardLoad(..) => {}
                TermEvent::Wakeup | TermEvent::MouseCursorDirty | TermEvent::CursorBlinkingChange | TermEvent::Bell => {}
            }
        }
        cx.notify();
    }

    fn blink_tick(&mut self, cx: &mut Context<Self>) {
        let want = self.blink_wanted && self.was_visible;
        let next = if !want || self.last_input.elapsed() < BLINK { true } else { !self.blink_on };
        if next != self.blink_on {
            self.blink_on = next;
            cx.notify();
        }
    }

    fn check_visible(&mut self, cx: &mut Context<Self>) {
        let vis = is_visible(&self.ctx, Section::Terminal, cx);
        if vis && !self.was_visible {
            self.pending_focus = true;
            cx.notify();
        }
        self.was_visible = vis;
    }

    // ---- input -------------------------------------------------------------

    fn font_size(&self, cx: &App) -> f32 {
        (crate::model::settings(cx).terminal_font_size + self.font_delta).clamp(8., 28.)
    }

    fn bump_font(&mut self, d: f32, cx: &mut Context<Self>) {
        let base = crate::model::settings(cx).terminal_font_size;
        self.font_delta = if d == 0. { 0. } else { ((base + self.font_delta + d).clamp(8., 28.)) - base };
        cx.notify();
    }

    fn copy_selection(&mut self, id: u64, cx: &mut Context<Self>) -> bool {
        let Some(i) = self.index_of(id) else { return false };
        let text = self.tabs[i].term.lock().selection_to_string().filter(|s| !s.is_empty());
        match text {
            Some(text) => {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
                true
            }
            None => false,
        }
    }

    fn paste(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some(i) = self.index_of(id) else { return };
        let text = cx.read_from_clipboard().and_then(|c| c.text()).filter(|t| !t.is_empty());
        let Some(text) = text else {
            overlay::toast(cx, Tone::Warn, "Nothing to paste. The clipboard is empty.");
            return;
        };
        self.paste_text(i, &text, cx);
    }

    fn paste_text(&mut self, i: usize, text: &str, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(i) else { return };
        let bytes = keys::paste_bytes(text, tab.mode());
        tab.term.lock().scroll_display(Scroll::Bottom);
        tab.write(bytes);
        self.last_input = Instant::now();
        cx.notify();
    }

    /// Sends committed text (typing, IME, dead keys, emoji, dictation) to a tab.
    fn send_text(&mut self, i: usize, text: &str, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get_mut(i) else { return };
        tab.marked.clear();
        if tab.state != State::Live || text.is_empty() {
            cx.notify();
            return;
        }
        {
            let mut term = tab.term.lock();
            if term.grid().display_offset() != 0 {
                term.scroll_display(Scroll::Bottom);
            }
        }
        tab.write(keys::text_bytes(text));
        self.last_input = Instant::now();
        self.blink_on = true;
        cx.notify();
    }

    /// Cmd+K: drop the scrollback and move the prompt line to the top.
    fn clear(&mut self, id: u64, cx: &mut Context<Self>) {
        use alacritty_terminal::vte::ansi::{ClearMode, Handler};
        let Some(i) = self.index_of(id) else { return };
        let mut term = self.tabs[i].term.lock();
        term.scroll_display(Scroll::Bottom);
        if !term.mode().contains(TermMode::ALT_SCREEN) {
            let line = term.grid().cursor.point.line.0.max(0) as usize;
            if line > 0 {
                Handler::scroll_up(&mut *term, line);
                Handler::move_up(&mut *term, line);
            }
        }
        Handler::clear_screen(&mut *term, ClearMode::Saved);
        term.selection = None;
        drop(term);
        cx.notify();
    }

    fn select_all(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some(i) = self.index_of(id) else { return };
        let mut term = self.tabs[i].term.lock();
        let (top, bottom, last) = (term.grid().topmost_line(), term.grid().bottommost_line(), term.grid().last_column());
        let mut sel = Selection::new(SelectionType::Simple, GridPoint::new(top, Column(0)), Side::Left);
        sel.update(GridPoint::new(bottom, last), Side::Right);
        term.selection = Some(sel);
        drop(term);
        cx.notify();
    }

    fn copy_all(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some(i) = self.index_of(id) else { return };
        let text = {
            let term = self.tabs[i].term.lock();
            let g = term.grid();
            term.bounds_to_string(GridPoint::new(g.topmost_line(), Column(0)), GridPoint::new(g.bottommost_line(), g.last_column()))
        };
        let text = text.lines().map(str::trim_end).collect::<Vec<_>>().join("\n");
        let text = text.trim_end_matches('\n').to_owned();
        if text.trim().is_empty() {
            overlay::toast(cx, Tone::Muted, "There is no output to copy.");
            return;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        overlay::ok(cx, "Terminal output copied");
    }

    fn key_down(&mut self, id: u64, e: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let k = &e.keystroke;
        let m = k.modifiers;
        if m.platform {
            let handled = match k.key.as_str() {
                "c" if !m.shift => {
                    self.copy_selection(id, cx);
                    true
                }
                "v" if !m.shift => {
                    self.paste(id, cx);
                    true
                }
                "k" => {
                    self.clear(id, cx);
                    true
                }
                "a" => {
                    self.select_all(id, cx);
                    true
                }
                "t" if !m.shift => {
                    self.add_tab(cx);
                    true
                }
                "w" if !m.shift => {
                    self.request_close(id, cx);
                    true
                }
                "=" | "+" => {
                    self.bump_font(1., cx);
                    true
                }
                "-" => {
                    self.bump_font(-1., cx);
                    true
                }
                "0" => {
                    self.bump_font(0., cx);
                    true
                }
                "d" if !m.shift => {
                    self.toggle_split(cx);
                    true
                }
                "[" | "{" if m.shift => {
                    let n = self.tabs.len();
                    if n > 0 {
                        self.select_tab((self.active + n - 1) % n, cx);
                    }
                    true
                }
                "]" | "}" if m.shift => {
                    let n = self.tabs.len();
                    if n > 0 {
                        self.select_tab((self.active + 1) % n, cx);
                    }
                    true
                }
                d if d.len() == 1 && ("1"..="6").contains(&d) => {
                    self.select_tab(d.parse::<usize>().unwrap_or(1) - 1, cx);
                    true
                }
                _ => false,
            };
            if handled {
                cx.stop_propagation();
            }
            return;
        }
        let Some(i) = self.index_of(id) else { return };
        let tab = &self.tabs[i];
        if tab.state != State::Live {
            if matches!(k.key.as_str(), "enter" | "space") && !m.control && !m.alt {
                self.reconnect(id, window, cx);
                cx.stop_propagation();
            }
            return;
        }
        // Printable text is left to the platform input handler (`input.rs`), which
        // also carries IME and dead-key composition; sending it here too would double it.
        if let Some(bytes) = keys::key_down_bytes(k, tab.mode()) {
            {
                let mut term = tab.term.lock();
                if term.grid().display_offset() != 0 {
                    term.scroll_display(Scroll::Bottom);
                }
            }
            tab.write(bytes);
            self.last_input = Instant::now();
            self.blink_on = true;
            cx.stop_propagation();
            cx.notify();
        }
    }

    fn reconnect(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        if !self.ctx.session.is_alive() {
            if let Some(ws) = self.ctx.workspace.upgrade() {
                ws.update(cx, |w, cx| w.connect(window, cx));
            }
            return;
        }
        if let Some(i) = self.index_of(id) {
            self.spawn(i, true, cx);
            self.pending_focus = true;
        }
    }

    fn on_mouse(&mut self, id: u64, input: MouseInput, window: &mut Window, cx: &mut Context<Self>) {
        let Some(i) = self.index_of(id) else { return };
        let copy_on_select = crate::model::settings(cx).copy_on_select;
        let tab = &mut self.tabs[i];
        // Moves and releases anywhere in the window only matter mid-drag.
        if matches!(input, MouseInput::Move(_) | MouseInput::Up(_)) && tab.drag.is_none() {
            return;
        }
        let Some(g) = tab.geom.get() else { return };
        let mode = *tab.term.lock().mode();
        let reporting = mode.intersects(TermMode::MOUSE_MODE) && tab.state == State::Live;
        match input {
            MouseInput::Down(e) => {
                window.focus(&tab.focus, cx);
                self.last_focused = Some(id);
                let (col, line, right) = g.cell_at(e.position);
                if reporting && !e.modifiers.shift {
                    let button = match e.button {
                        MouseButton::Left => keys::MouseButton::Left,
                        MouseButton::Middle => keys::MouseButton::Middle,
                        MouseButton::Right => keys::MouseButton::Right,
                        _ => return,
                    };
                    if let Some(b) = keys::mouse_report(button, true, false, col, line, &e.modifiers, mode) {
                        tab.write(b);
                    }
                    tab.drag = Some(Drag::Report(button));
                    return;
                }
                if e.button != MouseButton::Left {
                    return;
                }
                let mut term = tab.term.lock();
                let point = grid_point(term.grid().display_offset(), col, line);
                let side = if right { Side::Right } else { Side::Left };
                match (e.click_count, e.modifiers.shift, term.selection.as_mut()) {
                    (1, true, Some(sel)) => sel.update(point, side),
                    (n, _, _) => {
                        let ty = match n {
                            2 => SelectionType::Semantic,
                            n if n >= 3 => SelectionType::Lines,
                            _ => SelectionType::Simple,
                        };
                        term.selection = Some(Selection::new(ty, point, side));
                    }
                }
                drop(term);
                tab.drag = Some(Drag::Select);
                cx.notify();
            }
            MouseInput::Move(e) => match tab.drag {
                Some(Drag::Select) if e.pressed_button == Some(MouseButton::Left) => {
                    let mut term = tab.term.lock();
                    // Dragging past an edge scrolls the history.
                    if e.position.y < g.origin.y {
                        term.scroll_display(Scroll::Delta(1));
                    } else if e.position.y > g.origin.y + g.cell.height * g.rows as f32 {
                        term.scroll_display(Scroll::Delta(-1));
                    }
                    let (col, line, right) = g.cell_at(e.position);
                    let point = grid_point(term.grid().display_offset(), col, line);
                    if let Some(sel) = term.selection.as_mut() {
                        sel.update(point, if right { Side::Right } else { Side::Left });
                    }
                    drop(term);
                    cx.notify();
                }
                Some(Drag::Report(b)) if e.pressed_button.is_some() && mode.intersects(TermMode::MOUSE_DRAG | TermMode::MOUSE_MOTION) => {
                    let (col, line, _) = g.cell_at(e.position);
                    if let Some(bytes) = keys::mouse_report(b, true, true, col, line, &e.modifiers, mode) {
                        tab.write(bytes);
                    }
                }
                _ => {}
            },
            MouseInput::Up(e) => match tab.drag.take() {
                Some(Drag::Select) => {
                    let mut term = tab.term.lock();
                    if term.selection.as_ref().is_some_and(|s| s.is_empty()) {
                        term.selection = None;
                    }
                    let text = term.selection_to_string().filter(|s| !s.is_empty());
                    drop(term);
                    if let (true, Some(text)) = (copy_on_select, text) {
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                    }
                    cx.notify();
                }
                Some(Drag::Report(b)) => {
                    let (col, line, _) = g.cell_at(e.position);
                    if let Some(bytes) = keys::mouse_report(b, false, false, col, line, &e.modifiers, mode) {
                        tab.write(bytes);
                    }
                }
                None => {}
            },
            MouseInput::Scroll(e) => {
                let dy = f32::from(e.delta.pixel_delta(g.cell.height).y);
                let ch = f32::from(g.cell.height).max(1.);
                tab.scroll_px += dy;
                let n = (tab.scroll_px / ch).trunc() as i32;
                if n == 0 {
                    return;
                }
                tab.scroll_px -= n as f32 * ch;
                if reporting {
                    let (col, line, _) = g.cell_at(e.position);
                    let b = if n > 0 { keys::MouseButton::WheelUp } else { keys::MouseButton::WheelDown };
                    for _ in 0..n.unsigned_abs().min(10) {
                        if let Some(bytes) = keys::mouse_report(b, true, false, col, line, &e.modifiers, mode) {
                            tab.write(bytes);
                        }
                    }
                } else if mode.contains(TermMode::ALT_SCREEN) {
                    if tab.state == State::Live {
                        let app = mode.contains(TermMode::APP_CURSOR);
                        let seq: &[u8] = match (n > 0, app) {
                            (true, true) => b"\x1bOA",
                            (true, false) => b"\x1b[A",
                            (false, true) => b"\x1bOB",
                            (false, false) => b"\x1b[B",
                        };
                        tab.write(seq.repeat(n.unsigned_abs().min(20) as usize));
                    }
                } else {
                    tab.term.lock().scroll_display(Scroll::Delta(n));
                    cx.notify();
                }
            }
        }
    }

    // ---- rendering ---------------------------------------------------------

    fn render_strip(&self, t: &Theme, font: f32, cx: &mut Context<Self>) -> impl IntoElement {
        let active_id = self.tabs.get(self.active).map(|t| t.id);
        let at_cap = self.tabs.len() >= MAX_TABS;
        let mut strip = h_flex().id("term-tabs").flex_1().min_w_0().gap(px(2.)).items_center().overflow_x_scroll();
        for (i, tab) in self.tabs.iter().enumerate() {
            let id = tab.id;
            let active = Some(id) == active_id;
            let right = self.split == Some(id);
            let live = tab.state == State::Live;
            let (hover, ctrl_hover) = (t.hover, t.control_hover);
            strip = strip.child(
                h_flex()
                    .id(("term-tab", id))
                    .flex_none()
                    .h(px(26.))
                    .max_w(px(220.))
                    .pl(px(10.))
                    .pr(px(4.))
                    .gap(px(6.))
                    .items_center()
                    .rounded(px(6.))
                    .cursor_pointer()
                    .text_size(px(12.))
                    .when(active, |d| d.bg(t.control).text_color(t.foreground).font_weight(FontWeight::MEDIUM))
                    .when(!active, |d| d.text_color(t.muted).hover(move |s| s.bg(hover)))
                    .when(right, |d| d.border_1().border_color(t.border))
                    .child(ui::dot(if live { t.success } else { t.dim }, 6.))
                    .child(div().min_w_0().truncate().child(tab.name()))
                    .child(
                        div()
                            .id(("term-tab-close", id))
                            .size(px(18.))
                            .flex_none()
                            .rounded(px(4.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .hover(move |s| s.bg(ctrl_hover))
                            .tooltip(|_, cx| cx.new(|_| ui::Tip("Close (⌘W)".into())).into())
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(move |v, _, _, cx| {
                                cx.stop_propagation();
                                v.request_close(id, cx);
                            }))
                            .child(ui::icon("x", 12., t.dim)),
                    )
                    .on_click(cx.listener(move |v, e: &ClickEvent, window, cx| {
                        if e.click_count() >= 2 {
                            v.rename(id, window, cx);
                        } else {
                            v.select_tab(i, cx);
                        }
                    })),
            );
        }
        let new_hover = t.hover;
        strip = strip.child(
            h_flex()
                .id("term-new")
                .flex_none()
                .h(px(26.))
                .px(px(8.))
                .gap(px(5.))
                .items_center()
                .rounded(px(6.))
                .text_size(px(12.))
                .text_color(t.muted)
                .when(at_cap, |d| d.opacity(0.5))
                .when(!at_cap, |d| d.cursor_pointer().hover(move |s| s.bg(new_hover)))
                .tooltip(move |_, cx| cx.new(|_| ui::Tip(if at_cap { format!("Terminal limit reached ({MAX_TABS})").into() } else { "New tab (⌘T)".into() })).into())
                .on_click(cx.listener(|v, _, _, cx| {
                    v.add_tab(cx);
                }))
                .child(ui::icon("plus", 13., t.muted))
                .child("New tab"),
        );

        let active = self.last_focused.filter(|id| self.index_of(*id).is_some() && (Some(*id) == active_id || self.split == Some(*id))).or(active_id).unwrap_or(0);
        let has_tab = active_id.is_some();
        let split_on = self.split.is_some();
        let info = "Terminal: a shell on this server over the existing connection. Use it like your local terminal. Each tab is its own shell.";
        let toolbar = h_flex()
            .flex_none()
            .gap(px(2.))
            .items_center()
            .child(ui::icon_button(t, "term-font-dn", "minus", "Smaller text (⌘−)", cx.listener(|v, _, _, cx| v.bump_font(-1., cx))))
            .child(
                div()
                    .id("term-font-size")
                    .min_w(px(30.))
                    .text_center()
                    .text_size(px(11.))
                    .font_family(MONO)
                    .text_color(t.dim)
                    .cursor_pointer()
                    .tooltip(|_, cx| cx.new(|_| ui::Tip("Reset size (⌘0)".into())).into())
                    .on_click(cx.listener(|v, _, _, cx| v.bump_font(0., cx)))
                    .child(format!("{}", font as i32)),
            )
            .child(ui::icon_button(t, "term-font-up", "plus", "Larger text (⌘+)", cx.listener(|v, _, _, cx| v.bump_font(1., cx))))
            .child(div().w(px(1.)).h(px(16.)).mx(px(4.)).bg(t.subtle_border))
            .when(has_tab, |d| {
                d.child(ui::icon_button(t, "term-clear", "eraser", "Clear (⌘K)", cx.listener(move |v, _, _, cx| v.clear(active, cx))))
                    .child(ui::icon_button(t, "term-copy-all", "copy", "Copy all output", cx.listener(move |v, _, _, cx| v.copy_all(active, cx))))
                    .child(ui::icon_button(
                        t,
                        "term-split",
                        if split_on { "square" } else { "columns-2" },
                        if split_on { "Close split (⌘D)" } else { "Split terminal side by side (⌘D)" },
                        cx.listener(|v, _, _, cx| v.toggle_split(cx)),
                    ))
            })
            .child(div().id("term-info").size(px(26.)).flex().items_center().justify_center().tooltip(move |_, cx| cx.new(|_| ui::Tip(info.into())).into()).child(ui::icon("info", 14., t.dim)));

        h_flex().h(px(34.)).flex_none().pl(px(8.)).pr(px(6.)).gap(px(8.)).items_center().border_b_1().border_color(t.subtle_border).child(strip).child(toolbar)
    }

    fn render_pane(&self, idx: usize, t: &Theme, font: f32, focused_id: Option<u64>, cx: &mut Context<Self>) -> AnyElement {
        let tab = &self.tabs[idx];
        let id = tab.id;
        let focused = focused_id == Some(id);
        let weak = cx.entity().downgrade();
        let on_mouse: element::MouseHandler = Rc::new(move |input, window, cx| {
            let _ = weak.update(cx, |v, cx| v.on_mouse(id, input, window, cx));
        });
        let el = TerminalElement {
            term: tab.term.clone(),
            sender: tab.sender.clone(),
            geom: tab.geom.clone(),
            font_size: px(font),
            palette: Palette::from_theme(t),
            focused,
            cursor_on: self.blink_on || !crate::model::settings(cx).terminal_cursor_blink,
            padding: px(PADDING),
            on_mouse,
            input: (tab.state == State::Live).then(|| {
                let (view, focus) = (cx.entity(), tab.focus.clone());
                Box::new(move |bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App| {
                    window.handle_input(&focus, input::TermInput::new(bounds, view), cx);
                }) as Box<dyn FnOnce(Bounds<Pixels>, &mut Window, &mut App)>
            }),
            marked: Some(tab.marked.clone()),
            on_layout: (tab.state == State::Pending).then(|| {
                let weak = cx.entity().downgrade();
                Rc::new(move |cx: &mut App| {
                    let weak = weak.clone();
                    cx.defer(move |cx| {
                        let _ = weak.update(cx, |_, cx| cx.notify());
                    });
                }) as Rc<dyn Fn(&mut App)>
            }),
        };
        let ended = match &tab.state {
            State::Ended(msg) => Some(msg.clone()),
            _ => None,
        };
        let session_alive = ended.is_none() || self.ctx.session.is_alive();
        div()
            .id(("term-pane", id))
            .size_full()
            .min_w_0()
            .min_h_0()
            .relative()
            .bg(t.background)
            .track_focus(&tab.focus)
            .key_context("Terminal")
            .on_key_down(cx.listener(move |v, e: &KeyDownEvent, window, cx| v.key_down(id, e, window, cx)))
            .on_action(cx.listener(move |v, _: &gpui_base::input::Copy, _, cx| {
                v.copy_selection(id, cx);
            }))
            .on_action(cx.listener(move |v, _: &gpui_base::input::Paste, _, cx| v.paste(id, cx)))
            .on_action(cx.listener(move |v, _: &gpui_base::input::SelectAll, _, cx| v.select_all(id, cx)))
            .child(el)
            .when_some(ended, |d, msg| {
                let (title, body, label) = if session_alive {
                    ("Session ended", msg, "Reconnect")
                } else {
                    ("Disconnected", "The connection to this server dropped. Reconnect to open a new shell.".to_owned(), "Reconnect")
                };
                d.child(
                    div()
                        .id(("term-ended", id))
                        .absolute()
                        .inset_0()
                        .occlude()
                        .bg(alpha(t.background, 0.78))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            v_flex()
                                .items_center()
                                .gap(px(10.))
                                .px(px(22.))
                                .py(px(18.))
                                .rounded(px(10.))
                                .bg(t.card)
                                .border_1()
                                .border_color(t.subtle_border)
                                .shadow_md()
                                .child(ui::icon(if session_alive { "square-terminal" } else { "wifi-off" }, 22., t.dim))
                                .child(div().text_size(px(13.5)).font_weight(FontWeight::SEMIBOLD).text_color(t.foreground).child(title))
                                .child(div().max_w(px(360.)).text_center().text_size(px(12.)).text_color(t.muted).child(body))
                                .child(
                                    h_flex()
                                        .gap(px(8.))
                                        .pt(px(4.))
                                        .child(ui::primary(("term-reconnect", id), label).icon("refresh-cw").on_click(cx.listener(move |v, _, window, cx| v.reconnect(id, window, cx))).render(t))
                                        .child(ui::button(("term-close-ended", id), "Close tab").on_click(cx.listener(move |v, _, _, cx| v.close_tab(id, cx))).render(t)),
                                ),
                        ),
                )
            })
            .into_any_element()
    }
}

impl Render for TerminalSection {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        let settings = crate::model::settings(cx);
        let font = self.font_size(cx);

        // Tabs waiting for a size start as soon as their pane has been laid out.
        for i in 0..self.tabs.len() {
            if self.tabs[i].state == State::Pending && self.tabs[i].geom.get().is_some() {
                self.spawn(i, false, cx);
            }
            let tab = &mut self.tabs[i];
            if tab.scrollback != settings.terminal_scrollback {
                tab.scrollback = settings.terminal_scrollback;
                tab.term.lock().set_options(pty::config(settings.terminal_scrollback));
            }
        }
        if self.active >= self.tabs.len() {
            self.active = self.tabs.len().saturating_sub(1);
        }
        if let Some(h) = self.focus_next.take() {
            window.focus(&h, cx);
            self.pending_focus = false;
        } else if self.pending_focus {
            if let Some(tab) = self.tabs.get(self.active) {
                window.focus(&tab.focus, cx);
                self.last_focused = Some(tab.id);
            }
            self.pending_focus = false;
        }
        let focused_id = self.tabs.iter().find(|tab| tab.focus.is_focused(window)).map(|tab| tab.id);
        if focused_id.is_some() {
            self.last_focused = focused_id;
        }
        self.blink_wanted = focused_id.is_some() && settings.terminal_cursor_blink;

        let body: AnyElement = if self.tabs.is_empty() {
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .child(ui::empty_state(
                    &t,
                    "square-terminal",
                    "No terminals open",
                    "Open a shell on this server. It uses the existing connection, so there is no new login.",
                    vec![ui::primary("term-empty-new", "New terminal").icon("plus").on_click(cx.listener(|v, _, _, cx| {
                        v.add_tab(cx);
                    }))
                    .render(&t)
                    .into_any_element()],
                ))
                .into_any_element()
        } else {
            let left = self.render_pane(self.active, &t, font, focused_id, cx);
            let right = self.split.and_then(|id| self.index_of(id)).filter(|&i| i != self.active);
            match right {
                Some(r) => h_flex()
                    .size_full()
                    .child(div().flex_1().min_w_0().h_full().child(left))
                    .child(div().w(px(1.)).h_full().bg(t.subtle_border))
                    .child(div().flex_1().min_w_0().h_full().child(self.render_pane(r, &t, font, focused_id, cx)))
                    .into_any_element(),
                None => left,
            }
        };

        v_flex()
            .size_full()
            .bg(t.background)
            .child(self.render_strip(&t, font, cx))
            .child(div().flex_1().min_h_0().child(body))
    }
}
