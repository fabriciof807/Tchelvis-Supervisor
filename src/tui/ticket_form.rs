//! Multi-field ticket form shared by the Board's "new ticket" modal.

use crate::tui::text_input::TextInput;
use crate::tui::theme::Theme;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use std::path::PathBuf;

/// Inner width used for cursor movement inside the form's text fields.
const FIELD_WIDTH: usize = 60;
const BRIEFING_ROWS: usize = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormField {
    Title,
    Feature,
    Loop,
    BlockedBy,
    Priority,
    Files,
    GateCmds,
    Briefing,
}

impl FormField {
    const NEW_ORDER: [FormField; 5] = [
        FormField::Title,
        FormField::Feature,
        FormField::Loop,
        FormField::BlockedBy,
        FormField::Briefing,
    ];
    /// Feature is read-only when editing, so it is not focusable.
    const EDIT_ORDER: [FormField; 7] = [
        FormField::Title,
        FormField::Loop,
        FormField::Priority,
        FormField::BlockedBy,
        FormField::Files,
        FormField::GateCmds,
        FormField::Briefing,
    ];

    fn label(self) -> &'static str {
        match self {
            FormField::Title => "Title *",
            FormField::Feature => "Feature",
            FormField::Loop => "Loop",
            FormField::BlockedBy => "Blocked by",
            FormField::Priority => "Priority",
            FormField::Files => "Files (one per line)",
            FormField::GateCmds => "Gate cmds (one per line)",
            FormField::Briefing => "Briefing",
        }
    }
}

/// What the owner of the form must do after a key press.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormOutcome {
    Continue,
    Cancel,
    Submit,
}

/// Validated form content, ready to be persisted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TicketDraft {
    pub title: String,
    pub feature: String,
    /// `None` = use the default loop.
    pub workflow: Option<String>,
    pub blocked_by: Vec<String>,
    pub briefing: String,
    pub priority: String,
    pub files: Vec<String>,
    pub gate_cmds: Vec<String>,
}

/// Read-only data and identity of the ticket being edited.
#[derive(Debug, Clone)]
struct EditTarget {
    id: String,
    /// Feature as stored on the ticket (may be empty for General tickets).
    feature: String,
}

#[derive(Debug, Clone)]
pub struct TicketForm {
    title: TextInput,
    feature: TextInput,
    loops: Vec<String>,
    /// `None` = default loop; `Some(i)` indexes `loops`.
    loop_choice: Option<usize>,
    blocked_by: TextInput,
    briefing: TextInput,
    priority: TextInput,
    files: TextInput,
    gate_cmds: TextInput,
    edit: Option<EditTarget>,
    focus: FormField,
    existing_ids: Vec<String>,
    pub error: Option<String>,
    /// Temp file handed to `$EDITOR` for the Briefing field.
    pub editor_path: Option<PathBuf>,
    /// Set when `Ctrl+G` asks the owner to launch `$EDITOR` on this path.
    pub editor_request: Option<PathBuf>,
}

impl PartialEq for TicketForm {
    fn eq(&self, other: &Self) -> bool {
        self.title.text() == other.title.text()
            && self.feature.text() == other.feature.text()
            && self.loop_choice == other.loop_choice
            && self.blocked_by.text() == other.blocked_by.text()
            && self.briefing.text() == other.briefing.text()
            && self.priority.text() == other.priority.text()
            && self.files.text() == other.files.text()
            && self.gate_cmds.text() == other.gate_cmds.text()
            && self.editing_id() == other.editing_id()
            && self.focus == other.focus
    }
}

impl Eq for TicketForm {}

impl TicketForm {
    pub fn new(loops: Vec<String>, existing_ids: Vec<String>) -> Self {
        let mut feature = TextInput::new();
        feature.set_text("general");
        Self {
            title: TextInput::new(),
            feature,
            loops,
            loop_choice: None,
            blocked_by: TextInput::new(),
            briefing: TextInput::new(),
            priority: TextInput::new(),
            files: TextInput::new(),
            gate_cmds: TextInput::new(),
            edit: None,
            focus: FormField::Title,
            existing_ids,
            error: None,
            editor_path: None,
            editor_request: None,
        }
    }

    /// Form pre-filled from an existing ticket. `existing_ids` must not
    /// contain the ticket itself.
    pub fn for_edit(
        ticket: &crate::tickets::TicketRecord,
        mut loops: Vec<String>,
        existing_ids: Vec<String>,
    ) -> Self {
        if let Some(wf) = ticket.workflow.as_ref().filter(|w| !w.is_empty()) {
            if !loops.contains(wf) {
                loops.push(wf.clone());
            }
        }
        let mut form = Self::new(loops, existing_ids);
        form.title.set_text(ticket.title.clone());
        form.feature.set_text(ticket.feature.clone());
        form.loop_choice = ticket
            .workflow
            .as_ref()
            .and_then(|wf| form.loops.iter().position(|l| l == wf));
        form.priority.set_text(ticket.priority.clone());
        form.blocked_by.set_text(ticket.blocked_by.join(", "));
        form.files.set_text(ticket.files.join("\n"));
        form.gate_cmds.set_text(ticket.gate_cmds.join("\n"));
        form.briefing
            .set_text(ticket.briefing_md.trim_end().to_string());
        form.edit = Some(EditTarget {
            id: ticket.id.clone(),
            feature: ticket.feature.clone(),
        });
        form
    }

    pub fn editing_id(&self) -> Option<&str> {
        self.edit.as_ref().map(|e| e.id.as_str())
    }

    fn order(&self) -> &'static [FormField] {
        if self.edit.is_some() {
            &FormField::EDIT_ORDER
        } else {
            &FormField::NEW_ORDER
        }
    }

    pub fn focus(&self) -> FormField {
        self.focus
    }

    pub fn title(&self) -> &str {
        self.title.text()
    }

    pub fn briefing(&self) -> &str {
        self.briefing.text()
    }

    pub fn set_briefing(&mut self, text: impl Into<String>) {
        self.briefing.set_text(text);
    }

    pub fn loop_choice(&self) -> Option<&str> {
        self.loop_choice
            .and_then(|i| self.loops.get(i))
            .map(String::as_str)
    }

    fn move_focus(&mut self, delta: isize) {
        let order = self.order();
        let n = order.len() as isize;
        let cur = order.iter().position(|f| *f == self.focus).unwrap_or(0);
        let next = (cur as isize + delta).rem_euclid(n) as usize;
        self.focus = order[next];
    }

    fn cycle_loop(&mut self, forward: bool) {
        // Slots: default (None) followed by every known loop.
        let slots = self.loops.len() + 1;
        let cur = self.loop_choice.map(|i| i + 1).unwrap_or(0);
        let next = if forward {
            (cur + 1) % slots
        } else {
            (cur + slots - 1) % slots
        };
        self.loop_choice = next.checked_sub(1);
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> FormOutcome {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => return FormOutcome::Cancel,
            KeyCode::Char('s') if ctrl => return FormOutcome::Submit,
            KeyCode::Tab => {
                self.move_focus(1);
                return FormOutcome::Continue;
            }
            KeyCode::BackTab => {
                self.move_focus(-1);
                return FormOutcome::Continue;
            }
            KeyCode::Char('g') if ctrl => {
                if self.focus == FormField::Briefing {
                    self.request_editor();
                }
                return FormOutcome::Continue;
            }
            _ => {}
        }
        self.error = None;
        match self.focus {
            FormField::Loop => match key.code {
                KeyCode::Left | KeyCode::Up => self.cycle_loop(false),
                KeyCode::Right | KeyCode::Down | KeyCode::Char(' ') => self.cycle_loop(true),
                KeyCode::Enter => self.move_focus(1),
                _ => {}
            },
            FormField::Briefing => {
                self.briefing.handle_key(key, FIELD_WIDTH);
            }
            FormField::Files => {
                self.files.handle_key(key, FIELD_WIDTH);
            }
            FormField::GateCmds => {
                self.gate_cmds.handle_key(key, FIELD_WIDTH);
            }
            field => {
                if key.code == KeyCode::Enter && !key.modifiers.contains(KeyModifiers::SHIFT) {
                    self.move_focus(1);
                    return FormOutcome::Continue;
                }
                let multiline = matches!(key.code, KeyCode::Enter)
                    || matches!(key.code, KeyCode::Char('j') if ctrl)
                    || matches!(key.code, KeyCode::Up | KeyCode::Down);
                if multiline {
                    return FormOutcome::Continue;
                }
                let input = match field {
                    FormField::Title => &mut self.title,
                    FormField::Feature => &mut self.feature,
                    FormField::Priority => &mut self.priority,
                    _ => &mut self.blocked_by,
                };
                input.handle_key(key, FIELD_WIDTH);
            }
        }
        FormOutcome::Continue
    }

    fn request_editor(&mut self) {
        let path = std::env::temp_dir().join(format!(
            "tchelvis-ticket-briefing-{}-{}.md",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0)
        ));
        match std::fs::write(&path, self.briefing.text()) {
            Ok(()) => {
                self.editor_path = Some(path.clone());
                self.editor_request = Some(path);
            }
            Err(e) => self.error = Some(format!("Could not prepare editor file: {e}")),
        }
    }

    /// Loads the edited temp file back into the Briefing field.
    pub fn finish_editor(&mut self, ok: bool) -> Result<(), String> {
        let Some(path) = self.editor_path.take() else {
            return Ok(());
        };
        if !ok {
            let _ = std::fs::remove_file(&path);
            return Err("Editor failed".to_string());
        }
        let res = std::fs::read_to_string(&path)
            .map(|c| self.briefing.set_text(c.trim_end_matches('\n').to_string()))
            .map_err(|e| format!("Could not read editor file: {e}"));
        let _ = std::fs::remove_file(&path);
        res
    }

    /// Validates every field; on failure the error is stored inline and the
    /// offending field is focused.
    pub fn validate(&mut self) -> Option<TicketDraft> {
        let title = self.title.text().trim().to_string();
        if title.is_empty() {
            return self.fail(FormField::Title, "Title is required");
        }
        let feature = match &self.edit {
            Some(target) => target.feature.clone(),
            None => self.feature.text().trim().to_string(),
        };
        let feature = if feature.is_empty() && self.edit.is_none() {
            "general".to_string()
        } else {
            feature
        };
        if feature.contains('/') || feature.contains(char::is_whitespace) || feature.contains("..")
        {
            return self.fail(
                FormField::Feature,
                "Feature must not contain spaces, '/' or '..'",
            );
        }
        let mut blocked_by = Vec::new();
        for raw in self.blocked_by.text().split(',') {
            let raw = raw.trim();
            if raw.is_empty() {
                continue;
            }
            match self.resolve_id(raw) {
                Ok(id) if Some(id.as_str()) == self.editing_id() => {
                    return self.fail(FormField::BlockedBy, "A ticket cannot block itself");
                }
                Ok(id) => {
                    if !blocked_by.contains(&id) {
                        blocked_by.push(id);
                    }
                }
                Err(msg) => return self.fail(FormField::BlockedBy, &msg),
            }
        }
        Some(TicketDraft {
            title,
            feature,
            workflow: self.loop_choice().map(str::to_string),
            blocked_by,
            briefing: self.briefing.text().trim_end().to_string(),
            priority: match self.priority.text().trim() {
                "" => "normal".to_string(),
                p => p.to_string(),
            },
            files: split_lines(self.files.text()),
            gate_cmds: split_lines(self.gate_cmds.text()),
        })
    }

    fn fail(&mut self, field: FormField, msg: &str) -> Option<TicketDraft> {
        self.focus = field;
        self.error = Some(msg.to_string());
        None
    }

    /// Accepts a full ticket id or a local id (the part after the last `/`).
    fn resolve_id(&self, raw: &str) -> Result<String, String> {
        if self.existing_ids.iter().any(|id| id == raw) {
            return Ok(raw.to_string());
        }
        let matches: Vec<&String> = self
            .existing_ids
            .iter()
            .filter(|id| id.rsplit_once('/').map(|(_, l)| l).unwrap_or(id) == raw)
            .collect();
        match matches.as_slice() {
            [one] => Ok((*one).clone()),
            [] => Err(format!("Unknown ticket: {raw}")),
            _ => Err(format!("Ambiguous ticket id: {raw} (use the full id)")),
        }
    }

    pub fn render_lines(&mut self, inner_width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let focus = self.focus;
        let label_line = |field: FormField| {
            let style = if field == focus {
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme.muted)
            };
            Line::from(Span::styled(field.label().to_string(), style))
        };
        let width = inner_width.max(2);
        let mut out = Vec::new();

        if let Some(target) = &self.edit {
            let muted = Style::default().fg(theme.muted);
            out.push(Line::from(Span::styled(
                format!("ID: {}", target.id),
                muted,
            )));
            out.push(Line::from(Span::styled(
                format!(
                    "Feature: {}",
                    if target.feature.is_empty() {
                        "general"
                    } else {
                        &target.feature
                    }
                ),
                muted,
            )));
        }
        out.push(label_line(FormField::Title));
        out.extend(self.title.render_lines(
            width,
            1,
            focus == FormField::Title,
            "(required)",
            theme,
        ));
        if self.edit.is_none() {
            out.push(label_line(FormField::Feature));
            out.extend(self.feature.render_lines(
                width,
                1,
                focus == FormField::Feature,
                "general",
                theme,
            ));
        }
        out.push(label_line(FormField::Loop));
        let loop_text = match self.loop_choice() {
            Some(name) => format!("< {name} >"),
            None => "< default >".to_string(),
        };
        let loop_style = if focus == FormField::Loop {
            Style::default().fg(theme.text).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme.text)
        };
        out.push(Line::from(Span::styled(loop_text, loop_style)));
        if self.edit.is_some() {
            out.push(label_line(FormField::Priority));
            out.extend(self.priority.render_lines(
                width,
                1,
                focus == FormField::Priority,
                "normal",
                theme,
            ));
        }
        out.push(label_line(FormField::BlockedBy));
        out.extend(self.blocked_by.render_lines(
            width,
            1,
            focus == FormField::BlockedBy,
            "ids separated by commas",
            theme,
        ));
        if self.edit.is_some() {
            out.push(label_line(FormField::Files));
            out.extend(self.files.render_lines(
                width,
                2,
                focus == FormField::Files,
                "(none)",
                theme,
            ));
            out.push(label_line(FormField::GateCmds));
            out.extend(self.gate_cmds.render_lines(
                width,
                2,
                focus == FormField::GateCmds,
                "(none)",
                theme,
            ));
        }
        out.push(label_line(FormField::Briefing));
        out.extend(self.briefing.render_lines(
            width,
            BRIEFING_ROWS,
            focus == FormField::Briefing,
            "(optional) Ctrl+G opens $EDITOR",
            theme,
        ));
        if let Some(err) = &self.error {
            out.push(Line::from(""));
            out.push(Line::from(Span::styled(
                err.clone(),
                Style::default()
                    .fg(theme.danger)
                    .add_modifier(Modifier::BOLD),
            )));
        }
        out
    }
}

fn split_lines(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(form: &mut TicketForm, code: KeyCode) -> FormOutcome {
        form.handle_key(KeyEvent::from(code))
    }

    fn type_str(form: &mut TicketForm, s: &str) {
        for c in s.chars() {
            press(form, KeyCode::Char(c));
        }
    }

    #[test]
    fn tab_cycles_fields_and_backtab_reverses() {
        let mut f = TicketForm::new(vec![], vec![]);
        assert_eq!(f.focus(), FormField::Title);
        press(&mut f, KeyCode::Tab);
        assert_eq!(f.focus(), FormField::Feature);
        press(&mut f, KeyCode::BackTab);
        press(&mut f, KeyCode::BackTab);
        assert_eq!(f.focus(), FormField::Briefing);
    }

    #[test]
    fn empty_title_is_rejected_and_defaults_apply() {
        let mut f = TicketForm::new(vec![], vec![]);
        assert!(f.validate().is_none());
        assert!(f.error.is_some());
        type_str(&mut f, "Hello");
        let d = f.validate().unwrap();
        assert_eq!(d.feature, "general");
        assert_eq!(d.workflow, None);
    }

    #[test]
    fn blocked_by_accepts_local_ids_and_rejects_unknown() {
        let mut f = TicketForm::new(vec![], vec!["feat/01".into(), "feat/02".into()]);
        type_str(&mut f, "T");
        f.focus = FormField::BlockedBy;
        type_str(&mut f, "01, feat/02");
        assert_eq!(f.validate().unwrap().blocked_by, vec!["feat/01", "feat/02"]);
        type_str(&mut f, ",99");
        assert!(f.validate().is_none());
        assert_eq!(f.focus(), FormField::BlockedBy);
        assert!(f.error.as_deref().unwrap().contains("99"));
    }

    #[test]
    fn loop_picker_cycles_through_default_and_loops() {
        let mut f = TicketForm::new(vec!["a".into(), "b".into()], vec![]);
        f.focus = FormField::Loop;
        press(&mut f, KeyCode::Right);
        assert_eq!(f.loop_choice(), Some("a"));
        press(&mut f, KeyCode::Right);
        press(&mut f, KeyCode::Right);
        assert_eq!(f.loop_choice(), None);
        press(&mut f, KeyCode::Left);
        assert_eq!(f.loop_choice(), Some("b"));
    }

    #[test]
    fn ctrl_g_only_in_briefing_requests_editor() {
        let mut f = TicketForm::new(vec![], vec![]);
        let ctrl_g = KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL);
        f.handle_key(ctrl_g);
        assert!(f.editor_request.is_none());
        f.focus = FormField::Briefing;
        type_str(&mut f, "abc");
        f.handle_key(ctrl_g);
        let path = f.editor_request.take().unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "abc");
        std::fs::write(&path, "edited\n").unwrap();
        f.finish_editor(true).unwrap();
        assert_eq!(f.briefing(), "edited");
    }
}
