//! Lightweight single-line text input widget for modals and connection forms.

use gpui::{App, IntoElement, KeyDownEvent, SharedString, div, prelude::*, px};
use zeroize::Zeroize;

use crate::theme::Theme;

/// Mutable state for a single-line text field (zeroized on drop for password safety).
#[derive(Default)]
pub struct TextField {
    value: String,
    cursor: usize,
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
            masked,
        }
    }

    pub fn with_text(text: impl Into<String>, masked: bool) -> Self {
        let value = text.into();
        let cursor = value.len();
        Self {
            value,
            cursor,
            masked,
        }
    }

    pub fn text(&self) -> &str {
        &self.value
    }

    pub fn clear(&mut self) {
        self.value.zeroize();
        self.value.clear();
        self.cursor = 0;
    }

    /// Handle a GPUI `KeyDownEvent`. Returns `true` if the field consumed the event.
    pub fn handle_key_down(&mut self, event: &KeyDownEvent, cx: &mut App) -> bool {
        let key = event.keystroke.key.as_str();
        let mods = event.keystroke.modifiers;
        let primary = if cfg!(target_os = "macos") {
            mods.platform
        } else {
            mods.control
        };

        if primary {
            match key {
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
                "a" => {
                    self.cursor = self.value.len();
                    return true;
                }
                "backspace" => {
                    self.clear();
                    return true;
                }
                _ => return false,
            }
        }

        match key {
            "backspace" => {
                if self.cursor > 0 {
                    let prev = prev_char_boundary(&self.value, self.cursor);
                    self.value.drain(prev..self.cursor);
                    self.cursor = prev;
                }
                true
            }
            "delete" => {
                if self.cursor < self.value.len() {
                    let next = next_char_boundary(&self.value, self.cursor);
                    self.value.drain(self.cursor..next);
                }
                true
            }
            "left" => {
                if self.cursor > 0 {
                    self.cursor = prev_char_boundary(&self.value, self.cursor);
                }
                true
            }
            "right" => {
                if self.cursor < self.value.len() {
                    self.cursor = next_char_boundary(&self.value, self.cursor);
                }
                true
            }
            "home" => {
                self.cursor = 0;
                true
            }
            "end" => {
                self.cursor = self.value.len();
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

    fn insert_str(&mut self, s: &str) {
        self.value.insert_str(self.cursor, s);
        self.cursor += s.len();
    }

    /// Render the input box with active focus highlight and caret.
    pub fn render(
        &self,
        placeholder: &'static str,
        focused: bool,
        theme: &Theme,
    ) -> impl IntoElement {
        let display_before: String;
        let display_after: String;
        if self.masked {
            let before_chars = self.value[..self.cursor].chars().count();
            let after_chars = self.value[self.cursor..].chars().count();
            display_before = "•".repeat(before_chars);
            display_after = "•".repeat(after_chars);
        } else {
            display_before = self.value[..self.cursor].to_string();
            display_after = self.value[self.cursor..].to_string();
        }

        let is_empty = self.value.is_empty();
        let border_color = if focused { theme.accent } else { theme.border };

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
            } else {
                div()
                    .flex()
                    .items_center()
                    .text_color(theme.text_primary)
                    .child(SharedString::from(display_before))
                    .when(focused, |el| {
                        el.child(div().w(px(1.5)).h(px(16.0)).bg(theme.accent))
                    })
                    .child(SharedString::from(display_after))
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
