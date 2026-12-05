//! Visual primitives shared by every tab: chips, buttons and the global toast.

use super::theme::Theme;
use ratatui::style::{Modifier, Style};
use ratatui::text::Span;
use std::time::{Duration, Instant};

/// How long a toast stays visible.
pub const TOAST_TTL: Duration = Duration::from_secs(5);

/// Source of "now"; injected so expiry logic never calls `Instant::now()` directly.
pub type Clock = Box<dyn Fn() -> Instant>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ButtonKind {
    Success,
    Danger,
    Info,
}

/// A small highlighted label: accent foreground over a subtle background.
/// Returns the spans and their width in chars.
pub fn chip(text: &str, theme: &Theme) -> (Vec<Span<'static>>, u16) {
    let label = format!(" {text} ");
    let width = label.chars().count() as u16;
    let style = Style::default().fg(theme.accent).bg(theme.surface);
    (vec![Span::styled(label, style)], width)
}

/// A clickable action rendered as ` [key] label `. Returns the spans and their
/// width in chars.
pub fn button(
    key: &str,
    label: &str,
    kind: ButtonKind,
    theme: &Theme,
) -> (Vec<Span<'static>>, u16) {
    let color = match kind {
        ButtonKind::Success => theme.success,
        ButtonKind::Danger => theme.danger,
        ButtonKind::Info => theme.info,
    };
    let base = Style::default().fg(color).bg(theme.surface);
    let key_text = format!(" [{key}]");
    let label_text = format!(" {label} ");
    let width = (key_text.chars().count() + label_text.chars().count()) as u16;
    (
        vec![
            Span::styled(key_text, base.add_modifier(Modifier::BOLD)),
            Span::styled(label_text, base),
        ],
        width,
    )
}

/// A transient message shown right-aligned in the global footer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toast {
    pub text: String,
    expires_at: Instant,
}

impl Toast {
    pub fn new(text: impl Into<String>, now: Instant) -> Self {
        Self {
            text: text.into(),
            expires_at: now + TOAST_TTL,
        }
    }

    pub fn is_expired(&self, now: Instant) -> bool {
        now >= self.expires_at
    }
}

/// Test helper: fail if the rendered text contains emoji-presentation glyphs.
/// Allowed: `● ○ ◌ ✓ ✗ ▲ ⟳ ↺`.
#[cfg(test)]
pub fn assert_no_emoji(buffer_text: &str) {
    if let Some(c) = buffer_text.chars().find(|c| is_emoji(*c)) {
        panic!("emoji glyph {c:?} (U+{:04X}) in rendered text", c as u32);
    }
}

#[cfg(test)]
fn is_emoji(c: char) -> bool {
    matches!(
        c,
        '\u{1F000}'..='\u{1FAFF}' | '⏳' | '⌛' | '⚠' | '✅' | '❌'
    ) || c == '\u{FE0F}'
        || is_emoji_presentation(c)
}

/// Characters with the `Emoji_Presentation` property in the BMP ranges that the
/// TUI could plausibly emit (the astral planes are covered by the block range).
#[cfg(test)]
fn is_emoji_presentation(c: char) -> bool {
    matches!(
        c,
        '\u{231A}'..='\u{231B}'
            | '\u{23E9}'..='\u{23EC}'
            | '\u{23F0}'
            | '\u{23F3}'
            | '\u{25FD}'..='\u{25FE}'
            | '\u{2614}'..='\u{2615}'
            | '\u{2648}'..='\u{2653}'
            | '\u{267F}'
            | '\u{2693}'
            | '\u{26A1}'
            | '\u{26AA}'..='\u{26AB}'
            | '\u{26BD}'..='\u{26BE}'
            | '\u{26C4}'..='\u{26C5}'
            | '\u{26CE}'
            | '\u{26D4}'
            | '\u{26EA}'
            | '\u{26F2}'..='\u{26F3}'
            | '\u{26F5}'
            | '\u{26FA}'
            | '\u{26FD}'
            | '\u{2705}'
            | '\u{270A}'..='\u{270B}'
            | '\u{2728}'
            | '\u{274C}'
            | '\u{274E}'
            | '\u{2753}'..='\u{2755}'
            | '\u{2757}'
            | '\u{2795}'..='\u{2797}'
            | '\u{27B0}'
            | '\u{27BF}'
            | '\u{2B1B}'..='\u{2B1C}'
            | '\u{2B50}'
            | '\u{2B55}'
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assert_no_emoji_accepts_plain_status_glyphs() {
        assert_no_emoji("● ○ ◌ ✓ ✗ ▲ ⟳ ↺ │ ·");
    }

    #[test]
    #[should_panic(expected = "emoji glyph")]
    fn assert_no_emoji_rejects_hourglass() {
        assert_no_emoji("running ⏳");
    }

    #[test]
    #[should_panic(expected = "emoji glyph")]
    fn assert_no_emoji_rejects_astral_block() {
        assert_no_emoji("rocket \u{1F680}");
    }

    #[test]
    fn chip_and_button_report_their_char_width() {
        let theme = Theme::default();
        let (spans, w) = chip("ready", &theme);
        assert_eq!(w, 7);
        assert_eq!(
            spans
                .iter()
                .map(|s| s.content.chars().count())
                .sum::<usize>(),
            7
        );

        let (spans, w) = button("n", "New", ButtonKind::Success, &theme);
        assert_eq!(w, 9);
        assert_eq!(
            spans
                .iter()
                .map(|s| s.content.chars().count())
                .sum::<usize>(),
            9
        );
    }

    #[test]
    fn toast_expires_after_ttl() {
        let t0 = Instant::now();
        let toast = Toast::new("hi", t0);
        assert!(!toast.is_expired(t0 + Duration::from_millis(4999)));
        assert!(toast.is_expired(t0 + TOAST_TTL));
    }
}
