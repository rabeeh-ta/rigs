//! Files: the viewer/editor modal and the permissions dialog.

use super::FilesView;
use super::model::{self, FileKind};
use crate::overlay;
use crate::ssh::sh_quote;
use crate::theme::{MONO, alpha};
use crate::ui::{self, Tone};
use base64::Engine as _;
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_base::input::{Editor, EditorState, InputEvent, InputState, RopeExt as _};
use gpui_base::{InputBase, h_flex, v_flex};
use std::sync::Arc;

/// Text files above this open as "download instead".
pub const EDIT_LIMIT: u64 = 2 * 1024 * 1024;
const IMAGE_LIMIT: u64 = 8 * 1024 * 1024;

enum Phase {
    Loading,
    Text,
    Image(Arc<Image>),
    /// Binary or not UTF-8; holds the raw bytes for "Open as text anyway".
    Binary(Vec<u8>),
    Info(String),
    Error(String),
}

pub struct EditorDialog {
    session: Arc<crate::ssh::Session>,
    files: WeakEntity<FilesView>,
    path: String,
    name: String,
    size: u64,
    kind: FileKind,
    phase: Phase,
    editor: Option<Entity<EditorState>>,
    pending_text: Option<String>,
    original: String,
    dirty: bool,
    saving: bool,
    confirm_close: bool,
    /// The login user can't write it directly; saves go through sudo.
    needs_sudo: bool,
    elevated_read: bool,
    /// Opened from the read-only root view: no editing, no saving.
    read_only: bool,
    _sub: Option<Subscription>,
}

impl EditorDialog {
    pub fn new(session: Arc<crate::ssh::Session>, files: WeakEntity<FilesView>, path: String, size: u64, read_only: bool, cx: &mut Context<Self>) -> Self {
        let name = model::basename(&path);
        let kind = model::kind_of_name(&name);
        let mut d = EditorDialog {
            session,
            files,
            path,
            name,
            size,
            kind,
            phase: Phase::Loading,
            editor: None,
            pending_text: None,
            original: String::new(),
            dirty: false,
            saving: false,
            confirm_close: false,
            needs_sudo: false,
            elevated_read: false,
            read_only,
            _sub: None,
        };
        d.load(cx);
        d
    }

    fn read_script(&self) -> String {
        let limit = if self.kind == FileKind::Image { IMAGE_LIMIT } else { EDIT_LIMIT };
        format!(
            "f={}; if [ ! -e \"$f\" ]; then echo __RIGS_ERR__missing; exit 0; fi; if [ ! -r \"$f\" ]; then echo __RIGS_ERR__denied; exit 0; fi; s=$(stat -Lc %s -- \"$f\" 2>/dev/null || wc -c < \"$f\"); if [ \"${{s:-0}}\" -gt {limit} ]; then echo \"__RIGS_BIG__$s\"; exit 0; fi; if [ -w \"$f\" ]; then echo __RIGS_W__1; else echo __RIGS_W__0; fi; echo __RIGS_B64__; base64 < \"$f\" | tr -d '\\n'; echo",
            sh_quote(&self.path)
        )
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        self.editor = None;
        self._sub = None;
        self.dirty = false;
        self.confirm_close = false;
        if self.kind == FileKind::Media {
            self.phase = Phase::Info("This is a media file. Download it to play it.".into());
            return;
        }
        if self.kind == FileKind::Image && self.size > IMAGE_LIMIT {
            self.phase = Phase::Info(format!("This image is {}, too large to preview here.", ui::bytes(self.size as f64)));
            return;
        }
        if self.kind != FileKind::Image && self.size > EDIT_LIMIT {
            self.phase = Phase::Info(format!("This file is {}. Files over 2 MB can't be edited here; download it instead.", ui::bytes(self.size as f64)));
            return;
        }
        self.phase = Phase::Loading;
        let script = self.read_script();
        crate::remote::exec(cx, &self.session, script.clone(), move |d: &mut Self, out, cx| match out {
            Ok(o) if o.stdout.contains("__RIGS_ERR__denied") && d.session.server.user != "root" => {
                // Read it as root; the login user can't write it either.
                let s = d.session.clone();
                super::sudo_exec(cx, &s, script, |d: &mut Self, out, cx| {
                    d.elevated_read = true;
                    d.loaded(out, cx);
                    let me = cx.entity();
                    overlay::open_modal(cx, me.into());
                });
            }
            other => d.loaded(other, cx),
        })
        .detach();
    }

    fn loaded(&mut self, out: anyhow::Result<crate::ssh::Output>, cx: &mut Context<Self>) {
        let o = match out {
            Ok(o) => o,
            Err(e) => {
                self.phase = Phase::Error(format!("{e:#}"));
                return;
            }
        };
        if o.stdout.contains("__RIGS_ERR__missing") {
            self.phase = Phase::Error("This file no longer exists. It may have been moved or deleted.".into());
            return;
        }
        if o.stdout.contains("__RIGS_ERR__denied") {
            self.phase = Phase::Error(format!("{} can't read this file, and sudo didn't allow it either.", self.session.server.user));
            return;
        }
        if let Some(big) = o.stdout.lines().find_map(|l| l.trim().strip_prefix("__RIGS_BIG__")) {
            self.size = big.trim().parse().unwrap_or(self.size);
            self.phase = Phase::Info(format!("This file is {}, too large to open here. Download it instead.", ui::bytes(self.size as f64)));
            return;
        }
        let Some(i) = o.stdout.find("__RIGS_B64__") else {
            self.phase = Phase::Error(if o.stderr.trim().is_empty() { "The server returned nothing for this file.".into() } else { o.stderr.trim().to_owned() });
            return;
        };
        self.needs_sudo = self.elevated_read || o.stdout.contains("__RIGS_W__0");
        let b64: String = o.stdout[i + "__RIGS_B64__".len()..].chars().filter(|c| !c.is_whitespace()).collect();
        let bytes = match base64::engine::general_purpose::STANDARD.decode(b64.as_bytes()) {
            Ok(b) => b,
            Err(e) => {
                self.phase = Phase::Error(format!("Couldn't decode the file: {e}"));
                return;
            }
        };
        self.size = bytes.len() as u64;
        if self.kind == FileKind::Image {
            if let Some(fmt) = image_format(&self.name) {
                self.phase = Phase::Image(Arc::new(Image::from_bytes(fmt, bytes)));
                return;
            }
        }
        if bytes.iter().take(8192).any(|b| *b == 0) {
            self.phase = Phase::Binary(bytes);
            return;
        }
        match String::from_utf8(bytes) {
            Ok(text) => self.show_text(text),
            Err(e) => self.phase = Phase::Binary(e.into_bytes()),
        }
        cx.notify();
    }

    fn show_text(&mut self, text: String) {
        self.original = text.clone();
        self.pending_text = Some(text);
        self.editor = None;
        self.phase = Phase::Text;
    }

    /// Builds the editor state on first render (it needs the window).
    fn ensure_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(text) = self.pending_text.take() else { return };
        let t = ui::t(cx);
        let read_only = self.read_only;
        let state = cx.new(|cx| {
            let mut s = EditorState::new(window, cx).line_number(true).soft_wrap(false).default_value(text);
            s.set_editor_style(ui::editor_style(&t));
            s.set_readonly(read_only, cx);
            s
        });
        let focus = state.clone();
        cx.defer_in(window, move |_, window, cx| focus.update(cx, |s, cx| s.focus(window, cx)));
        self._sub = Some(cx.subscribe_in(&state, window, |d: &mut Self, state, ev: &InputEvent, _, cx| {
            if let InputEvent::Change = ev {
                let now = state.read(cx).value();
                let dirty = now.as_ref() != d.original.as_str();
                if dirty != d.dirty {
                    d.dirty = dirty;
                    cx.notify();
                }
            }
        }));
        self.editor = Some(state);
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = &self.editor else { return };
        if self.read_only || self.saving || !self.dirty {
            return;
        }
        let text = editor.read(cx).value().to_string();
        self.saving = true;
        cx.notify();
        if self.needs_sudo {
            self.save_with_sudo(text, cx);
            return;
        }
        let s = self.session.clone();
        let script = format!("cat > {}", sh_quote(&self.path));
        let body = text.clone();
        crate::remote::run(cx, move || s.exec_with_stdin(&script, Some(body.as_bytes()), None), move |d: &mut Self, out, cx| match out {
            Ok(o) if o.ok() => d.saved(text, cx),
            Ok(o) if model::is_denied(&o.stderr) && d.session.server.user != "root" => d.save_with_sudo(text, cx),
            Ok(o) => {
                d.saving = false;
                overlay::err(cx, model::friendly_error(&o.stderr, "save", &d.name));
            }
            Err(e) => {
                d.saving = false;
                overlay::err(cx, format!("Couldn't save {}: {e:#}", d.name));
            }
        })
        .detach();
    }

    /// Stages the text in a temp file as the login user, then copies it over
    /// the target as root (`cat tmp > file` keeps the file's owner and mode).
    fn save_with_sudo(&mut self, text: String, cx: &mut Context<Self>) {
        if self.read_only {
            self.saving = false;
            return;
        }
        let s = self.session.clone();
        let stage = "t=$(mktemp /tmp/.rigs-edit.XXXXXX) || exit 1; cat > \"$t\" || { rm -f \"$t\"; exit 1; }; printf '__TMP__%s\\n' \"$t\"".to_owned();
        let body = text.clone();
        crate::remote::run(cx, move || s.exec_with_stdin(&stage, Some(body.as_bytes()), None), move |d: &mut Self, out, cx| {
            let tmp = match &out {
                Ok(o) => o.stdout.lines().find_map(|l| l.trim().strip_prefix("__TMP__").map(str::to_owned)),
                Err(_) => None,
            };
            let Some(tmp) = tmp else {
                d.saving = false;
                let why = match out {
                    Ok(o) => o.stderr.trim().to_owned(),
                    Err(e) => format!("{e:#}"),
                };
                overlay::err(cx, format!("Couldn't save {}: {why}", d.name));
                return;
            };
            let script = format!("cat -- {t} > {p}; rc=$?; rm -f -- {t}; exit $rc", t = sh_quote(&tmp), p = sh_quote(&d.path));
            let s = d.session.clone();
            super::sudo_exec(cx, &s, script, move |d: &mut Self, out, cx| {
                match out {
                    Ok(o) if o.ok() => d.saved(text, cx),
                    Ok(o) => {
                        d.saving = false;
                        overlay::err(cx, model::friendly_error(&o.stderr, "save", &d.name));
                    }
                    Err(e) => {
                        d.saving = false;
                        overlay::err(cx, format!("Couldn't save {}: {e:#}", d.name));
                    }
                }
                // The sudo password prompt may have replaced this modal.
                let me = cx.entity();
                overlay::open_modal(cx, me.into());
            });
        })
        .detach();
    }

    fn saved(&mut self, text: String, cx: &mut Context<Self>) {
        self.saving = false;
        self.original = text;
        self.dirty = false;
        self.size = self.original.len() as u64;
        overlay::ok(cx, format!("Saved {}", self.name));
        let _ = self.files.update(cx, |v, cx| v.reload(cx));
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        if self.dirty {
            self.confirm_close = true;
            cx.notify();
        } else {
            overlay::close_modal(cx);
        }
    }

    fn download(&mut self, cx: &mut Context<Self>) {
        let path = self.path.clone();
        let _ = self.files.update(cx, |v, cx| v.download_paths(vec![(path, false)], cx));
    }
}

fn image_format(name: &str) -> Option<ImageFormat> {
    Some(match model::ext(name).as_str() {
        "png" => ImageFormat::Png,
        "jpg" | "jpeg" => ImageFormat::Jpeg,
        "gif" => ImageFormat::Gif,
        "webp" => ImageFormat::Webp,
        "svg" => ImageFormat::Svg,
        "bmp" => ImageFormat::Bmp,
        "ico" => ImageFormat::Ico,
        "tif" | "tiff" => ImageFormat::Tiff,
        _ => return None,
    })
}

impl Render for EditorDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if matches!(self.phase, Phase::Text) {
            self.ensure_editor(window, cx);
        }
        let t = ui::t(cx);
        let vp = window.viewport_size();
        let (w, h) = ((vp.width - px(80.)).min(px(1040.)).max(px(480.)), (vp.height - px(80.)).min(px(760.)).max(px(360.)));
        let is_text = matches!(self.phase, Phase::Text) && self.editor.is_some();
        let lines = self.editor.as_ref().map(|e| e.read(cx).text().lines_len()).unwrap_or(0);
        let verb = match (&self.phase, self.needs_sudo) {
            (Phase::Text, _) if self.read_only => "Viewing",
            (Phase::Text, _) => "Editing",
            (Phase::Image(_), _) => "Viewing",
            (Phase::Binary(_), _) => "Binary file",
            _ => "File",
        };

        let header = h_flex()
            .px(px(16.))
            .py(px(10.))
            .gap(px(10.))
            .items_center()
            .border_b_1()
            .border_color(t.subtle_border)
            .child(div().size(px(28.)).rounded(px(7.)).bg(t.control).flex().items_center().justify_center().child(ui::icon(model::kind_icon(self.kind), 14., t.muted)))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(
                        h_flex()
                            .gap(px(6.))
                            .items_center()
                            .child(div().text_size(px(11.)).text_color(t.dim).child(verb))
                            .child(div().text_size(px(13.5)).font_weight(FontWeight::SEMIBOLD).text_color(t.foreground).truncate().child(self.name.clone()))
                            .when(self.dirty, |d| d.child(ui::dot(t.working, 7.))),
                    )
                    .child(div().text_size(px(11.5)).font_family(MONO).text_color(t.dim).truncate().child(self.path.clone())),
            )
            .when(self.read_only, |d| d.child(ui::pill(&t, "Read-only", Tone::Accent)))
            .when(is_text && self.needs_sudo && !self.read_only, |d| d.child(ui::pill(&t, "Saves with sudo", Tone::Warn)))
            .child(ui::button("ed-download", "Download").icon("download").small().on_click(cx.listener(|d, _, _, cx| d.download(cx))).render(&t))
            .when(!self.dirty, |d| d.child(ui::icon_button(&t, "ed-reload", "refresh-cw", "Reload from the server", cx.listener(|d, _, _, cx| d.load(cx)))))
            .child(ui::icon_button(&t, "ed-close", "x", "Close", cx.listener(|d, _, _, cx| d.close(cx))));

        let center = |el: AnyElement| div().size_full().flex().items_center().justify_center().child(el).into_any_element();
        let download_btn = |id: &'static str| ui::primary(id, "Download").icon("download").on_click(cx.listener(|d, _, _, cx| d.download(cx))).render(&t).into_any_element();
        let body: AnyElement = match &self.phase {
            Phase::Loading => center(h_flex().gap(px(8.)).items_center().child(ui::spinner("ed-load", 16., t.muted)).child(div().text_size(px(12.5)).text_color(t.muted).child("Opening…")).into_any_element()),
            Phase::Text => match &self.editor {
                Some(state) => {
                    let s = state.clone();
                    InputBase::new("ed-input")
                        .size_full()
                        .px(px(6.))
                        .py(px(6.))
                        .bg(t.rail)
                        .font_family(MONO)
                        .text_size(px(12.5))
                        .line_height(px(19.))
                        .overflow_hidden()
                        .on_mouse_down(MouseButton::Left, move |_, window, cx| s.update(cx, |s, cx| s.focus(window, cx)))
                        .child(div().size_full().child(Editor::new(state)))
                        .into_any_element()
                }
                None => center(ui::spinner("ed-init", 16., t.muted).into_any_element()),
            },
            Phase::Image(image) => div()
                .size_full()
                .p(px(16.))
                .bg(t.rail)
                .flex()
                .items_center()
                .justify_center()
                .child(img(image.clone()).max_w_full().max_h_full().object_fit(ObjectFit::Contain).with_fallback({
                    let c = t.muted;
                    move || div().text_size(px(12.5)).text_color(c).child("This image couldn't be decoded.").into_any_element()
                }))
                .into_any_element(),
            Phase::Binary(bytes) => {
                let lossy_ok = std::str::from_utf8(bytes).is_err() && !bytes.iter().take(8192).any(|b| *b == 0);
                let mut actions = vec![download_btn("bin-dl")];
                actions.push(
                    ui::button("bin-text", "Open as text anyway")
                        .on_click(cx.listener(|d, _, _, cx| {
                            if let Phase::Binary(b) = std::mem::replace(&mut d.phase, Phase::Loading) {
                                d.show_text(String::from_utf8_lossy(&b).into_owned());
                                cx.notify();
                            }
                        }))
                        .render(&t)
                        .into_any_element(),
                );
                center(
                    ui::empty_state(
                        &t,
                        "file",
                        "Preview not available",
                        if lossy_ok {
                            format!("{} · {}. This file isn't valid UTF-8 text. Opening it as text replaces the unreadable bytes, so saving would change them.", model::kind_label_name(&self.name), ui::bytes(self.size as f64))
                        } else {
                            format!("{} · {}. This file is binary, so it can't be shown here. Download it to open it locally.", model::kind_label_name(&self.name), ui::bytes(self.size as f64))
                        },
                        actions,
                    )
                    .into_any_element(),
                )
            }
            Phase::Info(msg) => center(ui::empty_state(&t, model::kind_icon(self.kind), self.name.clone(), msg.clone(), vec![download_btn("info-dl")]).into_any_element()),
            Phase::Error(msg) => center(
                ui::empty_state(
                    &t,
                    "triangle-alert",
                    format!("Couldn't open {}", self.name),
                    msg.clone(),
                    vec![ui::button("ed-retry", "Try again").icon("refresh-cw").on_click(cx.listener(|d, _, _, cx| d.load(cx))).render(&t).into_any_element()],
                )
                .into_any_element(),
            ),
        };

        let footer = h_flex()
            .px(px(16.))
            .py(px(10.))
            .gap(px(8.))
            .items_center()
            .border_t_1()
            .border_color(t.subtle_border)
            .bg(t.card)
            .when(self.confirm_close, |d| {
                d.child(ui::icon("triangle-alert", 14., t.warn))
                    .child(div().flex_1().text_size(px(12.5)).text_color(t.foreground).child(format!("Discard your unsaved changes to {}?", self.name)))
                    .child(
                        ui::button("ed-keep", "Keep editing")
                            .on_click(cx.listener(|d, _, _, cx| {
                                d.confirm_close = false;
                                cx.notify();
                            }))
                            .render(&t),
                    )
                    .child(
                        ui::button("ed-discard", "Discard")
                            .kind(ui::Kind::Confirm)
                            .on_click(cx.listener(|d, _, _, cx| {
                                d.dirty = false;
                                d.confirm_close = false;
                                overlay::close_modal(cx);
                            }))
                            .render(&t),
                    )
            })
            .when(!self.confirm_close, |d| {
                d.child(
                    div()
                        .flex_1()
                        .text_size(px(11.5))
                        .text_color(t.dim)
                        .child(if is_text && self.read_only {
                            format!("{} lines · {} · read-only", lines, ui::bytes(self.size as f64))
                        } else if is_text {
                            format!("{} lines · {} · ⌘S to save", lines, ui::bytes(self.size as f64))
                        } else {
                            ui::bytes(self.size as f64)
                        }),
                )
                .child(ui::button("ed-cancel", "Close").on_click(cx.listener(|d, _, _, cx| d.close(cx))).render(&t))
                .when(is_text && !self.read_only, |d| {
                    d.child(ui::primary("ed-save", "Save").icon("save").loading(self.saving).disabled(!self.dirty).on_click(cx.listener(|d, _, _, cx| d.save(cx))).render(&t))
                })
            });

        v_flex()
            .id("fm-editor")
            .w(w)
            .h(h)
            .rounded(px(12.))
            .bg(t.popover)
            .border_1()
            .border_color(t.border)
            .shadow_lg()
            .overflow_hidden()
            .on_key_down(cx.listener(|d, ev: &KeyDownEvent, _, cx| {
                let k = &ev.keystroke;
                if k.key == "s" && k.modifiers.platform {
                    d.save(cx);
                    cx.stop_propagation();
                } else if k.key == "escape" && !k.modifiers.modified() {
                    d.close(cx);
                    cx.stop_propagation();
                }
            }))
            .child(header)
            .child(div().flex_1().min_h_0().child(body))
            .child(footer)
    }
}

// ---- Permissions ----

pub struct PermsDialog {
    files: WeakEntity<FilesView>,
    path: String,
    name: String,
    is_dir: bool,
    original: u32,
    mode: u32,
    owner: String,
    group: String,
    recursive: bool,
    octal: Entity<InputState>,
    octal_bad: bool,
    _sub: Subscription,
}

impl PermsDialog {
    pub fn new(files: WeakEntity<FilesView>, e: &model::Entry, path: String, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mode = e.mode & 0o7777;
        let octal = ui::input(window, cx, "755", &fmt_mode(mode));
        let sub = cx.subscribe_in(&octal, window, |d: &mut Self, s, ev: &InputEvent, _, cx| match ev {
            InputEvent::Change => {
                let v = ui::value(s, cx);
                match parse_mode(&v) {
                    Some(m) => {
                        d.mode = m;
                        d.octal_bad = false;
                    }
                    None => d.octal_bad = true,
                }
                cx.notify();
            }
            InputEvent::PressEnter { .. } => d.apply(cx),
            _ => {}
        });
        PermsDialog { files, path, name: e.name.clone(), is_dir: e.is_dir, original: mode, mode, owner: e.owner.clone(), group: e.group.clone(), recursive: false, octal, octal_bad: false, _sub: sub }
    }

    fn set_mode(&mut self, m: u32, window: &mut Window, cx: &mut Context<Self>) {
        self.mode = m & 0o7777;
        self.octal_bad = false;
        let text = fmt_mode(self.mode);
        self.octal.update(cx, |s, cx| s.set_value(text, window, cx));
        cx.notify();
    }

    fn apply(&mut self, cx: &mut Context<Self>) {
        if self.octal_bad || (self.mode == self.original && !self.recursive) {
            return;
        }
        let (path, mode, rec, is_dir) = (self.path.clone(), self.mode, self.recursive, self.is_dir);
        overlay::close_modal(cx);
        let _ = self.files.update(cx, |v, cx| v.apply_chmod(path, mode, rec && is_dir, cx));
    }

    fn warnings(&self) -> Vec<(Tone, String)> {
        let m = self.mode;
        let mut w = vec![];
        if self.is_dir && m & 0o100 == 0 {
            w.push((Tone::Danger, format!("The owner ({}) will be locked out: without execute (x) a folder can't be opened.", self.owner)));
        } else if m & 0o400 == 0 {
            w.push((Tone::Danger, format!("The owner ({}) won't be able to read {}.", self.owner, if self.is_dir { "this folder's list" } else { "this file" })));
        }
        if m & 0o002 != 0 {
            w.push((Tone::Danger, "Every account on the server can change this. That's rarely what you want.".into()));
        }
        if (m & 0o007) & !((m >> 3) & 0o007) != 0 {
            w.push((Tone::Warn, "Others get more than the group, which is unusual.".into()));
        }
        if self.is_dir && ((m & 0o040 != 0 && m & 0o010 == 0) || (m & 0o004 != 0 && m & 0o001 == 0)) {
            w.push((Tone::Warn, "Read without execute on a folder lists its names but doesn't let anyone open it.".into()));
        }
        for (r, wbit, who) in [(0o400, 0o200, "the owner"), (0o040, 0o020, "the group"), (0o004, 0o002, "others")] {
            if m & wbit != 0 && m & r == 0 {
                w.push((Tone::Warn, format!("Write without read for {who} is almost always a mistake.")));
            }
        }
        if m & 0o6000 != 0 {
            w.push((Tone::Warn, "Set-user/group-ID is on. Programs run with the owner's or group's rights.".into()));
        }
        w
    }
}

fn fmt_mode(m: u32) -> String {
    if m & 0o7000 != 0 { format!("{:04o}", m) } else { format!("{:03o}", m) }
}

fn parse_mode(s: &str) -> Option<u32> {
    let s = s.trim();
    if !(3..=4).contains(&s.len()) || !s.chars().all(|c| ('0'..='7').contains(&c)) {
        return None;
    }
    u32::from_str_radix(s, 8).ok()
}

impl Render for PermsDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ui::t(cx);
        let m = self.mode;
        let check = |id: SharedString, on: bool, bit: u32, cx: &mut Context<Self>| {
            let c = if on { t.accent } else { t.dim };
            h_flex()
                .id(id)
                .w(px(78.))
                .h(px(28.))
                .justify_center()
                .items_center()
                .rounded(px(6.))
                .cursor_pointer()
                .hover({
                    let h = t.control_hover;
                    move |s| s.bg(h)
                })
                .on_click(cx.listener(move |d, _, window, cx| {
                    let m = d.mode ^ bit;
                    d.set_mode(m, window, cx);
                }))
                .child(ui::icon(if on { "square-check" } else { "square" }, 15., c))
        };
        let head = h_flex()
            .px(px(10.))
            .py(px(6.))
            .child(div().flex_1().child(ui::th(&t, "WHO")))
            .children(["READ", "WRITE", "EXECUTE"].map(|h| div().w(px(78.)).flex().justify_center().child(ui::th(&t, h))))
            .into_any_element();
        let mut rows = vec![head];
        for (i, (who, sub, shift)) in [("Owner", self.owner.clone(), 6u32), ("Group", self.group.clone(), 3), ("Everyone else", String::new(), 0)].into_iter().enumerate() {
            let (r, w, x) = (0o4 << shift, 0o2 << shift, 0o1 << shift);
            rows.push(
                h_flex()
                    .px(px(10.))
                    .py(px(4.))
                    .items_center()
                    .child(
                        v_flex()
                            .flex_1()
                            .child(div().text_size(px(12.5)).font_weight(FontWeight::MEDIUM).text_color(t.foreground).child(who))
                            .when(!sub.is_empty(), |d| d.child(div().text_size(px(11.)).text_color(t.dim).child(sub))),
                    )
                    .child(check(SharedString::from(format!("pr{i}")), m & r != 0, r, cx))
                    .child(check(SharedString::from(format!("pw{i}")), m & w != 0, w, cx))
                    .child(check(SharedString::from(format!("px{i}")), m & x != 0, x, cx))
                    .into_any_element(),
            );
        }
        let presets: &[(u32, &str)] = if self.is_dir { &[(0o755, "755"), (0o750, "750"), (0o700, "700"), (0o775, "775")] } else { &[(0o644, "644"), (0o640, "640"), (0o600, "600"), (0o755, "755")] };
        let changed = m != self.original || self.recursive;
        let body = v_flex()
            .gap(px(12.))
            .child(div().text_size(px(12.5)).line_height(px(18.)).text_color(t.muted).child(format!("Choose who can read, change or run {}.", self.name)))
            .child(ui::card(&t, rows))
            .child(
                h_flex()
                    .gap(px(10.))
                    .items_end()
                    .child(div().w(px(110.)).child(ui::field(&t, "Octal", false, ui::mono_field(&t, "perm-octal", &self.octal))))
                    .child(
                        v_flex().gap(px(6.)).child(div().text_size(px(12.)).font_weight(FontWeight::MEDIUM).text_color(t.foreground).child("Presets")).child(h_flex().gap(px(6.)).children(presets.iter().map(|(p, label)| {
                            let p = *p;
                            ui::button(SharedString::from(format!("preset-{label}")), *label)
                                .small()
                                .kind(if m == p { ui::Kind::Primary } else { ui::Kind::Secondary })
                                .on_click(cx.listener(move |d, _, window, cx| d.set_mode(p, window, cx)))
                                .render(&t)
                        }))),
                    )
                    .child(div().flex_1())
                    .child(div().pb(px(6.)).font_family(MONO).text_size(px(12.)).text_color(t.muted).child(model::perm_string(if self.is_dir { 'd' } else { '-' }, m))),
            )
            .when(self.octal_bad, |d| d.child(div().text_size(px(11.5)).text_color(t.danger).child("Enter 3 or 4 octal digits, like 644 or 2775.")))
            .when(self.is_dir, |d| {
                d.child(
                    h_flex()
                        .id("perm-rec")
                        .gap(px(10.))
                        .items_start()
                        .cursor_pointer()
                        .on_click(cx.listener(|d, _, _, cx| {
                            d.recursive = !d.recursive;
                            cx.notify();
                        }))
                        .child(div().pt(px(2.)).child(ui::icon(if self.recursive { "square-check" } else { "square" }, 15., if self.recursive { t.accent } else { t.dim })))
                        .child(
                            v_flex()
                                .gap(px(2.))
                                .child(div().text_size(px(12.5)).font_weight(FontWeight::MEDIUM).text_color(t.foreground).child("Apply to everything inside"))
                                .child(div().text_size(px(11.5)).line_height(px(16.)).text_color(t.muted).child(format!(
                                    "Files inside get {}; folders inside also get execute where read is set ({}), so they stay open.",
                                    fmt_mode(m),
                                    fmt_mode(dir_mode(m))
                                ))),
                        ),
                )
            })
            .children(self.warnings().into_iter().map(|(tone, text)| {
                let c = ui::tone_color(&t, tone);
                h_flex()
                    .gap(px(8.))
                    .items_start()
                    .px(px(10.))
                    .py(px(7.))
                    .rounded(px(6.))
                    .bg(alpha(c, 0.08))
                    .child(div().pt(px(2.)).child(ui::icon("triangle-alert", 13., c)))
                    .child(div().text_size(px(12.)).line_height(px(17.)).text_color(t.foreground).child(text))
            }));
        overlay::frame(
            &t,
            "Permissions",
            480.,
            body,
            vec![
                ui::button("perm-cancel", "Cancel").on_click(|_, _, cx| overlay::close_modal(cx)).render(&t).into_any_element(),
                ui::primary("perm-apply", "Apply").disabled(!changed || self.octal_bad).on_click(cx.listener(|d, _, _, cx| d.apply(cx))).render(&t).into_any_element(),
            ],
        )
    }
}

/// `m` with execute added wherever read is set (for folders).
pub fn dir_mode(m: u32) -> u32 {
    let mut d = m;
    for (r, x) in [(0o400, 0o100), (0o040, 0o010), (0o004, 0o001)] {
        if m & r != 0 {
            d |= x;
        }
    }
    d
}
