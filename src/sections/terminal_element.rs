//! Paints an alacritty `Term` grid: per-line shaped runs pinned to cell
//! positions, background rects, selection, cursor and a scroll thumb.

use super::pty::{GridSize, SharedTerm, window_size};
use alacritty_terminal::event_loop::{EventLoopSender, Msg};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::Point as GridPoint;
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::color::Colors;
use alacritty_terminal::term::point_to_viewport;
use alacritty_terminal::vte::ansi::{Color, CursorShape, NamedColor, Rgb};
use gpui::*;
use std::cell::Cell;
use std::rc::Rc;

/// Colours the grid resolves against (from the app theme).
#[derive(Clone)]
pub struct Palette {
    pub fg: Hsla,
    pub bg: Hsla,
    pub cursor: Hsla,
    pub selection: Hsla,
    pub ansi: [Hsla; 16],
}

impl Palette {
    pub fn from_theme(t: &crate::theme::Theme) -> Palette {
        Palette { fg: t.terminal_foreground, bg: t.background, cursor: t.cursor, selection: t.selection, ansi: t.ansi }
    }
}

/// Where the grid sits on screen, for mapping the mouse to cells.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Geom {
    pub origin: Point<Pixels>,
    pub cell: Size<Pixels>,
    pub cols: u16,
    pub rows: u16,
}

impl Geom {
    /// Viewport cell under `pos` (clamped), and whether it is in the cell's right half.
    pub fn cell_at(&self, pos: Point<Pixels>) -> (usize, usize, bool) {
        let x = f32::from(pos.x - self.origin.x) / f32::from(self.cell.width).max(1.);
        let y = f32::from(pos.y - self.origin.y) / f32::from(self.cell.height).max(1.);
        let col = (x.max(0.) as usize).min(self.cols.saturating_sub(1) as usize);
        let line = (y.max(0.) as usize).min(self.rows.saturating_sub(1) as usize);
        (col, line, x.fract() > 0.5 || x >= self.cols as f32)
    }
}

pub enum MouseInput {
    Down(MouseDownEvent),
    Move(MouseMoveEvent),
    Up(MouseUpEvent),
    Scroll(ScrollEvent),
}

pub type MouseHandler = Rc<dyn Fn(MouseInput, &mut Window, &mut App)>;

pub struct TerminalElement {
    pub term: SharedTerm,
    pub sender: Option<EventLoopSender>,
    pub geom: Rc<Cell<Option<Geom>>>,
    pub font_size: Pixels,
    pub palette: Palette,
    pub focused: bool,
    /// Blink phase: false hides a focused cursor.
    pub cursor_on: bool,
    pub padding: Pixels,
    pub on_mouse: MouseHandler,
    /// Called (during prepaint) when the grid size changes, so a waiting tab can start.
    pub on_layout: Option<Rc<dyn Fn(&mut App)>>,
    /// Registers the platform text input handler for this pane (paint phase).
    pub input: Option<Box<dyn FnOnce(Bounds<Pixels>, &mut Window, &mut App)>>,
    /// In-progress IME composition, drawn at the cursor and not yet sent.
    pub marked: Option<String>,
}

pub struct Prepaint {
    hitbox: Hitbox,
    geom: Option<Geom>,
}

fn base_font() -> Font {
    Font { family: crate::theme::MONO.into(), features: FontFeatures::disable_ligatures(), fallbacks: None, weight: FontWeight::NORMAL, style: FontStyle::Normal }
}

/// Cell width and height for the terminal font at `size`.
pub fn cell_size(window: &Window, font_size: Pixels) -> Size<Pixels> {
    let ts = window.text_system();
    let id = ts.resolve_font(&base_font());
    let w = ts.advance(id, font_size, 'm').map(|s| s.width).unwrap_or(font_size * 0.6);
    let h = ts.ascent(id, font_size) + ts.descent(id, font_size).abs();
    let h = if f32::from(h) < f32::from(font_size) { font_size * 1.3 } else { h };
    size(w.max(px(1.)), px(f32::from(h).ceil().max(1.)))
}

fn rgb(c: Rgb) -> Hsla {
    Rgba { r: c.r as f32 / 255., g: c.g as f32 / 255., b: c.b as f32 / 255., a: 1. }.into()
}

/// xterm's 256-colour table above the first 16.
fn xterm256(i: u8) -> Hsla {
    if i >= 232 {
        let v = 8 + (i - 232) * 10;
        return rgb(Rgb { r: v, g: v, b: v });
    }
    let i = i - 16;
    let step = |n: u8| if n == 0 { 0 } else { 55 + n * 40 };
    rgb(Rgb { r: step(i / 36), g: step((i / 6) % 6), b: step(i % 6) })
}

fn dim(c: Hsla) -> Hsla {
    Hsla { l: c.l * 0.66, ..c }
}

pub fn resolve(c: Color, colors: &Colors, p: &Palette) -> Hsla {
    match c {
        Color::Spec(v) => rgb(v),
        Color::Indexed(i) => match colors[i as usize] {
            Some(v) => rgb(v),
            None if i < 16 => p.ansi[i as usize],
            None => xterm256(i),
        },
        Color::Named(n) => {
            if let Some(v) = colors[n as usize] {
                return rgb(v);
            }
            let i = n as usize;
            match n {
                _ if i < 16 => p.ansi[i],
                NamedColor::Foreground | NamedColor::BrightForeground => p.fg,
                NamedColor::Background => p.bg,
                NamedColor::Cursor => p.cursor,
                NamedColor::DimForeground => dim(p.fg),
                NamedColor::DimBlack => dim(p.ansi[0]),
                NamedColor::DimRed => dim(p.ansi[1]),
                NamedColor::DimGreen => dim(p.ansi[2]),
                NamedColor::DimYellow => dim(p.ansi[3]),
                NamedColor::DimBlue => dim(p.ansi[4]),
                NamedColor::DimMagenta => dim(p.ansi[5]),
                NamedColor::DimCyan => dim(p.ansi[6]),
                NamedColor::DimWhite => dim(p.ansi[7]),
                _ => p.fg,
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
struct RunStyle {
    fg: Hsla,
    bold: bool,
    italic: bool,
    underline: bool,
    curly: bool,
    strike: bool,
}

#[derive(Default)]
struct Row {
    text: String,
    runs: Vec<(RunStyle, usize)>,
    positions: Vec<(usize, Pixels)>,
    rects: Vec<(usize, usize, Hsla)>,
}

impl Row {
    fn push_rect(&mut self, col: usize, color: Hsla) {
        if let Some(last) = self.rects.last_mut() {
            if last.0 + last.1 == col && last.2 == color {
                last.1 += 1;
                return;
            }
        }
        self.rects.push((col, 1, color));
    }
}

enum CursorPaint {
    None,
    Block,
    Hollow,
    Beam,
    Underline,
}

impl Element for TerminalElement {
    type RequestLayoutState = ();
    type PrepaintState = Prepaint;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(&mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>, window: &mut Window, cx: &mut App) -> (LayoutId, ()) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = relative(1.).into();
        style.flex_grow = 1.;
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(&mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>, bounds: Bounds<Pixels>, _: &mut (), window: &mut Window, cx: &mut App) -> Prepaint {
        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
        let cell = cell_size(window, self.font_size);
        let inner_w = f32::from(bounds.size.width) - 2. * f32::from(self.padding);
        let inner_h = f32::from(bounds.size.height) - 2. * f32::from(self.padding);
        // Collapsed or hidden: keep the last size rather than shrinking to nothing.
        if inner_w < f32::from(cell.width) * 2. || inner_h < f32::from(cell.height) {
            return Prepaint { hitbox, geom: None };
        }
        let cols = ((inner_w / f32::from(cell.width)).floor() as usize).clamp(2, u16::MAX as usize) as u16;
        let rows = ((inner_h / f32::from(cell.height)).floor() as usize).clamp(1, u16::MAX as usize) as u16;
        {
            let mut term = self.term.lock();
            if term.columns() != cols as usize || term.screen_lines() != rows as usize {
                term.resize(GridSize { cols: cols as usize, rows: rows as usize });
                if let Some(tx) = &self.sender {
                    let _ = tx.send(Msg::Resize(window_size(cols, rows, f32::from(cell.width), f32::from(cell.height))));
                }
            }
        }
        let geom = Geom { origin: bounds.origin + point(self.padding, self.padding), cell, cols, rows };
        if self.geom.get() != Some(geom) {
            self.geom.set(Some(geom));
            if let Some(f) = &self.on_layout {
                f(cx);
            }
        }
        Prepaint { hitbox, geom: Some(geom) }
    }

    fn paint(&mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>, bounds: Bounds<Pixels>, _: &mut (), state: &mut Prepaint, window: &mut Window, cx: &mut App) {
        window.paint_quad(fill(bounds, self.palette.bg));
        self.register_mouse(&state.hitbox, window);
        window.set_cursor_style(CursorStyle::IBeam, &state.hitbox);
        if let Some(register) = self.input.take() {
            register(bounds, window, cx);
        }
        let marked = self.marked.take().filter(|m| !m.is_empty());
        let Some(geom) = state.geom else { return };
        let p = &self.palette;
        let (cw, ch) = (geom.cell.width, geom.cell.height);
        let rows_n = geom.rows as usize;

        let mut rows: Vec<Row> = (0..rows_n).map(|_| Row::default()).collect();
        let mut cursor_rect: Option<(Bounds<Pixels>, CursorPaint)> = None;
        let mut thumb: Option<(f32, f32)> = None;
        let mut cursor_cell: Option<Point<Pixels>> = None;
        {
            let term = self.term.lock();
            let content = term.renderable_content();
            let offset = content.display_offset;
            let colors = content.colors;
            let selection = content.selection;
            let cursor = content.cursor;
            let cursor_vp = point_to_viewport(offset, cursor.point).filter(|p| p.line < rows_n);
            let cursor_kind = match (cursor.shape, self.focused, self.cursor_on) {
                // While composing, the marked text stands in for the cursor.
                _ if marked.is_some() => CursorPaint::None,
                (CursorShape::Hidden, _, _) => CursorPaint::None,
                (_, false, _) => CursorPaint::Hollow,
                (_, true, false) => CursorPaint::None,
                (CursorShape::Block, true, true) => CursorPaint::Block,
                (CursorShape::HollowBlock, true, true) => CursorPaint::Hollow,
                (CursorShape::Beam, true, true) => CursorPaint::Beam,
                (CursorShape::Underline, true, true) => CursorPaint::Underline,
            };
            let block_at = matches!(cursor_kind, CursorPaint::Block).then_some(cursor_vp).flatten();

            for indexed in content.display_iter {
                let Some(vp) = point_to_viewport(offset, indexed.point) else { continue };
                if vp.line >= rows_n || vp.column.0 >= geom.cols as usize {
                    continue;
                }
                let cell = indexed.cell;
                let row = &mut rows[vp.line];
                let col = vp.column.0;
                let flags = cell.flags;
                let mut fg = resolve(cell.fg, colors, p);
                let mut bg = resolve(cell.bg, colors, p);
                let mut bg_default = matches!(cell.bg, Color::Named(NamedColor::Background)) && colors[NamedColor::Background as usize].is_none();
                if flags.contains(Flags::DIM) {
                    fg = dim(fg);
                }
                if flags.contains(Flags::INVERSE) {
                    std::mem::swap(&mut fg, &mut bg);
                    bg_default = false;
                }
                if selection.is_some_and(|s| s.contains(indexed.point)) {
                    bg = p.selection;
                    bg_default = false;
                }
                let is_cursor = block_at.is_some_and(|c| c.line == vp.line && c.column.0 == col);
                if is_cursor {
                    fg = p.bg;
                }
                if !bg_default {
                    row.push_rect(col, bg);
                }
                if flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
                    continue;
                }
                let underline = flags.intersects(Flags::ALL_UNDERLINES);
                let strike = flags.contains(Flags::STRIKEOUT);
                let hidden = flags.contains(Flags::HIDDEN);
                if (cell.c == ' ' || cell.c == '\t' || hidden) && !underline && !strike {
                    continue;
                }
                let style = RunStyle {
                    fg,
                    bold: flags.contains(Flags::BOLD),
                    italic: flags.contains(Flags::ITALIC),
                    underline,
                    curly: flags.contains(Flags::UNDERCURL),
                    strike,
                };
                let start = row.text.len();
                row.positions.push((start, cw * col as f32));
                row.text.push(if hidden || cell.c == '\t' { ' ' } else { cell.c });
                if !hidden {
                    if let Some(extra) = cell.zerowidth() {
                        row.text.extend(extra.iter());
                    }
                }
                let len = row.text.len() - start;
                match row.runs.last_mut() {
                    Some((s, l)) if *s == style => *l += len,
                    _ => row.runs.push((style, len)),
                }
            }

            if let Some(vp) = cursor_vp {
                cursor_cell = Some(point(geom.origin.x + cw * vp.column.0 as f32, geom.origin.y + ch * vp.line as f32));
                let wide = term.grid()[cursor.point].flags.contains(Flags::WIDE_CHAR);
                let x = geom.origin.x + cw * vp.column.0 as f32;
                let y = geom.origin.y + ch * vp.line as f32;
                let w = if wide { cw * 2. } else { cw };
                let b = match cursor_kind {
                    CursorPaint::None => None,
                    CursorPaint::Block | CursorPaint::Hollow => Some(Bounds::new(point(x, y), size(w, ch))),
                    CursorPaint::Beam => Some(Bounds::new(point(x, y), size(px(2.), ch))),
                    CursorPaint::Underline => Some(Bounds::new(point(x, y + ch - px(2.)), size(w, px(2.)))),
                };
                cursor_rect = b.map(|b| (b, cursor_kind));
            }

            let history = term.grid().history_size();
            if offset > 0 && history > 0 {
                let total = (history + rows_n) as f32;
                let frac_h = (rows_n as f32 / total).max(0.05);
                let top = (history - offset.min(history)) as f32 / total;
                thumb = Some((top, frac_h));
            }
        }

        let padding = self.padding;
        let font_size = self.font_size;
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            for (i, row) in rows.iter().enumerate() {
                let y = geom.origin.y + ch * i as f32;
                for &(col, n, color) in &row.rects {
                    window.paint_quad(fill(Bounds::new(point(geom.origin.x + cw * col as f32, y), size(cw * n as f32, ch)), color));
                }
            }
            if let Some((b, CursorPaint::Block)) = &cursor_rect {
                window.paint_quad(fill(*b, p.cursor));
            }
            let base = base_font();
            for (i, row) in rows.into_iter().enumerate() {
                if row.text.is_empty() {
                    continue;
                }
                let runs: Vec<TextRun> = row
                    .runs
                    .iter()
                    .map(|(s, len)| TextRun {
                        len: *len,
                        font: Font {
                            weight: if s.bold { FontWeight::BOLD } else { FontWeight::NORMAL },
                            style: if s.italic { FontStyle::Italic } else { FontStyle::Normal },
                            ..base.clone()
                        },
                        color: s.fg,
                        background_color: None,
                        underline: s.underline.then_some(UnderlineStyle { thickness: px(1.), color: Some(s.fg), wavy: s.curly }),
                        strikethrough: s.strike.then_some(StrikethroughStyle { thickness: px(1.), color: Some(s.fg) }),
                    })
                    .collect();
                let width = cw * geom.cols as f32;
                let shaped = window.text_system().shape_line(SharedString::from(row.text), font_size, &runs, None).with_cell_positions(&row.positions, width);
                let y = geom.origin.y + ch * i as f32;
                let _ = shaped.paint(point(geom.origin.x, y), ch, TextAlign::Left, None, window, cx);
            }
            match &cursor_rect {
                Some((b, CursorPaint::Hollow)) => window.paint_quad(outline(*b, p.cursor, BorderStyle::Solid)),
                Some((b, CursorPaint::Beam | CursorPaint::Underline)) => window.paint_quad(fill(*b, p.cursor)),
                _ => {}
            }
            if let (Some(text), Some(at)) = (marked, cursor_cell) {
                let run = TextRun {
                    len: text.len(),
                    font: base_font(),
                    color: p.fg,
                    background_color: None,
                    underline: Some(UnderlineStyle { thickness: px(1.), color: Some(p.fg), wavy: false }),
                    strikethrough: None,
                };
                let shaped = window.text_system().shape_line(SharedString::from(text), font_size, &[run], None);
                let w = shaped.width().max(cw);
                window.paint_quad(fill(Bounds::new(at, size(w, ch)), p.bg));
                let _ = shaped.paint(at, ch, TextAlign::Left, None, window, cx);
                if self.focused {
                    window.paint_quad(fill(Bounds::new(point(at.x + shaped.width(), at.y), size(px(2.), ch)), p.cursor));
                }
            }
            if let Some((top, frac)) = thumb {
                let track_h = bounds.size.height - padding * 2.;
                let b = Bounds::new(point(bounds.right() - px(6.), bounds.top() + padding + track_h * top), size(px(4.), (track_h * frac).max(px(16.))));
                window.paint_quad(quad(b, px(2.), crate::theme::alpha(p.fg, 0.28), px(0.), transparent_black(), BorderStyle::Solid));
            }
        });
    }
}

impl TerminalElement {
    fn register_mouse(&self, hitbox: &Hitbox, window: &mut Window) {
        let (h, f) = (hitbox.clone(), self.on_mouse.clone());
        window.on_mouse_event(move |e: &MouseDownEvent, phase, window, cx| {
            if phase == DispatchPhase::Bubble && h.is_hovered(window) {
                f(MouseInput::Down(e.clone()), window, cx);
            }
        });
        let f = self.on_mouse.clone();
        window.on_mouse_event(move |e: &MouseMoveEvent, phase, window, cx| {
            if phase == DispatchPhase::Bubble {
                f(MouseInput::Move(e.clone()), window, cx);
            }
        });
        let f = self.on_mouse.clone();
        window.on_mouse_event(move |e: &MouseUpEvent, phase, window, cx| {
            if phase == DispatchPhase::Bubble {
                f(MouseInput::Up(e.clone()), window, cx);
            }
        });
        let (h, f) = (hitbox.clone(), self.on_mouse.clone());
        window.on_mouse_event(move |e: &ScrollEvent, phase, window, cx| {
            if phase == DispatchPhase::Bubble && h.should_handle_scroll(window) {
                f(MouseInput::Scroll(e.clone()), window, cx);
            }
        });
    }
}

/// Viewport cell to grid point.
pub fn grid_point(display_offset: usize, col: usize, line: usize) -> GridPoint {
    alacritty_terminal::term::viewport_to_point(display_offset, GridPoint::new(line, alacritty_terminal::index::Column(col)))
}
