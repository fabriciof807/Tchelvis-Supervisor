use crate::tui::theme::Theme;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

pub fn render_markdown(input: &str, max_width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let width = max_width.max(12);
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut in_code_block = false;

    for raw_line in input.lines() {
        let trimmed = raw_line.trim_end();
        if trimmed.trim_start().starts_with("```") {
            in_code_block = !in_code_block;
            let fence_style = Style::default().fg(theme.muted);
            lines.push(Line::from(Span::styled(
                truncate_line(trimmed, width),
                fence_style,
            )));
            continue;
        }

        if in_code_block {
            let code_style = Style::default().fg(theme.info).bg(theme.surface);
            for chunk in wrap_plain(trimmed, width.saturating_sub(2)) {
                lines.push(Line::from(Span::styled(format!("  {chunk}"), code_style)));
            }
            continue;
        }

        let t = trimmed.trim_start();
        if t.is_empty() {
            lines.push(Line::from(""));
            continue;
        }

        if t == "---" || t == "***" || t == "___" {
            let rule = "─".repeat(width.min(40));
            lines.push(Line::from(Span::styled(
                rule,
                Style::default().fg(theme.border),
            )));
            continue;
        }

        if let Some(h) = t.strip_prefix("### ") {
            let style = Style::default().fg(theme.info).add_modifier(Modifier::BOLD);
            for chunk in wrap_plain(h, width) {
                lines.push(Line::from(Span::styled(chunk, style)));
            }
            continue;
        }
        if let Some(h) = t.strip_prefix("## ") {
            let style = Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD);
            for chunk in wrap_plain(h, width) {
                lines.push(Line::from(Span::styled(chunk, style)));
            }
            lines.push(Line::from(Span::styled(
                "─".repeat(width),
                Style::default().fg(theme.border),
            )));
            continue;
        }
        if let Some(h) = t.strip_prefix("# ") {
            let style = Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
            for chunk in wrap_plain(h, width) {
                lines.push(Line::from(Span::styled(chunk, style)));
            }
            continue;
        }

        if let Some(rest) = t
            .strip_prefix("- [x] ")
            .or_else(|| t.strip_prefix("- [X] "))
        {
            render_prefixed_inline(
                &mut lines,
                "✓ ",
                Style::default()
                    .fg(theme.success)
                    .add_modifier(Modifier::BOLD),
                rest,
                width,
                theme,
            );
            continue;
        }
        if let Some(rest) = t.strip_prefix("- [ ] ") {
            render_prefixed_inline(
                &mut lines,
                "☐ ",
                Style::default().fg(theme.warning),
                rest,
                width,
                theme,
            );
            continue;
        }
        if let Some(rest) = t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")) {
            render_prefixed_inline(
                &mut lines,
                "• ",
                Style::default().fg(theme.accent),
                rest,
                width,
                theme,
            );
            continue;
        }
        if let Some(rest) = t.strip_prefix("> ") {
            render_prefixed_inline(
                &mut lines,
                "│ ",
                Style::default().fg(theme.muted),
                rest,
                width,
                theme,
            );
            continue;
        }

        let base_style = Style::default().fg(theme.text);
        for chunk in wrap_plain(t, width) {
            lines.push(Line::from(parse_inline_spans(&chunk, base_style, theme)));
        }
    }

    lines
}

fn render_prefixed_inline(
    out: &mut Vec<Line<'static>>,
    prefix: &str,
    prefix_style: Style,
    text: &str,
    width: usize,
    theme: &Theme,
) {
    let prefix_len = prefix.chars().count();
    let body_width = width.saturating_sub(prefix_len).max(8);
    let base_style = Style::default().fg(theme.text);
    let indent = " ".repeat(prefix_len);
    for (idx, chunk) in wrap_plain(text, body_width).into_iter().enumerate() {
        let mut spans = Vec::new();
        if idx == 0 {
            spans.push(Span::styled(prefix.to_string(), prefix_style));
        } else {
            spans.push(Span::raw(indent.clone()));
        }
        spans.extend(parse_inline_spans(&chunk, base_style, theme));
        out.push(Line::from(spans));
    }
}

fn parse_inline_spans(text: &str, base_style: Style, theme: &Theme) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut buf = String::new();
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;

    while i < chars.len() {
        if chars[i] == '`' {
            if let Some(end) = chars[i + 1..].iter().position(|&c| c == '`') {
                if !buf.is_empty() {
                    spans.push(Span::styled(std::mem::take(&mut buf), base_style));
                }
                let code: String = chars[i + 1..i + 1 + end].iter().collect();
                spans.push(Span::styled(
                    code,
                    Style::default().fg(theme.warning).bg(theme.surface),
                ));
                i = i + 1 + end + 1;
                continue;
            }
        }
        if i + 1 < chars.len() && chars[i] == '*' && chars[i + 1] == '*' {
            if let Some(end) = chars[i + 2..]
                .windows(2)
                .position(|w| w[0] == '*' && w[1] == '*')
            {
                if !buf.is_empty() {
                    spans.push(Span::styled(std::mem::take(&mut buf), base_style));
                }
                let bold: String = chars[i + 2..i + 2 + end].iter().collect();
                spans.push(Span::styled(bold, base_style.add_modifier(Modifier::BOLD)));
                i = i + 2 + end + 2;
                continue;
            }
        }
        buf.push(chars[i]);
        i += 1;
    }

    if !buf.is_empty() {
        spans.push(Span::styled(buf, base_style));
    }
    if spans.is_empty() {
        spans.push(Span::raw(""));
    }
    spans
}

fn wrap_plain(text: &str, max_width: usize) -> Vec<String> {
    if text.is_empty() {
        return vec![String::new()];
    }
    let width = max_width.max(4);
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut cur_len = 0usize;

    for word in text.split_whitespace() {
        let wlen = word.chars().count();
        if cur_len == 0 {
            if wlen <= width {
                cur.push_str(word);
                cur_len = wlen;
            } else {
                for ch in word.chars() {
                    if cur_len >= width {
                        out.push(std::mem::take(&mut cur));
                        cur_len = 0;
                    }
                    cur.push(ch);
                    cur_len += 1;
                }
            }
        } else if cur_len + 1 + wlen <= width {
            cur.push(' ');
            cur.push_str(word);
            cur_len += 1 + wlen;
        } else {
            out.push(std::mem::take(&mut cur));
            cur.push_str(word);
            cur_len = wlen;
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn truncate_line(s: &str, max_width: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max_width {
        s.to_string()
    } else {
        chars[..max_width].iter().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_headings_checkboxes_code_and_inline_styles() {
        let theme = Theme::default();
        let md = "# Title\n## Section\n- [x] Done with **bold** and `code`\n- [ ] Todo\n```rust\nlet x = 1;\n```\n";
        let lines = render_markdown(md, 40, &theme);
        let plain: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
        assert!(plain.iter().any(|l| l == "Title"));
        assert!(plain.iter().any(|l| l == "Section"));
        assert!(plain
            .iter()
            .any(|l| l.contains("✓ Done with bold and code")));
        assert!(plain.iter().any(|l| l.contains("☐ Todo")));
        assert!(plain.iter().any(|l| l.contains("  let x = 1;")));
    }

    #[test]
    fn wraps_long_paragraphs_within_max_width() {
        let theme = Theme::default();
        let md =
            "This is a deliberately long paragraph that should wrap cleanly across multiple lines.";
        let lines = render_markdown(md, 24, &theme);
        assert!(lines.len() >= 3);
        for l in &lines {
            assert!(l.to_string().chars().count() <= 24);
        }
    }
}
