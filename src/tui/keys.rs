//! Single source of truth for keybindings: feeds the `?` window and the hint lines.

use super::theme::Theme;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use ratatui::Frame;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyEntry {
    pub key: String,
    pub desc: String,
    /// Short label for the footer hint line; `None` keeps the entry out of it.
    pub hint: Option<String>,
    pub available: bool,
    pub reason: Option<String>,
}

impl KeyEntry {
    pub fn new(key: &str, desc: &str) -> Self {
        Self {
            key: key.to_string(),
            desc: desc.to_string(),
            hint: None,
            available: true,
            reason: None,
        }
    }

    pub fn hint(mut self, label: &str) -> Self {
        self.hint = Some(label.to_string());
        self
    }

    pub fn unavailable_if(mut self, cond: bool, reason: &str) -> Self {
        if cond {
            self.available = false;
            self.reason = Some(reason.to_string());
        }
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeySection {
    pub title: String,
    pub entries: Vec<KeyEntry>,
}

impl KeySection {
    pub fn new(title: &str, entries: Vec<KeyEntry>) -> Self {
        Self {
            title: title.to_string(),
            entries,
        }
    }
}

/// What the current screen contributes: its name and its own sections.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyContext {
    pub screen: String,
    pub tab_sections: Vec<KeySection>,
}

/// `Global` section followed by the screen's sections.
pub fn keybindings(ctx: KeyContext) -> Vec<KeySection> {
    let global = KeySection::new(
        "Global",
        vec![
            KeyEntry::new("F1-F3 / Alt+1-3 / [ ]", "Switch top tab"),
            KeyEntry::new("1 2 3", "Switch top tab (outside Loops)"),
            KeyEntry::new("T", "Cycle theme"),
            KeyEntry::new("M", "Toggle mouse capture"),
            KeyEntry::new("y", "Copy selected item"),
            KeyEntry::new("?", "This window"),
            KeyEntry::new("q", "Quit"),
        ],
    );
    let mut out = vec![global];
    out.extend(ctx.tab_sections);
    out
}

/// `[key] hint` for every entry that has a hint, in order.
pub fn hint_line(sections: &[KeySection]) -> String {
    sections
        .iter()
        .flat_map(|s| s.entries.iter())
        .filter_map(|e| e.hint.as_ref().map(|h| format!("[{}] {h}", e.key)))
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn render_lines(sections: &[KeySection], theme: &Theme) -> Vec<Line<'static>> {
    let key_w = sections
        .iter()
        .flat_map(|s| s.entries.iter())
        .map(|e| e.key.chars().count())
        .max()
        .unwrap_or(0);
    let mut lines = Vec::new();
    for (i, section) in sections.iter().enumerate() {
        if i > 0 {
            lines.push(Line::raw(""));
        }
        lines.push(Line::from(Span::styled(
            section.title.clone(),
            Style::default().fg(theme.info).add_modifier(Modifier::BOLD),
        )));
        for e in &section.entries {
            let pad = " ".repeat(key_w - e.key.chars().count());
            let (key_style, desc_style) = if e.available {
                (
                    Style::default()
                        .fg(theme.accent)
                        .add_modifier(Modifier::BOLD),
                    Style::default().fg(theme.text),
                )
            } else {
                (
                    Style::default().fg(theme.muted),
                    Style::default().fg(theme.muted),
                )
            };
            let mut spans = vec![
                Span::styled(format!("  {}{pad}  ", e.key), key_style),
                Span::styled(e.desc.clone(), desc_style),
            ];
            if let Some(reason) = &e.reason {
                spans.push(Span::styled(
                    format!("  ({reason})"),
                    Style::default().fg(theme.muted),
                ));
            }
            lines.push(Line::from(spans));
        }
    }
    lines
}

/// Draws the centered `Keybindings — <screen>` window. `scroll` is clamped to the content.
pub fn render_modal(
    frame: &mut Frame,
    screen: &str,
    sections: &[KeySection],
    scroll: &mut u16,
    theme: &Theme,
) {
    let area = frame.area();
    let w = (area.width * 7 / 10).clamp(40.min(area.width), area.width);
    let h = (area.height * 8 / 10).clamp(8.min(area.height), area.height);
    let popup = Rect::new(
        area.x + (area.width - w) / 2,
        area.y + (area.height - h) / 2,
        w,
        h,
    );
    let lines = render_lines(sections, theme);
    let inner_h = h.saturating_sub(2);
    let max_scroll = (lines.len() as u16).saturating_sub(inner_h);
    *scroll = (*scroll).min(max_scroll);

    frame.render_widget(Clear, popup);
    let block = Block::default()
        .title(format!(" Keybindings — {screen} "))
        .title_bottom(" [?/Esc/q] Close  [j/k PgUp/PgDn] Scroll ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(theme.border_focus))
        .style(Style::default().bg(theme.bg));
    frame.render_widget(
        Paragraph::new(lines).block(block).scroll((*scroll, 0)),
        popup,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keybindings_prepends_global_section() {
        let ctx = KeyContext {
            screen: "X".into(),
            tab_sections: vec![KeySection::new("Tab", vec![KeyEntry::new("n", "New")])],
        };
        let s = keybindings(ctx);
        assert_eq!(s[0].title, "Global");
        assert_eq!(s[1].title, "Tab");
        assert!(s[0].entries.iter().any(|e| e.key == "?"));
    }

    #[test]
    fn hint_line_uses_only_entries_with_hints() {
        let s = vec![KeySection::new(
            "T",
            vec![
                KeyEntry::new("r", "Sync").hint("Sync"),
                KeyEntry::new("j/k", "Move"),
                KeyEntry::new("n", "New ticket").hint("New"),
            ],
        )];
        assert_eq!(hint_line(&s), "[r] Sync [n] New");
    }
}
