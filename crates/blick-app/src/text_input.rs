//! Interactive single-line text input widget for modals, settings, and command palette.
//!
//! Supports full keyboard selection (`Shift+Left/Right/Home/End`, `Cmd/Ctrl+A`), word navigation
//! & word deletion (`Alt/Ctrl+Left/Right/Backspace`), clipboard `Cmd/Ctrl+C/X/V` (with copy/cut
//! disabled on masked password fields), and zeroization on drop.

use gpui::{App, ClipboardItem, IntoElement, KeyDownEvent, SharedString, div, prelude::*, px};
use zeroize::Zeroize;

use crate::theme::Theme;

/// Mutable state for a single-line text field (zeroized on drop for password safety).
#[derive(Default)]
pub struct TextField {
    value: String,
    cursor: usize,
    anchor: usize,
    masked: bool,
}

impl Drop for TextField {
    fn drop(&mut self) {
        self.value.zeroize();
    }
}

impl TextField {
    pub fn new(masked: bool) -> Self {
        Self {
            value: String::new(),
            cursor: 0,
            anchor: 0,
            masked,
        }
    }

    pub fn with_text(text: impl Into<String>, masked: bool) -> Self {
        let value = text.into();
        let cursor = value.len();
        Self {
            value,
            cursor,
            anchor: cursor,
            masked,
        }
    }

    pub fn text(&self) -> &str {
        &self.value
    }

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
        self.cursor = next.min(self.value.len());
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

    /// Handle a GPUI `KeyDownEvent`. Returns `true` if the field consumed the event.
    pub fn handle_key_down(&mut self, event: &KeyDownEvent, cx: &mut App) -> bool {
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
                    self.select_all();
                    return true;
                }
                "c" => {
                    if !self.masked
                        && let Some((lo, hi)) = self.selection_range()
                    {
                        cx.write_to_clipboard(ClipboardItem::new_string(
                            self.value[lo..hi].to_string(),
                        ));
                    }
                    return true;
                }
                "x" => {
                    if !self.masked
                        && let Some((lo, hi)) = self.selection_range()
                    {
                        cx.write_to_clipboard(ClipboardItem::new_string(
                            self.value[lo..hi].to_string(),
                        ));
                        self.delete_selection();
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
                        self.insert_str(&single_line);
                    }
                    return true;
                }
                "backspace" => {
                    if !self.delete_selection() {
                        if cfg!(target_os = "macos") {
                            self.value.drain(0..self.cursor);
                            self.cursor = 0;
                            self.anchor = 0;
                        } else {
                            let prev = prev_word_boundary(&self.value, self.cursor);
                            self.value.drain(prev..self.cursor);
                            self.cursor = prev;
                            self.anchor = prev;
                        }
                    }
                    return true;
                }
                "left" if cfg!(target_os = "macos") => {
                    self.move_cursor(0, mods.shift);
                    return true;
                }
                "right" if cfg!(target_os = "macos") => {
                    let end = self.value.len();
                    self.move_cursor(end, mods.shift);
                    return true;
                }
                _ => {}
            }
        }

        match key {
            "backspace" => {
                if !self.delete_selection() && self.cursor > 0 {
                    let prev = if word_mod {
                        prev_word_boundary(&self.value, self.cursor)
                    } else {
                        prev_char_boundary(&self.value, self.cursor)
                    };
                    self.value.drain(prev..self.cursor);
                    self.cursor = prev;
                    self.anchor = prev;
                }
                true
            }
            "delete" => {
                if !self.delete_selection() && self.cursor < self.value.len() {
                    let next = if word_mod {
                        next_word_boundary(&self.value, self.cursor)
                    } else {
                        next_char_boundary(&self.value, self.cursor)
                    };
                    self.value.drain(self.cursor..next);
                }
                true
            }
            "left" => {
                if !mods.shift
                    && let Some((lo, _)) = self.selection_range()
                    && !word_mod
                {
                    self.move_cursor(lo, false);
                    return true;
                }
                let target = if word_mod {
                    prev_word_boundary(&self.value, self.cursor)
                } else {
                    prev_char_boundary(&self.value, self.cursor)
                };
                self.move_cursor(target, mods.shift);
                true
            }
            "right" => {
                if !mods.shift
                    && let Some((_, hi)) = self.selection_range()
                    && !word_mod
                {
                    self.move_cursor(hi, false);
                    return true;
                }
                let target = if word_mod {
                    next_word_boundary(&self.value, self.cursor)
                } else {
                    next_char_boundary(&self.value, self.cursor)
                };
                self.move_cursor(target, mods.shift);
                true
            }
            "home" => {
                self.move_cursor(0, mods.shift);
                true
            }
            "end" => {
                let end = self.value.len();
                self.move_cursor(end, mods.shift);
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
                        self.insert_str(&clean);
                        return true;
                    }
                }
                false
            }
        }
    }

    /// Render the input box with active focus highlight, selection highlight, and caret.
    pub fn render(
        &self,
        placeholder: &'static str,
        focused: bool,
        theme: &Theme,
    ) -> impl IntoElement {
        let is_empty = self.value.is_empty();
        let border_color = if focused { theme.accent } else { theme.border };

        let format_slice = |s: &str| -> String {
            if self.masked {
                "•".repeat(s.chars().count())
            } else {
                s.to_string()
            }
        };

        div()
            .w_full()
            .h(px(34.0))
            .px(px(10.0))
            .rounded(px(7.0))
            .bg(theme.input_bg)
            .border_1()
            .border_color(border_color)
            .flex()
            .items_center()
            .overflow_hidden()
            .text_size(px(13.0))
            .child(if is_empty && !focused {
                div()
                    .text_color(theme.text_muted)
                    .child(SharedString::from(placeholder))
                    .into_any_element()
            } else if focused && let Some((lo, hi)) = self.selection_range() {
                let before = format_slice(&self.value[..lo]);
                let selected = format_slice(&self.value[lo..hi]);
                let after = format_slice(&self.value[hi..]);
                div()
                    .flex()
                    .items_center()
                    .whitespace_nowrap()
                    .text_color(theme.text_primary)
                    .child(SharedString::from(before))
                    .child(
                        div()
                            .rounded(px(3.0))
                            .bg(theme.accent_soft)
                            .text_color(theme.text_primary)
                            .child(SharedString::from(selected)),
                    )
                    .child(SharedString::from(after))
                    .into_any_element()
            } else {
                let before = format_slice(&self.value[..self.cursor]);
                let after = format_slice(&self.value[self.cursor..]);
                div()
                    .flex()
                    .items_center()
                    .whitespace_nowrap()
                    .text_color(theme.text_primary)
                    .child(SharedString::from(before))
                    .when(focused, |el| {
                        el.child(div().w(px(1.5)).h(px(16.0)).bg(theme.accent))
                    })
                    .child(SharedString::from(after))
                    .into_any_element()
            })
    }
}

fn prev_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.saturating_sub(1);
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

fn prev_word_boundary(s: &str, idx: usize) -> usize {
    let mut pos = idx.min(s.len());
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
    let mut pos = idx.min(s.len());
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
        let mut field = TextField::with_text("mac-mini.local:5900", false);
        field.select_all();
        assert_eq!(field.selection_range(), Some((0, 19)));
        field.insert_str("reid.local");
        assert_eq!(field.text(), "reid.local");
        assert_eq!(field.selection_range(), None);

        let word_start = prev_word_boundary(field.text(), field.text().len());
        assert_eq!(&field.text()[word_start..], "local");
        let prev_start = prev_word_boundary(field.text(), word_start);
        assert_eq!(prev_start, 0);
    }
}
