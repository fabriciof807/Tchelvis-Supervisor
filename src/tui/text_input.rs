use crate::tui::theme::Theme;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WrappedLine {
    pub text: String,
    pub start_char: usize,
    pub end_char: usize,
    pub soft_wrapped: bool,
}

#[derive(Debug, Clone, Default)]
pub struct TextInput {
    text: String,
    /// Cursor position as a Unicode scalar (`char`) index in `0..=self.char_len()`.
    cursor: usize,
    scroll_row: u16,
}

impl TextInput {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn scroll_row(&self) -> u16 {
        self.scroll_row
    }

    pub fn char_len(&self) -> usize {
        self.text.chars().count()
    }

    pub fn set_text(&mut self, text: impl Into<String>) {
        self.text = text.into();
        self.cursor = self.char_len();
        self.scroll_row = 0;
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
        self.scroll_row = 0;
    }

    pub fn take(&mut self) -> String {
        self.cursor = 0;
        self.scroll_row = 0;
        std::mem::take(&mut self.text)
    }

    fn byte_index_at(&self, char_idx: usize) -> usize {
        self.text
            .char_indices()
            .nth(char_idx)
            .map(|(b, _)| b)
            .unwrap_or(self.text.len())
    }

    pub fn insert_char(&mut self, c: char) {
        let byte_idx = self.byte_index_at(self.cursor);
        self.text.insert(byte_idx, c);
        self.cursor += 1;
    }

    pub fn insert_str(&mut self, s: &str) {
        let byte_idx = self.byte_index_at(self.cursor);
        self.text.insert_str(byte_idx, s);
        self.cursor += s.chars().count();
    }

    pub fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let end_byte = self.byte_index_at(self.cursor);
        let start_byte = self.byte_index_at(self.cursor - 1);
        self.text.replace_range(start_byte..end_byte, "");
        self.cursor -= 1;
    }

    pub fn delete(&mut self) {
        let len = self.char_len();
        if self.cursor >= len {
            return;
        }
        let start_byte = self.byte_index_at(self.cursor);
        let end_byte = self.byte_index_at(self.cursor + 1);
        self.text.replace_range(start_byte..end_byte, "");
    }

    pub fn move_left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    pub fn move_right(&mut self) {
        let len = self.char_len();
        if self.cursor < len {
            self.cursor += 1;
        }
    }

    pub fn move_to_start(&mut self) {
        self.cursor = 0;
    }

    pub fn move_to_end(&mut self) {
        self.cursor = self.char_len();
    }

    pub fn move_word_left(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let chars: Vec<char> = self.text.chars().collect();
        let mut idx = self.cursor;
        while idx > 0 && chars[idx - 1].is_whitespace() {
            idx -= 1;
        }
        while idx > 0 && !chars[idx - 1].is_whitespace() {
            idx -= 1;
        }
        self.cursor = idx;
    }

    pub fn move_word_right(&mut self) {
        let chars: Vec<char> = self.text.chars().collect();
        let len = chars.len();
        let mut idx = self.cursor;
        while idx < len && !chars[idx].is_whitespace() {
            idx += 1;
        }
        while idx < len && chars[idx].is_whitespace() {
            idx += 1;
        }
        self.cursor = idx;
    }

    /// Effective wrapping width: reserves 1 column so the cursor cell never overflows.
    fn wrap_width(inner_width: usize) -> usize {
        inner_width.saturating_sub(1).max(1)
    }

    pub fn wrapped_lines(&self, inner_width: usize) -> Vec<WrappedLine> {
        let width = Self::wrap_width(inner_width);
        let chars: Vec<char> = self.text.chars().collect();
        let mut out = Vec::new();
        let mut logical_start = 0usize;

        while logical_start <= chars.len() {
            let logical_end = chars[logical_start..]
                .iter()
                .position(|&c| c == '\n')
                .map(|rel| logical_start + rel)
                .unwrap_or(chars.len());

            if logical_start == logical_end {
                out.push(WrappedLine {
                    text: String::new(),
                    start_char: logical_start,
                    end_char: logical_start,
                    soft_wrapped: false,
                });
            } else {
                let mut pos = logical_start;
                while pos < logical_end {
                    let remaining = logical_end - pos;
                    if remaining <= width {
                        let s: String = chars[pos..logical_end].iter().collect();
                        out.push(WrappedLine {
                            text: s,
                            start_char: pos,
                            end_char: logical_end,
                            soft_wrapped: false,
                        });
                        pos = logical_end;
                    } else {
                        let hard_end = pos + width;
                        // Prefer breaking right after the last space inside the chunk.
                        let split_at = chars[pos..hard_end]
                            .iter()
                            .rposition(|&c| c == ' ')
                            .map(|rel| pos + rel + 1)
                            .filter(|&idx| idx > pos)
                            .unwrap_or(hard_end);
                        let s: String = chars[pos..split_at].iter().collect();
                        out.push(WrappedLine {
                            text: s,
                            start_char: pos,
                            end_char: split_at,
                            soft_wrapped: true,
                        });
                        pos = split_at;
                    }
                }
            }

            if logical_end == chars.len() {
                break;
            }
            logical_start = logical_end + 1;
        }

        if out.is_empty() {
            out.push(WrappedLine {
                text: String::new(),
                start_char: 0,
                end_char: 0,
                soft_wrapped: false,
            });
        }
        out
    }

    /// Returns `(visual_row, visual_col)` for the current cursor position.
    pub fn cursor_visual_pos(&self, inner_width: usize) -> (usize, usize) {
        let lines = self.wrapped_lines(inner_width);
        for (row, line) in lines.iter().enumerate() {
            if line.soft_wrapped {
                if self.cursor >= line.start_char && self.cursor < line.end_char {
                    return (row, self.cursor - line.start_char);
                }
            } else if self.cursor >= line.start_char && self.cursor <= line.end_char {
                return (row, self.cursor - line.start_char);
            }
        }
        let last_row = lines.len().saturating_sub(1);
        let last_col = lines
            .last()
            .map(|l| l.end_char.saturating_sub(l.start_char))
            .unwrap_or(0);
        (last_row, last_col)
    }

    pub fn move_home(&mut self, inner_width: usize) {
        let lines = self.wrapped_lines(inner_width);
        let (row, _) = self.cursor_visual_pos(inner_width);
        if let Some(line) = lines.get(row) {
            self.cursor = line.start_char;
        }
    }

    pub fn move_end(&mut self, inner_width: usize) {
        let lines = self.wrapped_lines(inner_width);
        let (row, _) = self.cursor_visual_pos(inner_width);
        if let Some(line) = lines.get(row) {
            if line.soft_wrapped && line.end_char > line.start_char {
                self.cursor = line.end_char - 1;
            } else {
                self.cursor = line.end_char;
            }
        }
    }

    pub fn move_up(&mut self, inner_width: usize) {
        let lines = self.wrapped_lines(inner_width);
        let (row, col) = self.cursor_visual_pos(inner_width);
        if row == 0 {
            return;
        }
        let target = &lines[row - 1];
        let max_col = if target.soft_wrapped {
            target
                .end_char
                .saturating_sub(target.start_char)
                .saturating_sub(1)
        } else {
            target.end_char.saturating_sub(target.start_char)
        };
        self.cursor = target.start_char + col.min(max_col);
    }

    pub fn move_down(&mut self, inner_width: usize) {
        let lines = self.wrapped_lines(inner_width);
        let (row, col) = self.cursor_visual_pos(inner_width);
        if row + 1 >= lines.len() {
            return;
        }
        let target = &lines[row + 1];
        let max_col = if target.soft_wrapped {
            target
                .end_char
                .saturating_sub(target.start_char)
                .saturating_sub(1)
        } else {
            target.end_char.saturating_sub(target.start_char)
        };
        self.cursor = target.start_char + col.min(max_col);
    }

    /// Maps a mouse click at `(rel_col, rel_row)` inside the text area to the exact cursor index.
    pub fn click_at(&mut self, rel_col: u16, rel_row: u16, inner_width: usize) {
        let lines = self.wrapped_lines(inner_width);
        let visual_row =
            (self.scroll_row as usize + rel_row as usize).min(lines.len().saturating_sub(1));
        if let Some(line) = lines.get(visual_row) {
            let line_len = line.end_char.saturating_sub(line.start_char);
            let max_col = if line.soft_wrapped {
                line_len.saturating_sub(1)
            } else {
                line_len
            };
            self.cursor = line.start_char + (rel_col as usize).min(max_col);
        }
    }

    pub fn desired_box_height(&self, inner_width: usize, max_visible_rows: u16) -> u16 {
        let count = self.wrapped_lines(inner_width).len() as u16;
        count.clamp(1, max_visible_rows.max(1)) + 2
    }

    pub fn ensure_cursor_visible(&mut self, inner_width: usize, visible_rows: usize) {
        let rows = visible_rows.max(1);
        let (cursor_row, _) = self.cursor_visual_pos(inner_width);
        let top = self.scroll_row as usize;
        if cursor_row < top {
            self.scroll_row = cursor_row as u16;
        } else if cursor_row >= top + rows {
            self.scroll_row = (cursor_row + 1 - rows) as u16;
        }
    }

    /// Handles a key event in editing mode. Returns `true` if the key was consumed.
    /// Does not consume plain `Enter` or `Esc` (caller decides submit/exit).
    pub fn handle_key(&mut self, key: KeyEvent, inner_width: usize) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);

        match key.code {
            KeyCode::Enter if shift || alt => {
                self.insert_char('\n');
                true
            }
            KeyCode::Char('j') if ctrl => {
                self.insert_char('\n');
                true
            }
            KeyCode::Backspace => {
                self.backspace();
                true
            }
            KeyCode::Delete => {
                self.delete();
                true
            }
            KeyCode::Left if ctrl => {
                self.move_word_left();
                true
            }
            KeyCode::Right if ctrl => {
                self.move_word_right();
                true
            }
            KeyCode::Left => {
                self.move_left();
                true
            }
            KeyCode::Right => {
                self.move_right();
                true
            }
            KeyCode::Up => {
                self.move_up(inner_width);
                true
            }
            KeyCode::Down => {
                self.move_down(inner_width);
                true
            }
            KeyCode::Home if ctrl => {
                self.move_to_start();
                true
            }
            KeyCode::End if ctrl => {
                self.move_to_end();
                true
            }
            KeyCode::Home => {
                self.move_home(inner_width);
                true
            }
            KeyCode::End => {
                self.move_end(inner_width);
                true
            }
            KeyCode::Char('a') if ctrl => {
                self.move_home(inner_width);
                true
            }
            KeyCode::Char('e') if ctrl => {
                self.move_end(inner_width);
                true
            }
            KeyCode::Char('u') if ctrl => {
                // Delete from cursor to start of buffer
                let byte_idx = self.byte_index_at(self.cursor);
                self.text.replace_range(..byte_idx, "");
                self.cursor = 0;
                true
            }
            KeyCode::Char(c) if !ctrl && !alt => {
                self.insert_char(c);
                true
            }
            _ => false,
        }
    }

    pub fn render_lines(
        &mut self,
        inner_width: usize,
        visible_rows: usize,
        focused: bool,
        placeholder: &str,
        theme: &Theme,
    ) -> Vec<Line<'static>> {
        if self.text.is_empty() && !focused {
            return vec![Line::from(Span::styled(
                placeholder.to_string(),
                Style::default().fg(theme.muted),
            ))];
        }

        self.ensure_cursor_visible(inner_width, visible_rows);
        let lines = self.wrapped_lines(inner_width);
        let (cursor_row, cursor_col) = self.cursor_visual_pos(inner_width);

        let start = self.scroll_row as usize;
        let end = (start + visible_rows.max(1)).min(lines.len());
        let text_style = Style::default().fg(theme.text);
        let cursor_style = Style::default()
            .fg(theme.accent_fg)
            .bg(theme.accent)
            .add_modifier(Modifier::BOLD);

        let mut rendered = Vec::with_capacity(end.saturating_sub(start));
        for (idx, wline) in lines.iter().enumerate().take(end).skip(start) {
            if focused && idx == cursor_row {
                let chars: Vec<char> = wline.text.chars().collect();
                let col = cursor_col.min(chars.len());
                let before: String = chars[..col].iter().collect();
                let mut spans = Vec::new();
                if !before.is_empty() {
                    spans.push(Span::styled(before, text_style));
                }
                if col < chars.len() {
                    spans.push(Span::styled(chars[col].to_string(), cursor_style));
                    let after: String = chars[col + 1..].iter().collect();
                    if !after.is_empty() {
                        spans.push(Span::styled(after, text_style));
                    }
                } else {
                    spans.push(Span::styled(" ".to_string(), cursor_style));
                }
                rendered.push(Line::from(spans));
            } else {
                rendered.push(Line::from(Span::styled(wline.text.clone(), text_style)));
            }
        }
        rendered
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8_insert_backspace_delete_and_cursor_navigation() {
        let mut input = TextInput::new();
        input.set_text("ação");
        assert_eq!(input.cursor(), 4);

        input.move_left();
        input.move_left();
        assert_eq!(input.cursor(), 2); // before 'ã'

        input.insert_char('X');
        assert_eq!(input.text(), "açXão");
        assert_eq!(input.cursor(), 3);

        input.backspace();
        assert_eq!(input.text(), "ação");
        assert_eq!(input.cursor(), 2);

        input.delete();
        assert_eq!(input.text(), "aço");
        assert_eq!(input.cursor(), 2);
    }

    #[test]
    fn home_end_and_word_navigation_work() {
        let mut input = TextInput::new();
        input.set_text("corrigir texto longo");

        input.move_home(80);
        assert_eq!(input.cursor(), 0);

        input.move_end(80);
        assert_eq!(input.cursor(), 20);

        input.move_word_left();
        assert_eq!(input.cursor(), 15); // "longo"
        input.move_word_left();
        assert_eq!(input.cursor(), 9); // "texto"

        input.move_word_right();
        assert_eq!(input.cursor(), 15);
    }

    #[test]
    fn soft_wrap_grows_height_and_supports_up_down_home_end() {
        let mut input = TextInput::new();
        input.set_text("um dois tres quatro cinco");
        // inner_width = 11 -> wrap_width = 10
        let lines = input.wrapped_lines(11);
        assert!(
            lines.len() >= 3,
            "expected >=3 wrapped lines, got {lines:?}"
        );
        assert!(input.desired_box_height(11, 6) >= 5);

        // Cursor starts at end of last line
        let (last_row, _) = input.cursor_visual_pos(11);
        assert_eq!(last_row, lines.len() - 1);

        input.move_home(11);
        let (row_after_home, col_after_home) = input.cursor_visual_pos(11);
        assert_eq!(row_after_home, last_row);
        assert_eq!(col_after_home, 0);

        input.move_up(11);
        let (row_after_up, _) = input.cursor_visual_pos(11);
        assert_eq!(row_after_up, last_row - 1);

        input.move_down(11);
        let (row_after_down, _) = input.cursor_visual_pos(11);
        assert_eq!(row_after_down, last_row);
    }

    #[test]
    fn mouse_click_positions_cursor_on_wrapped_lines() {
        let mut input = TextInput::new();
        input.set_text("primeira linha\nsegunda linha");
        let lines = input.wrapped_lines(40);
        assert_eq!(lines.len(), 2);

        // Click on row 0, col 4 -> "prim|eira"
        input.click_at(4, 0, 40);
        assert_eq!(input.cursor(), 4);
        input.insert_char('!');
        assert_eq!(input.text(), "prim!eira linha\nsegunda linha");

        // Click on row 1, col 2 -> "se|gunda"
        input.click_at(2, 1, 40);
        input.insert_char('?');
        assert_eq!(input.text(), "prim!eira linha\nse?gunda linha");
    }

    #[test]
    fn shift_enter_inserts_newline_and_plain_enter_is_not_consumed() {
        let mut input = TextInput::new();
        input.set_text("ab");
        input.move_left();

        let consumed = input.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT), 40);
        assert!(consumed);
        assert_eq!(input.text(), "a\nb");

        let plain = input.handle_key(KeyEvent::from(KeyCode::Enter), 40);
        assert!(!plain);
    }
}
