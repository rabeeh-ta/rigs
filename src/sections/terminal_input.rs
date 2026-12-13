//! The platform text input handler for the focused terminal pane.
//!
//! Printable keys, IME composition, dead keys (Option-e then e), the emoji
//! picker and dictation all arrive here as text. Committed text goes to the
//! PTY; marked (in-progress) text is kept on the tab and drawn at the cursor
//! until the input method commits or cancels it. The "document" the input
//! method sees is only the marked text, so ranges are relative to it.

use super::{State, TerminalSection};
use alacritty_terminal::term::point_to_viewport;
use gpui::*;
use std::ops::Range;

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// The substring of `s` covering UTF-16 `range` (clamped to `s`).
fn utf16_slice(s: &str, range: Range<usize>) -> (String, Range<usize>) {
    let units: Vec<u16> = s.encode_utf16().collect();
    let end = range.end.min(units.len());
    let start = range.start.min(end);
    (String::from_utf16_lossy(&units[start..end]), start..end)
}

impl TerminalSection {
    /// The pane that owns keyboard input right now.
    fn input_tab(&self, window: &Window) -> Option<usize> {
        self.tabs.iter().position(|t| t.focus.is_focused(window)).or_else(|| self.last_focused.and_then(|id| self.index_of(id)))
    }
}

impl EntityInputHandler for TerminalSection {
    fn text_for_range(&mut self, range: Range<usize>, adjusted: &mut Option<Range<usize>>, window: &mut Window, _: &mut Context<Self>) -> Option<String> {
        let i = self.input_tab(window)?;
        let (text, actual) = utf16_slice(&self.tabs[i].marked, range);
        *adjusted = Some(actual);
        Some(text)
    }

    fn selected_text_range(&mut self, _: bool, window: &mut Window, _: &mut Context<Self>) -> Option<UTF16Selection> {
        let i = self.input_tab(window)?;
        let n = utf16_len(&self.tabs[i].marked);
        Some(UTF16Selection { range: n..n, reversed: false })
    }

    fn marked_text_range(&self, window: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        let i = self.input_tab(window)?;
        let m = &self.tabs[i].marked;
        (!m.is_empty()).then(|| 0..utf16_len(m))
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(i) = self.input_tab(window) {
            self.tabs[i].marked.clear();
            cx.notify();
        }
    }

    fn replace_text_in_range(&mut self, _: Option<Range<usize>>, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(i) = self.input_tab(window) {
            self.send_text(i, text, cx);
        }
    }

    fn replace_and_mark_text_in_range(&mut self, _: Option<Range<usize>>, new_text: &str, _: Option<Range<usize>>, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(i) = self.input_tab(window) {
            if self.tabs[i].state == State::Live {
                self.tabs[i].marked = new_text.to_owned();
                self.blink_on = true;
                cx.notify();
            }
        }
    }

    fn paste(&mut self, item: ClipboardItem, window: &mut Window, cx: &mut Context<Self>) {
        if let (Some(i), Some(text)) = (self.input_tab(window), item.text()) {
            self.paste_text(i, &text, cx);
        }
    }

    /// The cursor cell (shifted along the marked text), so the candidate window sits at the cursor.
    fn bounds_for_range(&mut self, range: Range<usize>, _: Bounds<Pixels>, window: &mut Window, _: &mut Context<Self>) -> Option<Bounds<Pixels>> {
        let i = self.input_tab(window)?;
        let tab = &self.tabs[i];
        let g = tab.geom.get()?;
        let (col, line) = {
            let term = tab.term.lock();
            let offset = term.grid().display_offset();
            let p = point_to_viewport(offset, term.grid().cursor.point)?;
            (p.column.0, p.line)
        };
        let (before, _) = utf16_slice(&tab.marked, 0..range.start);
        let shift = before.chars().count();
        let x = g.origin.x + g.cell.width * (col + shift) as f32;
        let y = g.origin.y + g.cell.height * line as f32;
        Some(Bounds::new(point(x, y), size(g.cell.width, g.cell.height)))
    }

    fn character_index_for_point(&mut self, _: Point<Pixels>, _: &mut Window, _: &mut Context<Self>) -> Option<usize> {
        None
    }

    fn accepts_text_input(&self, window: &mut Window, _: &mut Context<Self>) -> bool {
        self.input_tab(window).is_some_and(|i| self.tabs[i].state == State::Live)
    }
}

/// `ElementInputHandler`, but with macOS press-and-hold off so a held key
/// repeats (as in any terminal) instead of opening the accent popup.
pub struct TermInput(ElementInputHandler<TerminalSection>);

impl TermInput {
    pub fn new(bounds: Bounds<Pixels>, view: Entity<TerminalSection>) -> Self {
        TermInput(ElementInputHandler::new(bounds, view))
    }
}

impl InputHandler for TermInput {
    fn selected_text_range(&mut self, ignore_disabled_input: bool, window: &mut Window, cx: &mut App) -> Option<UTF16Selection> {
        self.0.selected_text_range(ignore_disabled_input, window, cx)
    }
    fn marked_text_range(&mut self, window: &mut Window, cx: &mut App) -> Option<Range<usize>> {
        self.0.marked_text_range(window, cx)
    }
    fn text_for_range(&mut self, range: Range<usize>, adjusted: &mut Option<Range<usize>>, window: &mut Window, cx: &mut App) -> Option<String> {
        self.0.text_for_range(range, adjusted, window, cx)
    }
    fn replace_text_in_range(&mut self, range: Option<Range<usize>>, text: &str, window: &mut Window, cx: &mut App) {
        self.0.replace_text_in_range(range, text, window, cx)
    }
    fn replace_and_mark_text_in_range(&mut self, range: Option<Range<usize>>, text: &str, selected: Option<Range<usize>>, window: &mut Window, cx: &mut App) {
        self.0.replace_and_mark_text_in_range(range, text, selected, window, cx)
    }
    fn unmark_text(&mut self, window: &mut Window, cx: &mut App) {
        self.0.unmark_text(window, cx)
    }
    fn paste(&mut self, item: ClipboardItem, window: &mut Window, cx: &mut App) {
        self.0.paste(item, window, cx)
    }
    fn bounds_for_range(&mut self, range: Range<usize>, window: &mut Window, cx: &mut App) -> Option<Bounds<Pixels>> {
        self.0.bounds_for_range(range, window, cx)
    }
    fn character_index_for_point(&mut self, point: Point<Pixels>, window: &mut Window, cx: &mut App) -> Option<usize> {
        self.0.character_index_for_point(point, window, cx)
    }
    fn element_bounds(&mut self, window: &mut Window, cx: &mut App) -> Option<Bounds<Pixels>> {
        self.0.element_bounds(window, cx)
    }
    fn accepts_text_input(&mut self, window: &mut Window, cx: &mut App) -> bool {
        self.0.accepts_text_input(window, cx)
    }
    fn prefers_ime_for_printable_keys(&mut self, window: &mut Window, cx: &mut App) -> bool {
        self.0.prefers_ime_for_printable_keys(window, cx)
    }
    fn apple_press_and_hold_enabled(&mut self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::utf16_slice;

    #[test]
    fn slices_by_utf16() {
        assert_eq!(utf16_slice("日本", 1..2), ("本".to_owned(), 1..2));
        assert_eq!(utf16_slice("a😀b", 1..3), ("😀".to_owned(), 1..3));
        assert_eq!(utf16_slice("ab", 1..9), ("b".to_owned(), 1..2));
    }
}
