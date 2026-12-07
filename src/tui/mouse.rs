use anyhow::Result;
use base64::Engine as _;
use ratatui::layout::Rect;
use std::io::Write as _;
use std::process::{Command, Stdio};

/// A clickable action. One variant group per tab; each action has an
/// equivalent key and both paths go through the tab's `handle_action`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionId {
    Board(crate::tui::board::BoardAction),
    Loops(crate::tui::workflows::LoopAction),
    Assistant(crate::tui::assistant::AssistantUiAction),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HitTarget {
    TopTab(usize),
    SubTab(usize),
    ListRow(usize),
    ProjectTab(usize),
    Action(ActionId),
    AssistantInput(Rect),
    /// Footer notice about pending assistant actions (outside the Assistant tab).
    PendingNotice,
    ToggleMouse,
    CycleTheme,
    CopySelected,
}

#[derive(Debug, Default, Clone)]
pub struct HitMap {
    entries: Vec<(Rect, HitTarget)>,
}

impl HitMap {
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    pub fn push(&mut self, rect: Rect, target: HitTarget) {
        if rect.width > 0 && rect.height > 0 {
            self.entries.push((rect, target));
        }
    }

    /// Every `HitTarget::Action` registered by the last render.
    #[cfg(test)]
    pub fn actions(&self) -> Vec<ActionId> {
        self.entries
            .iter()
            .filter_map(|(_, t)| match t {
                HitTarget::Action(id) => Some(*id),
                _ => None,
            })
            .collect()
    }

    pub fn hit_test(&self, col: u16, row: u16) -> Option<&HitTarget> {
        self.entries.iter().rev().find_map(|(r, target)| {
            let in_x = col >= r.x && col < r.x.saturating_add(r.width);
            let in_y = row >= r.y && row < r.y.saturating_add(r.height);
            if in_x && in_y {
                Some(target)
            } else {
                None
            }
        })
    }
}

pub fn encode_osc52(text: &str) -> String {
    let b64 = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
    format!("\x1b]52;c;{b64}\x07")
}

pub fn copy_to_clipboard(text: &str) -> Result<&'static str> {
    let seq = encode_osc52(text);
    let mut stdout = std::io::stdout();
    let _ = stdout.write_all(seq.as_bytes());
    let _ = stdout.flush();

    if try_pipe_clipboard("wl-copy", &[], text) {
        return Ok("wl-copy + OSC52");
    }
    if try_pipe_clipboard("xclip", &["-selection", "clipboard"], text) {
        return Ok("xclip + OSC52");
    }
    Ok("OSC52")
}

fn try_pipe_clipboard(bin: &str, args: &[&str], text: &str) -> bool {
    let Ok(mut child) = Command::new(bin)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(text.as_bytes());
    }
    child.wait().is_ok_and(|st| st.success())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hit_map_returns_topmost_matching_target() {
        let mut map = HitMap::default();
        map.push(Rect::new(0, 0, 20, 5), HitTarget::SubTab(0));
        map.push(Rect::new(5, 1, 8, 2), HitTarget::ToggleMouse);

        assert_eq!(map.hit_test(1, 0), Some(&HitTarget::SubTab(0)));
        assert_eq!(map.hit_test(6, 1), Some(&HitTarget::ToggleMouse));
        assert_eq!(map.hit_test(25, 0), None);
    }

    #[test]
    fn encode_osc52_formats_base64_sequence() {
        assert_eq!(encode_osc52("ui/01"), "\x1b]52;c;dWkvMDE=\x07");
    }
}
