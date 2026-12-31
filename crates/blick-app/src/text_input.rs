//! Interactive single-line text input widget for modals, settings, and command palette.
//!
//! Supports full keyboard selection (`Shift+Left/Right/Home/End`, `Cmd/Ctrl+A`), word navigation
//! & word deletion (`Alt/Ctrl+Left/Right/Backspace`), clipboard `Cmd/Ctrl+C/X/V` (with copy/cut
//! disabled on masked password fields), pixel-exact mouse click/drag/double-click/triple-click
//! text selection with horizontal auto-scroll, and zeroization on drop.

use std::cell::RefCell;
use std::rc::Rc;

use gpui::{
    App, Bounds, ClipboardItem, ContentMask, CursorStyle, DispatchPhase, IntoElement, KeyDownEvent,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, SharedString, ShapedLine,
    TextAlign, TextRun, Window, canvas, div, fill, point, prelude::*, px, size,
};
use zeroize::Zeroize;

use crate::theme::Theme;

const FONT_SIZE_PX: f32 = 13.0;
const CARET_WIDTH_PX: f32 = 1.5;
const CARET_HEIGHT_PX: f32 = 16.0;
const MASK_BULLET: &str = "•";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum DragMode {
    #[default]
    Char,
    Word,
    All,
}

#[derive(Default)]
struct TextFieldInner {
    value: String,
    cursor: usize,
    anchor: usize,
    masked: bool,
    selecting: bool,
    drag_mode: DragMode,
    drag_origin: (usize, usize),
    scroll_x: f32,
    last_bounds: Option<Bounds<Pixels>>,
    last_line: Option<ShapedLine>,
}

impl Drop for TextFieldInner {
    fn drop(&mut self) {
        self.value.zeroize();
    }
}

impl TextFieldInner {
    fn selection_range(&self) -> Option<(usize, usize)> {
        if self.anchor == self.cursor {
            None
        } else {
            Some((self.anchor.min(self.cursor), self.anchor.max(self.cursor)))
        }
    }

    fn delete_selection(&mut self) -> bool {
        let Some((lo, hi)) = self.selection_range() else {
            return false;
        };
        self.value.drain(lo..hi);
        self.cursor = lo;
        self.anchor = lo;
        true
    }

    fn select_all(&mut self) {
        self.anchor = 0;
        self.cursor = self.value.len();
    }

    fn move_cursor(&mut self, next: usize, extend_selection: bool) {
        self.cursor = clamp_char_boundary(&self.value, next);
        if !extend_selection {
            self.anchor = self.cursor;
        }
    }

    fn insert_str(&mut self, s: &str) {
        self.delete_selection();
        self.value.insert_str(self.cursor, s);
        self.cursor += s.len();
        self.anchor = self.cursor;
    }

    fn display_text(&self) -> String {
        if self.masked {
            MASK_BULLET.repeat(self.value.chars().count())
        } else {
            self.value.clone()
        }
    }

    fn value_idx_to_display_idx(&self, idx: usize) -> usize {
        let clamped = clamp_char_boundary(&self.value, idx);
        if self.masked {
            self.value[..clamped].chars().count() * MASK_BULLET.len()
        } else {
            clamped
        }
    }

    fn display_idx_to_value_idx(&self, display_idx: usize) -> usize {
        if self.masked {
            let char_idx = display_idx / MASK_BULLET.len();
            self.value
                .char_indices()
                .nth(char_idx)
                .map(|(byte_idx, _)| byte_idx)
                .unwrap_or(self.value.len())
        } else {
            clamp_char_boundary(&self.value, display_idx)
        }
    }

    fn hit_test_x(&self, mouse_x: Pixels) -> usize {
        let (Some(bounds), Some(line)) = (self.last_bounds, self.last_line.as_ref()) else {
            return self.value.len();
        };
        if self.value.is_empty() {
            return 0;
        }
        let local_x = mouse_x - bounds.origin.x + px(self.scroll_x);
        let d_idx = if local_x <= px(0.0) {
            0
        } else {
            line.closest_index_for_x(local_x)
        };
        self.display_idx_to_value_idx(d_idx)
    }

    fn begin_mouse_selection(&mut self, idx: usize, click_count: usize, shift: bool) {
        let idx = clamp_char_boundary(&self.value, idx);
        match click_count {
            0 | 1 => {
                self.drag_mode = DragMode::Char;
                self.move_cursor(idx, shift);
                self.drag_origin = (self.anchor, self.cursor);
            }
            2 => {
                let (lo, hi) = word_range_at(&self.value, idx);
                self.drag_mode = DragMode::Word;
                self.drag_origin = (lo, hi);
                self.anchor = lo;
                self.cursor = hi;
            }
            _ => {
                self.drag_mode = DragMode::All;
                self.drag_origin = (0, self.value.len());
                self.select_all();
            }
        }
        self.selecting = true;
    }

    fn update_mouse_selection(&mut self, idx: usize) {
        let idx = clamp_char_boundary(&self.value, idx);
        match self.drag_mode {
            DragMode::Char => {
                self.cursor = idx;
            }
            DragMode::Word => {
                let (orig_lo, orig_hi) = self.drag_origin;
                let (cur_lo, cur_hi) = word_range_at(&self.value, idx);
                if idx < orig_lo {
                    self.anchor = orig_hi;
                    self.cursor = cur_lo;
                } else if idx > orig_hi {
                    self.anchor = orig_lo;
                    self.cursor = cur_hi;
                } else {
                    self.anchor = orig_lo;
                    self.cursor = orig_hi;
                }
            }
            DragMode::All => {
                self.anchor = 0;
                self.cursor = self.value.len();
            }
        }
    }

    fn ensure_cursor_visible(&mut self, viewport_w: f32, line: &ShapedLine) {
        if viewport_w <= 2.0 {
            self.scroll_x = 0.0;
            return;
        }
        let text_w: f32 = line.width.into();
        if text_w <= viewport_w - CARET_WIDTH_PX {
            self.scroll_x = 0.0;
            return;
        }
        let d_cursor = self.value_idx_to_display_idx(self.cursor);
        let cursor_x: f32 = line.x_for_index(d_cursor).into();
        let margin = 4.0_f32;
        if cursor_x < self.scroll_x + margin {
            self.scroll_x = (cursor_x - margin).max(0.0);
        } else if cursor_x > self.scroll_x + viewport_w - CARET_WIDTH_PX - margin {
            self.scroll_x = (cursor_x - (viewport_w - CARET_WIDTH_PX - margin)).max(0.0);
        }
        let max_scroll = (text_w - viewport_w + CARET_WIDTH_PX + 2.0).max(0.0);
        self.scroll_x = self.scroll_x.clamp(0.0, max_scroll);
    }
}

/// Mutable state for a single-line text field (zeroized on drop for password safety).
#[derive(Default)]
pub struct TextField {
    inner: Rc<RefCell<TextFieldInner>>,
}

impl TextField {
    pub fn new(masked: bool) -> Self {
        Self::with_text(String::new(), masked)
    }

    pub fn with_text(text: impl Into<String>, masked: bool) -> Self {
        let value = text.into();
        let cursor = value.len();
        Self {
            inner: Rc::new(RefCell::new(TextFieldInner {
                value,
                cursor,
                anchor: cursor,
                masked,
                selecting: false,
                drag_mode: DragMode::Char,
                drag_origin: (0, 0),
                scroll_x: 0.0,
                last_bounds: None,
                last_line: None,
            })),
        }
    }

    pub fn text(&self) -> String {
        self.inner.borrow().value.clone()
    }

    /// Handle a GPUI `KeyDownEvent`. Returns `true` if the field consumed the event.
    pub fn handle_key_down(&mut self, event: &KeyDownEvent, cx: &mut App) -> bool {
        let mut inner = self.inner.borrow_mut();
        inner.selecting = false;

        let key = event.keystroke.key.as_str();
        let mods = event.keystroke.modifiers;
        let primary = if cfg!(target_os = "macos") {
            mods.platform && !mods.control
        } else {
            mods.control && !mods.platform
        };
        let word_mod = if cfg!(target_os = "macos") {
            mods.alt
        } else {
            mods.control
        };

        if primary && !mods.alt {
            match key {
                "a" => {
                    inner.select_all();
                    return true;
                }
                "c" => {
                    if !inner.masked
                        && let Some((lo, hi)) = inner.selection_range()
                    {
                        cx.write_to_clipboard(ClipboardItem::new_string(
                            inner.value[lo..hi].to_string(),
                        ));
                    }
                    return true;
                }
                "x" => {
                    if !inner.masked
                        && let Some((lo, hi)) = inner.selection_range()
                    {
                        cx.write_to_clipboard(ClipboardItem::new_string(
                            inner.value[lo..hi].to_string(),
                        ));
                        inner.delete_selection();
                    }
                    return true;
                }
                "v" => {
                    if let Some(item) = cx.read_from_clipboard()
                        && let Some(text) = item.text()
                    {
                        let single_line: String = text
                            .chars()
                            .filter(|c| !matches!(c, '\r' | '\n'))
                            .collect();
                        inner.insert_str(&single_line);
                    }
                    return true;
                }
                "backspace" => {
                    if !inner.delete_selection() {
                        if cfg!(target_os = "macos") {
                            let cursor = inner.cursor;
                            inner.value.drain(0..cursor);
                            inner.cursor = 0;
                            inner.anchor = 0;
                        } else {
                            let prev = prev_word_boundary(&inner.value, inner.cursor);
                            let cursor = inner.cursor;
                            inner.value.drain(prev..cursor);
                            inner.cursor = prev;
                            inner.anchor = prev;
                        }
                    }
                    return true;
                }
                "left" if cfg!(target_os = "macos") => {
                    inner.move_cursor(0, mods.shift);
                    return true;
                }
                "right" if cfg!(target_os = "macos") => {
                    let end = inner.value.len();
                    inner.move_cursor(end, mods.shift);
                    return true;
                }
                _ => {}
            }
        }

        match key {
            "backspace" => {
                if !inner.delete_selection() && inner.cursor > 0 {
                    let prev = if word_mod {
                        prev_word_boundary(&inner.value, inner.cursor)
                    } else {
                        prev_char_boundary(&inner.value, inner.cursor)
                    };
                    let cursor = inner.cursor;
                    inner.value.drain(prev..cursor);
                    inner.cursor = prev;
                    inner.anchor = prev;
                }
                true
            }
            "delete" => {
                if !inner.delete_selection() && inner.cursor < inner.value.len() {
                    let next = if word_mod {
                        next_word_boundary(&inner.value, inner.cursor)
                    } else {
                        next_char_boundary(&inner.value, inner.cursor)
                    };
                    let cursor = inner.cursor;
                    inner.value.drain(cursor..next);
                }
                true
            }
            "left" => {
                if !mods.shift
                    && let Some((lo, _)) = inner.selection_range()
                    && !word_mod
                {
                    inner.move_cursor(lo, false);
                    return true;
                }
                let target = if word_mod {
                    prev_word_boundary(&inner.value, inner.cursor)
                } else {
                    prev_char_boundary(&inner.value, inner.cursor)
                };
                inner.move_cursor(target, mods.shift);
                true
            }
            "right" => {
                if !mods.shift
                    && let Some((_, hi)) = inner.selection_range()
                    && !word_mod
                {
                    inner.move_cursor(hi, false);
                    return true;
                }
                let target = if word_mod {
                    next_word_boundary(&inner.value, inner.cursor)
                } else {
                    next_char_boundary(&inner.value, inner.cursor)
                };
                inner.move_cursor(target, mods.shift);
                true
            }
            "home" => {
                inner.move_cursor(0, mods.shift);
                true
            }
            "end" => {
                let end = inner.value.len();
                inner.move_cursor(end, mods.shift);
                true
            }
            _ => {
                if !mods.control
                    && !mods.platform
                    && let Some(ref kc) = event.keystroke.key_char
                    && !kc.is_empty()
                    && !kc.chars().all(char::is_control)
                {
                    let clean: String = kc.chars().filter(|c| !c.is_control()).collect();
                    if !clean.is_empty() {
                        inner.insert_str(&clean);
                        return true;
                    }
                }
                false
            }
        }
    }

    /// Render the input box with focus highlight, pixel-exact mouse drag selection, and caret.
    pub fn render(
        &self,
        placeholder: &'static str,
        focused: bool,
        theme: &Theme,
    ) -> impl IntoElement {
        self.render_styled(placeholder, focused, theme, true)
    }

    /// Render the bare text input without an outer box border or background so composite
    /// inputs (like a search field with a leading icon) only draw a single outer frame.
    pub fn render_borderless(
        &self,
        placeholder: &'static str,
        focused: bool,
        theme: &Theme,
    ) -> impl IntoElement {
        self.render_styled(placeholder, focused, theme, false)
    }

    fn render_styled(
        &self,
        placeholder: &'static str,
        focused: bool,
        theme: &Theme,
        bordered: bool,
    ) -> impl IntoElement {
        let border_color = if focused {
            theme.primary_btn_bg
        } else {
            theme.border
        };
        let text_color = theme.text_primary;
        let muted_color = theme.text_muted;
        let selection_bg = theme.accent_soft;
        let caret_color = theme.primary_btn_bg;

        let inner_down = Rc::clone(&self.inner);
        let inner_prepaint = Rc::clone(&self.inner);
        let inner_paint = Rc::clone(&self.inner);

        let container = if bordered {
            div()
                .w_full()
                .h(px(34.0))
                .flex_shrink_0()
                .px(px(10.0))
                .rounded(px(7.0))
                .bg(theme.input_bg)
                .border_1()
                .border_color(border_color)
        } else {
            div().w_full().h_full().flex_shrink_0()
        };

        container
            .flex()
            .items_center()
            .overflow_hidden()
            .cursor(CursorStyle::IBeam)
            .on_mouse_down(
                MouseButton::Left,
                move |event: &MouseDownEvent, window: &mut Window, _cx: &mut App| {
                    let mut st = inner_down.borrow_mut();
                    let idx = st.hit_test_x(event.position.x);
                    st.begin_mouse_selection(idx, event.click_count, event.modifiers.shift);
                    if let (Some(bounds), Some(line)) = (st.last_bounds, st.last_line.clone()) {
                        let vw: f32 = bounds.size.width.into();
                        st.ensure_cursor_visible(vw, &line);
                    }
                    window.refresh();
                },
            )
            .child(
                canvas(
                    move |bounds, window, _cx| {
                        let mut st = inner_prepaint.borrow_mut();
                        let is_empty = st.value.is_empty();
                        let show_placeholder = is_empty;
                        let display = if show_placeholder {
                            placeholder.to_string()
                        } else {
                            st.display_text()
                        };
                        let color = if show_placeholder {
                            muted_color
                        } else {
                            text_color
                        };
                        let font = window.text_style().font();
                        let run = TextRun {
                            len: display.len(),
                            font,
                            color,
                            background_color: None,
                            underline: None,
                            strikethrough: None,
                        };
                        let shaped = window.text_system().shape_line(
                            SharedString::from(display),
                            px(FONT_SIZE_PX),
                            &[run],
                            None,
                        );
                        st.last_bounds = Some(bounds);
                        if show_placeholder {
                            st.last_line = None;
                            st.scroll_x = 0.0;
                        } else {
                            if focused {
                                let vw: f32 = bounds.size.width.into();
                                st.ensure_cursor_visible(vw, &shaped);
                            } else {
                                st.scroll_x = 0.0;
                            }
                            st.last_line = Some(shaped.clone());
                        }
                        (shaped, show_placeholder)
                    },
                    move |bounds, (shaped, show_placeholder), window, cx| {
                        let (selection, cursor_x, scroll_x, selecting) = {
                            let st = inner_paint.borrow();
                            let sel = if focused && !show_placeholder {
                                st.selection_range().map(|(lo, hi)| {
                                    let d_lo = st.value_idx_to_display_idx(lo);
                                    let d_hi = st.value_idx_to_display_idx(hi);
                                    (shaped.x_for_index(d_lo), shaped.x_for_index(d_hi))
                                })
                            } else {
                                None
                            };
                            let d_cur = st.value_idx_to_display_idx(st.cursor);
                            let cx_pos = if show_placeholder {
                                px(0.0)
                            } else {
                                shaped.x_for_index(d_cur)
                            };
                            (sel, cx_pos, st.scroll_x, st.selecting)
                        };

                        let line_height = px(20.0);
                        let text_y = bounds.origin.y + (bounds.size.height - line_height) * 0.5;
                        let origin_x = bounds.origin.x - px(scroll_x);

                        window.with_content_mask(Some(ContentMask { bounds }), |window| {
                            if let Some((x_lo, x_hi)) = selection {
                                let sel_w = (x_hi - x_lo).max(px(2.0));
                                let sel_y =
                                    bounds.origin.y + (bounds.size.height - px(20.0)) * 0.5;
                                let sel_bounds = Bounds::new(
                                    point(origin_x + x_lo, sel_y),
                                    size(sel_w, px(20.0)),
                                );
                                window.paint_quad(
                                    fill(sel_bounds, selection_bg).corner_radii(px(3.0)),
                                );
                            }

                            let _ = shaped.paint(
                                point(origin_x, text_y),
                                line_height,
                                TextAlign::Left,
                                None,
                                window,
                                cx,
                            );

                            if focused && selection.is_none() {
                                let caret_y = bounds.origin.y
                                    + (bounds.size.height - px(CARET_HEIGHT_PX)) * 0.5;
                                let caret_bounds = Bounds::new(
                                    point(origin_x + cursor_x, caret_y),
                                    size(px(CARET_WIDTH_PX), px(CARET_HEIGHT_PX)),
                                );
                                window.paint_quad(fill(caret_bounds, caret_color));
                            }
                        });

                        if selecting {
                            let inner_move = Rc::clone(&inner_paint);
                            window.on_mouse_event(
                                move |event: &MouseMoveEvent, phase, window, _cx| {
                                    if phase != DispatchPhase::Capture {
                                        return;
                                    }
                                    let mut st = inner_move.borrow_mut();
                                    if !st.selecting {
                                        return;
                                    }
                                    if event.pressed_button != Some(MouseButton::Left) {
                                        st.selecting = false;
                                        window.refresh();
                                        return;
                                    }
                                    let idx = st.hit_test_x(event.position.x);
                                    st.update_mouse_selection(idx);
                                    if let (Some(b), Some(line)) =
                                        (st.last_bounds, st.last_line.clone())
                                    {
                                        let vw: f32 = b.size.width.into();
                                        st.ensure_cursor_visible(vw, &line);
                                    }
                                    window.refresh();
                                },
                            );

                            let inner_up = Rc::clone(&inner_paint);
                            window.on_mouse_event(
                                move |event: &MouseUpEvent, phase, window, _cx| {
                                    if phase != DispatchPhase::Capture
                                        || event.button != MouseButton::Left
                                    {
                                        return;
                                    }
                                    let mut st = inner_up.borrow_mut();
                                    if st.selecting {
                                        st.selecting = false;
                                        window.refresh();
                                    }
                                },
                            );
                        }
                    },
                )
                .w_full()
                .h_full(),
            )
    }
}

fn clamp_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn prev_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.saturating_sub(1).min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn next_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.saturating_add(1).min(s.len());
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn word_range_at(s: &str, idx: usize) -> (usize, usize) {
    if s.is_empty() {
        return (0, 0);
    }
    let pos = clamp_char_boundary(s, idx);
    let probe = if pos == s.len() {
        prev_char_boundary(s, pos)
    } else {
        pos
    };
    let ch = s[probe..].chars().next().unwrap_or(' ');
    let want_word = is_word_char(ch);

    let mut lo = probe;
    while lo > 0 {
        let prev = prev_char_boundary(s, lo);
        let c = s[prev..lo].chars().next().unwrap_or(' ');
        if is_word_char(c) != want_word {
            break;
        }
        lo = prev;
    }
    let mut hi = next_char_boundary(s, probe);
    while hi < s.len() {
        let next = next_char_boundary(s, hi);
        let c = s[hi..next].chars().next().unwrap_or(' ');
        if is_word_char(c) != want_word {
            break;
        }
        hi = next;
    }
    (lo, hi)
}

fn prev_word_boundary(s: &str, idx: usize) -> usize {
    let mut pos = clamp_char_boundary(s, idx);
    while pos > 0 {
        let prev = prev_char_boundary(s, pos);
        let ch = s[prev..pos].chars().next().unwrap_or(' ');
        if is_word_char(ch) {
            break;
        }
        pos = prev;
    }
    while pos > 0 {
        let prev = prev_char_boundary(s, pos);
        let ch = s[prev..pos].chars().next().unwrap_or(' ');
        if !is_word_char(ch) {
            break;
        }
        pos = prev;
    }
    pos
}

fn next_word_boundary(s: &str, idx: usize) -> usize {
    let mut pos = clamp_char_boundary(s, idx);
    while pos < s.len() {
        let next = next_char_boundary(s, pos);
        let ch = s[pos..next].chars().next().unwrap_or(' ');
        if is_word_char(ch) {
            break;
        }
        pos = next;
    }
    while pos < s.len() {
        let next = next_char_boundary(s, pos);
        let ch = s[pos..next].chars().next().unwrap_or(' ');
        if !is_word_char(ch) {
            break;
        }
        pos = next;
    }
    pos
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn select_all_and_replace_and_word_boundaries_work() {
        let field = TextField::with_text("mac-mini.local:5900", false);
        {
            let mut inner = field.inner.borrow_mut();
            inner.select_all();
            assert_eq!(inner.selection_range(), Some((0, 19)));
            inner.insert_str("reid.local");
            assert_eq!(inner.value, "reid.local");
            assert_eq!(inner.selection_range(), None);
        }

        let txt = field.text();
        let word_start = prev_word_boundary(&txt, txt.len());
        assert_eq!(&txt[word_start..], "local");
        let prev_start = prev_word_boundary(&txt, word_start);
        assert_eq!(prev_start, 0);
    }

    #[test]
    fn mouse_click_drag_double_triple_and_masked_utf8_selection_work() {
        let field = TextField::with_text("MacBook Pro som tillhör Alexander", false);
        {
            let mut inner = field.inner.borrow_mut();
            // Single click + drag across UTF-8 word "tillhör"
            let start = "MacBook Pro ".len();
            let end = "MacBook Pro som tillhör".len();
            inner.begin_mouse_selection(start, 1, false);
            assert_eq!(inner.selection_range(), None);
            inner.update_mouse_selection(end);
            assert_eq!(inner.selection_range(), Some((start, end)));
            assert_eq!(&inner.value[start..end], "som tillhör");

            // Double click selects whole word including Swedish 'ö', drag extends by word
            let ö_pos = "MacBook Pro som tillh".len();
            inner.begin_mouse_selection(ö_pos, 2, false);
            let (lo, hi) = inner.selection_range().unwrap();
            assert_eq!(&inner.value[lo..hi], "tillhör");
            inner.update_mouse_selection("MacBook Pro s".len());
            let (lo, hi) = inner.selection_range().unwrap();
            assert_eq!(&inner.value[lo..hi], "som tillhör");

            // Triple click selects entire field
            inner.begin_mouse_selection(3, 3, false);
            assert_eq!(inner.selection_range(), Some((0, inner.value.len())));
        }

        // Masked password UTF-8 index conversion roundtrips every char boundary
        let pw = TextField::with_text("lösen123", true);
        let inner = pw.inner.borrow();
        for (byte_idx, _) in inner.value.char_indices() {
            let d_idx = inner.value_idx_to_display_idx(byte_idx);
            assert_eq!(inner.display_idx_to_value_idx(d_idx), byte_idx);
        }
        let end_d = inner.value_idx_to_display_idx(inner.value.len());
        assert_eq!(inner.display_idx_to_value_idx(end_d), inner.value.len());
    }
}
