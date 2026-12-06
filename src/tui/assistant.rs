use crate::assistant::client::{ChatMessage, ChatRole, HttpLlmClient, LlmClient};
use crate::assistant::context::{
    apply_assistant_actions, build_board_context, build_chat_messages_windowed,
    build_plan_tickets_messages, build_summarize_ticket_messages, parse_assistant_actions,
    AssistantAction,
};
use crate::assistant::discover::{
    apply_discovered_model, discover_local_models, save_assistant_config, DiscoveredModel,
};
use crate::assistant::history::{
    append_message, clear_history, load_history, set_outcome, Outcome,
};
use crate::config::{AssistantConfig, CockpitPaths};
use crate::orch::store::OrchStore;
use crate::tui::keys::{KeyContext, KeyEntry, KeySection};
use crate::tui::markdown::render_markdown;
use crate::tui::mouse::{ActionId, HitMap, HitTarget};
use crate::tui::text_input::TextInput;
use crate::tui::theme::Theme;
use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use ratatui::Frame;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::time::{SystemTime, UNIX_EPOCH};

const SPINNER_FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const MAX_INPUT_VISIBLE_ROWS: u16 = 6;

/// Clickable Assistant actions; each has an equivalent key and goes through `handle_ui_action`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssistantUiAction {
    /// Fill the input with `/plan ` and focus it.
    Plan,
    /// Summarize the ticket selected in the Board.
    Summarize,
    Clear,
    /// Send the canned "What is blocked right now?" question.
    AskBlocked,
    /// Send the current input.
    Send,
    /// Apply the pending proposed actions to orch.db.
    Apply,
    /// Discard the pending proposed actions.
    Discard,
}

/// Max action rows shown in the pending-actions banner.
const BANNER_MAX_ROWS: usize = 4;

const ASK_BLOCKED_PROMPT: &str = "What is blocked right now?";

pub struct AssistantTuiState {
    pub repo_root: PathBuf,
    pub db_path: PathBuf,
    pub config: AssistantConfig,
    pub api_key: Option<String>,
    pub messages: Vec<ChatMessage>,
    pub pending_actions: Vec<AssistantAction>,
    pub input: TextInput,
    pub editing_input: bool,
    pub scroll: u16,
    pub follow_bottom: bool,
    pub status_message: Option<String>,
    pub spinner_tick: usize,
    pub pending_editor: Option<PathBuf>,
    pub discovered_models: Vec<DiscoveredModel>,
    pub discovered_idx: usize,
    discovery_rx: Option<Receiver<Vec<DiscoveredModel>>>,
    discovery_started: bool,
    config_file_override: Option<PathBuf>,
    last_input_width: usize,
    last_max_scroll: u16,
    /// First visible action row in the pending-actions banner.
    banner_scroll: usize,
    banner_rect: Rect,
    in_flight: Option<Receiver<Result<String>>>,
    /// Index in `messages` where the window last sent to the model starts (0 = nothing cut).
    last_cut: usize,
    /// Set when history could not be loaded or written; shown in the status bar.
    pub history_error: Option<String>,
    /// False after a load failure: persistence stays off until the TUI is reopened.
    history_enabled: bool,
    /// Row id of the message that carries the pending actions, if persisted.
    pending_msg_id: Option<i64>,
    /// Whether the Board has a ticket selected; set by the app before each render.
    pub has_selected_ticket: bool,
}

fn unix_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

impl AssistantTuiState {
    pub fn new(
        repo_root: PathBuf,
        db_path: PathBuf,
        config: AssistantConfig,
        api_key: Option<String>,
    ) -> Self {
        Self {
            repo_root,
            db_path,
            config,
            api_key,
            messages: Vec::new(),
            pending_actions: Vec::new(),
            input: TextInput::new(),
            editing_input: false,
            scroll: 0,
            follow_bottom: true,
            status_message: None,
            spinner_tick: 0,
            pending_editor: None,
            discovered_models: Vec::new(),
            discovered_idx: 0,
            discovery_rx: None,
            discovery_started: false,
            config_file_override: None,
            last_input_width: 60,
            last_max_scroll: 0,
            banner_scroll: 0,
            banner_rect: Rect::default(),
            in_flight: None,
            last_cut: 0,
            history_error: None,
            history_enabled: true,
            pending_msg_id: None,
            has_selected_ticket: false,
        }
    }

    fn repo_key(&self) -> String {
        std::fs::canonicalize(&self.repo_root)
            .unwrap_or_else(|_| self.repo_root.clone())
            .to_string_lossy()
            .to_string()
    }

    /// Opens the store for history writes; `None` when persistence is off or the open fails.
    fn history_store(&mut self) -> Option<OrchStore> {
        if !self.history_enabled {
            return None;
        }
        match OrchStore::open(&self.db_path) {
            Ok(s) => Some(s),
            Err(e) => {
                self.history_error = Some(format!("✗ History not saved: {e}"));
                None
            }
        }
    }

    fn persist_message(
        &mut self,
        message: &ChatMessage,
        actions: Option<&[AssistantAction]>,
        outcome: Option<Outcome>,
    ) -> Option<i64> {
        let store = self.history_store()?;
        match append_message(
            &store,
            message,
            actions,
            outcome,
            &self.repo_key(),
            unix_now_ms(),
        ) {
            Ok(id) => {
                self.history_error = None;
                Some(id)
            }
            Err(e) => {
                self.history_error = Some(format!("✗ History not saved: {e}"));
                None
            }
        }
    }

    fn persist_outcome(&mut self, msg_id: i64, outcome: Outcome) {
        let Some(store) = self.history_store() else {
            return;
        };
        if let Err(e) = set_outcome(&store, msg_id, outcome) {
            self.history_error = Some(format!("✗ History not saved: {e}"));
        }
    }

    /// Loads the saved conversation. Any failure leaves a fresh in-memory conversation,
    /// sets `history_error` and turns persistence off for this run.
    pub fn load_persisted_history(&mut self) {
        let loaded = OrchStore::open(&self.db_path).and_then(|s| load_history(&s));
        let stored = match loaded {
            Ok(h) => h,
            Err(e) => {
                self.history_enabled = false;
                self.history_error = Some(format!("✗ History unavailable, starting fresh: {e}"));
                return;
            }
        };
        let latest_pending = stored
            .iter()
            .rposition(|m| m.outcome == Some(Outcome::Pending) && !m.actions.is_empty());
        let repo_key = self.repo_key();
        for (idx, m) in stored.iter().enumerate() {
            self.messages.push(m.message.clone());
            if m.outcome == Some(Outcome::Pending) && Some(idx) != latest_pending {
                self.persist_outcome(m.id, Outcome::Discarded);
            }
        }
        if let Some(idx) = latest_pending {
            let m = &stored[idx];
            if m.repo_root.as_deref() == Some(repo_key.as_str()) {
                self.pending_actions = m.actions.clone();
                self.pending_msg_id = Some(m.id);
                self.status_message =
                    Some("pending actions restored; review before applying".to_string());
            } else {
                self.status_message =
                    Some("pending actions belong to another repository; not restored".to_string());
            }
        }
        self.follow_bottom = true;
    }

    fn push_user_message(&mut self, content: String) {
        let message = ChatMessage {
            role: ChatRole::User,
            content,
        };
        self.persist_message(&message, None, None);
        self.messages.push(message);
        self.follow_bottom = true;
    }

    pub fn request_external_editor(&mut self) -> Result<()> {
        let tmp_path =
            std::env::temp_dir().join(format!("tchelvis-assistant-prompt-{}.md", unix_now_ms()));
        std::fs::write(&tmp_path, self.input.text())?;
        self.pending_editor = Some(tmp_path);
        Ok(())
    }

    pub fn complete_editor(&mut self, path: PathBuf, res: Result<()>) {
        match res {
            Ok(()) => match std::fs::read_to_string(&path) {
                Ok(content) => {
                    let trimmed = content.trim_end_matches('\n').to_string();
                    self.input.set_text(trimmed);
                    self.editing_input = true;
                    self.status_message = Some("✓ Prompt loaded from $EDITOR".to_string());
                }
                Err(e) => {
                    self.status_message = Some(format!("✗ Failed reading editor buffer: {e}"));
                }
            },
            Err(e) => {
                self.status_message = Some(format!("✗ $EDITOR failed: {e}"));
            }
        }
        let _ = std::fs::remove_file(&path);
    }

    pub fn start_local_discovery(&mut self) {
        if self.discovery_rx.is_some() {
            return;
        }
        self.discovery_started = true;
        let (tx, rx) = mpsc::channel();
        self.discovery_rx = Some(rx);
        std::thread::spawn(move || {
            let found = discover_local_models();
            let _ = tx.send(found);
        });
    }

    pub fn maybe_auto_discover(&mut self) {
        if !self.discovery_started {
            self.start_local_discovery();
        }
    }

    pub fn accept_discovered_model(&mut self) -> Result<bool> {
        let Some(model) = self.discovered_models.get(self.discovered_idx).cloned() else {
            return Ok(false);
        };
        apply_discovered_model(&mut self.config, &model);
        let cfg_path = self
            .config_file_override
            .clone()
            .or_else(|| CockpitPaths::resolve().ok().map(|p| p.config_file()));
        if let Some(path) = cfg_path {
            save_assistant_config(&path, &self.config)?;
        }
        self.status_message = Some(format!(
            "✓ Assistant configured: {} · {}",
            model.backend, model.model
        ));
        self.discovered_models.clear();
        self.discovered_idx = 0;
        Ok(true)
    }

    pub fn is_normal_mode(&self) -> bool {
        !self.editing_input
    }

    pub fn keybindings(&self) -> KeyContext {
        let has_pending = !self.pending_actions.is_empty();
        let has_models = !self.discovered_models.is_empty();
        KeyContext {
            screen: "Assistant".to_string(),
            tab_sections: vec![KeySection::new(
                "Assistant",
                vec![
                    KeyEntry::new("i/Enter", "Type a message (click Send ▸ to send)"),
                    KeyEntry::new("Ctrl+G", "Compose in $EDITOR"),
                    KeyEntry::new("p", "Start a /plan (fills the input)"),
                    KeyEntry::new("s", "Summarize the selected ticket"),
                    KeyEntry::new("b", "Ask what is blocked right now"),
                    KeyEntry::new("A", "Apply proposed actions")
                        .unavailable_if(!has_pending, "no pending actions"),
                    KeyEntry::new("D", "Discard proposed actions")
                        .unavailable_if(!has_pending, "no pending actions"),
                    KeyEntry::new("L", "Scan local models"),
                    KeyEntry::new("Y", "Accept the discovered model")
                        .unavailable_if(!has_models, "no discovered models"),
                    KeyEntry::new("c", "Clear the conversation"),
                    KeyEntry::new("j/k ↑/↓ PgUp/PgDn", "Scroll"),
                ],
            )],
        }
    }

    pub fn is_busy(&self) -> bool {
        self.in_flight.is_some()
    }

    pub fn tick(&mut self) {
        if self.in_flight.is_some() {
            self.spinner_tick = self.spinner_tick.wrapping_add(1);
        }
    }

    pub fn spinner_glyph(&self) -> &'static str {
        SPINNER_FRAMES[self.spinner_tick % SPINNER_FRAMES.len()]
    }

    /// Scroll the pending-actions banner (one row per action).
    pub fn scroll_banner_by(&mut self, delta: i32) {
        let max = self.pending_actions.len().saturating_sub(BANNER_MAX_ROWS);
        let next = (self.banner_scroll as i64 + delta as i64).clamp(0, max as i64);
        self.banner_scroll = next as usize;
    }

    /// Mouse wheel: scrolls the banner when over it, otherwise the chat.
    pub fn scroll_at(&mut self, col: u16, row: u16, delta: i32) {
        let r = self.banner_rect;
        let over = !self.pending_actions.is_empty()
            && col >= r.x
            && col < r.x + r.width
            && row >= r.y
            && row < r.y + r.height;
        if over {
            self.scroll_banner_by(delta.signum());
        } else {
            self.scroll_by(delta);
        }
    }

    pub fn scroll_by(&mut self, delta: i32) {
        if delta < 0 {
            self.follow_bottom = false;
            self.scroll = self.scroll.saturating_sub(delta.unsigned_abs() as u16);
        } else if delta > 0 {
            let next = self.scroll.saturating_add(delta as u16);
            if next >= self.last_max_scroll {
                self.scroll = self.last_max_scroll;
                self.follow_bottom = true;
            } else {
                self.scroll = next;
                self.follow_bottom = false;
            }
        }
    }

    pub fn click_input(&mut self, col: u16, row: u16, inner_rect: Rect) {
        self.editing_input = true;
        let rel_col = col.saturating_sub(inner_rect.x);
        let rel_row = row.saturating_sub(inner_rect.y);
        let width = (inner_rect.width as usize).max(1);
        self.last_input_width = width;
        self.input.click_at(rel_col, rel_row, width);
    }

    pub fn poll_response(&mut self) {
        if let Some(ref rx) = self.discovery_rx {
            match rx.try_recv() {
                Ok(models) => {
                    self.discovery_rx = None;
                    let filtered: Vec<DiscoveredModel> = models
                        .into_iter()
                        .filter(|m| {
                            m.base_url != self.config.base_url || m.model != self.config.model
                        })
                        .collect();
                    if !filtered.is_empty() {
                        self.discovered_models = filtered;
                        self.discovered_idx = 0;
                    }
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.discovery_rx = None;
                }
            }
        }

        let Some(ref rx) = self.in_flight else {
            return;
        };
        match rx.try_recv() {
            Ok(Ok(raw)) => {
                self.in_flight = None;
                let (cleaned, actions) = parse_assistant_actions(&raw);
                let body = if cleaned.is_empty() {
                    format!("({} proposed action(s))", actions.len())
                } else {
                    cleaned
                };
                let reply = ChatMessage {
                    role: ChatRole::Assistant,
                    content: body,
                };
                let outcome = (!actions.is_empty()).then_some(Outcome::Pending);
                let msg_id = self.persist_message(&reply, Some(&actions), outcome);
                self.messages.push(reply);
                self.follow_bottom = true;
                if !actions.is_empty() {
                    self.pending_msg_id = msg_id;
                    self.status_message = Some(format!(
                        "{} proposed action(s) — [A] Apply │ [D] Discard",
                        actions.len()
                    ));
                    self.pending_actions = actions;
                } else {
                    self.status_message = None;
                }
            }
            Ok(Err(e)) => {
                self.in_flight = None;
                self.status_message = Some(format!("✗ LLM error: {e}"));
            }
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => {
                self.in_flight = None;
                self.status_message = Some("✗ LLM request closed unexpectedly".to_string());
            }
        }
    }

    /// Single dispatch for clicks and their equivalent keys.
    pub fn handle_ui_action(
        &mut self,
        action: AssistantUiAction,
        selected_ticket_id: Option<&str>,
    ) {
        match action {
            AssistantUiAction::Plan => {
                if self.input.is_empty() {
                    self.input.set_text("/plan ");
                }
                self.editing_input = true;
            }
            AssistantUiAction::Summarize => {
                if let Some(tid) = selected_ticket_id {
                    self.start_summarize_ticket(tid);
                } else {
                    self.status_message =
                        Some("Select a ticket in [1] Board & Runs to summarize".to_string());
                }
            }
            AssistantUiAction::AskBlocked => {
                self.start_chat(ASK_BLOCKED_PROMPT.to_string(), selected_ticket_id);
            }
            AssistantUiAction::Send => {
                if self.in_flight.is_some() {
                    return;
                }
                let prompt = self.input.take();
                self.editing_input = false;
                self.start_chat(prompt, selected_ticket_id);
            }
            AssistantUiAction::Apply => {
                if let Err(e) = self.apply_pending_actions() {
                    self.status_message = Some(format!("✗ Apply failed: {e}"));
                }
            }
            AssistantUiAction::Discard => self.discard_pending_actions(),
            AssistantUiAction::Clear => {
                self.messages.clear();
                self.pending_actions.clear();
                self.pending_msg_id = None;
                self.last_cut = 0;
                if let Some(store) = self.history_store() {
                    if let Err(e) = clear_history(&store) {
                        self.history_error = Some(format!("✗ History not cleared: {e}"));
                    }
                }
                self.scroll = 0;
                self.follow_bottom = true;
                self.status_message = Some("Conversation cleared".to_string());
            }
        }
    }

    pub fn start_chat(&mut self, prompt: String, selected_ticket_id: Option<&str>) {
        let trimmed = prompt.trim().to_string();
        if trimmed.is_empty() || self.in_flight.is_some() {
            return;
        }
        let context = OrchStore::open(&self.db_path)
            .and_then(|s| build_board_context(&s, &self.repo_root, selected_ticket_id))
            .unwrap_or_else(|e| format!("(failed to load context: {e})"));

        let msgs = if let Some(goal) = trimmed.strip_prefix("/plan ") {
            build_plan_tickets_messages(&context, goal.trim())
        } else {
            let (msgs, cut) = build_chat_messages_windowed(&context, &self.messages, &trimmed);
            self.last_cut = cut;
            msgs
        };
        self.push_user_message(trimmed);
        self.spawn_request(msgs);
    }

    pub fn start_summarize_ticket(&mut self, ticket_id: &str) {
        if self.in_flight.is_some() {
            return;
        }
        let context = OrchStore::open(&self.db_path)
            .and_then(|s| build_board_context(&s, &self.repo_root, Some(ticket_id)))
            .unwrap_or_else(|e| format!("(failed to load context: {e})"));
        let msgs = build_summarize_ticket_messages(&context, ticket_id);
        self.push_user_message(format!("Summarize ticket {ticket_id}"));
        self.spawn_request(msgs);
    }

    fn spawn_request(&mut self, msgs: Vec<ChatMessage>) {
        let (tx, rx) = mpsc::channel();
        self.in_flight = Some(rx);
        self.status_message = None;
        let cfg = self.config.clone();
        let key = self.api_key.clone();
        std::thread::spawn(move || {
            let client = HttpLlmClient::new(cfg, key);
            let res = client.complete(&msgs);
            let _ = tx.send(res);
        });
    }

    pub fn discard_pending_actions(&mut self) {
        self.pending_actions.clear();
        if let Some(id) = self.pending_msg_id.take() {
            self.persist_outcome(id, Outcome::Discarded);
        }
        self.status_message = Some("Actions discarded".to_string());
    }

    pub fn apply_pending_actions(&mut self) -> Result<usize> {
        if self.pending_actions.is_empty() {
            return Ok(0);
        }
        let store = OrchStore::open(&self.db_path)?;
        let applied = apply_assistant_actions(
            &store,
            &self.repo_root,
            &self.pending_actions,
            true,
            unix_now_ms(),
        )?;
        let count = applied.len();
        self.pending_actions.clear();
        if let Some(id) = self.pending_msg_id.take() {
            self.persist_outcome(id, Outcome::Applied);
        }
        let note = ChatMessage {
            role: ChatRole::Assistant,
            content: format!("Applied to orch.db:\n{}", applied.join("\n")),
        };
        self.persist_message(&note, None, None);
        self.messages.push(note);
        self.follow_bottom = true;
        self.status_message = Some(format!("✓ {count} action(s) applied to orch.db"));
        Ok(count)
    }

    pub fn active_copy_text(&self) -> Option<String> {
        self.messages
            .iter()
            .rev()
            .find(|m| m.role == ChatRole::Assistant)
            .map(|m| m.content.clone())
    }

    pub fn handle_key(&mut self, key: KeyEvent, selected_ticket_id: Option<&str>) -> Result<bool> {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('g') {
            self.request_external_editor()?;
            return Ok(false);
        }

        if self.editing_input {
            let is_plain_enter = key.code == KeyCode::Enter
                && !key.modifiers.contains(KeyModifiers::SHIFT)
                && !key.modifiers.contains(KeyModifiers::ALT);
            if key.code == KeyCode::Esc {
                self.editing_input = false;
                return Ok(false);
            }
            if is_plain_enter {
                let prompt = self.input.take();
                self.editing_input = false;
                self.start_chat(prompt, selected_ticket_id);
                return Ok(false);
            }
            self.input.handle_key(key, self.last_input_width);
            return Ok(false);
        }

        match key.code {
            KeyCode::Char('i') | KeyCode::Enter => {
                self.editing_input = true;
            }
            KeyCode::Char('p') => {
                self.handle_ui_action(AssistantUiAction::Plan, selected_ticket_id)
            }
            KeyCode::Char('s') => {
                self.handle_ui_action(AssistantUiAction::Summarize, selected_ticket_id)
            }
            KeyCode::Char('b') => {
                self.handle_ui_action(AssistantUiAction::AskBlocked, selected_ticket_id)
            }
            KeyCode::Char('A') => {
                let count = self.apply_pending_actions()?;
                return Ok(count > 0);
            }
            KeyCode::Char('D') => self.discard_pending_actions(),
            KeyCode::Char('L') => {
                self.discovered_models.clear();
                self.discovered_idx = 0;
                self.status_message =
                    Some("Scanning local models (Ollama / LM Studio / llama.cpp)...".to_string());
                self.start_local_discovery();
            }
            KeyCode::Char('Y') if !self.discovered_models.is_empty() => {
                self.accept_discovered_model()?;
            }
            KeyCode::Char('n') if self.discovered_models.len() > 1 => {
                self.discovered_idx = (self.discovered_idx + 1) % self.discovered_models.len();
            }
            KeyCode::Char('x') if !self.discovered_models.is_empty() => {
                self.discovered_models.clear();
                self.discovered_idx = 0;
            }
            KeyCode::Char('c') => {
                self.handle_ui_action(AssistantUiAction::Clear, selected_ticket_id)
            }
            KeyCode::Char('[') => self.scroll_banner_by(-1),
            KeyCode::Char(']') => self.scroll_banner_by(1),
            KeyCode::Up | KeyCode::Char('k') => {
                self.scroll_by(-1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.scroll_by(1);
            }
            KeyCode::PageUp => {
                self.scroll_by(-8);
            }
            KeyCode::PageDown => {
                self.scroll_by(8);
            }
            KeyCode::Home | KeyCode::Char('g') => {
                self.scroll = 0;
                self.follow_bottom = false;
            }
            KeyCode::End | KeyCode::Char('G') => {
                self.scroll = self.last_max_scroll;
                self.follow_bottom = true;
            }
            _ => {}
        }
        Ok(false)
    }

    pub fn render(&mut self, frame: &mut Frame, area: Rect, theme: &Theme, hit_map: &mut HitMap) {
        let discovery_height = if self.discovered_models.is_empty() {
            0
        } else {
            1
        };
        let preview_height = if self.pending_actions.is_empty() {
            0
        } else {
            (self.pending_actions.len() as u16).clamp(1, BANNER_MAX_ROWS as u16) + 2
        };
        let input_inner_width = area.width.saturating_sub(2).max(1) as usize;
        self.last_input_width = input_inner_width;
        let max_input_rows = area
            .height
            .saturating_sub(preview_height + discovery_height + 7)
            .clamp(1, MAX_INPUT_VISIBLE_ROWS);
        let input_height = self
            .input
            .desired_box_height(input_inner_width, max_input_rows);

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),
                Constraint::Length(discovery_height),
                Constraint::Min(4),
                Constraint::Length(preview_height),
                Constraint::Length(input_height),
            ])
            .split(area);

        // 1. Header: title + provider on the left, clickable shortcuts on the right
        let mut top_spans = vec![Span::styled(
            " On-Demand Assistant ",
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD),
        )];
        if self.in_flight.is_some() {
            top_spans.push(Span::styled(
                format!("{} Querying LLM... ", self.spinner_glyph()),
                Style::default()
                    .fg(theme.warning)
                    .add_modifier(Modifier::BOLD),
            ));
        }
        if let Some(err) = self.history_error.as_deref() {
            top_spans.push(Span::styled(
                format!("{err} "),
                Style::default().fg(theme.danger),
            ));
        }
        top_spans.push(Span::styled(
            format!("provider: {} · board-aware", self.config.provider.as_str()),
            Style::default().fg(theme.muted),
        ));
        frame.render_widget(Paragraph::new(Line::from(top_spans)), chunks[0]);

        let header_buttons = [
            ("[p] /plan", AssistantUiAction::Plan),
            ("[s] Summarize ticket", AssistantUiAction::Summarize),
            ("[c] Clear", AssistantUiAction::Clear),
        ];
        let buttons_w: u16 = header_buttons
            .iter()
            .map(|(l, _)| l.chars().count() as u16 + 2)
            .sum();
        // Left text is ~50 columns; only draw the buttons when both fit.
        if area.width >= buttons_w + 52 {
            let mut x = chunks[0].x + chunks[0].width - buttons_w;
            for (label, action) in header_buttons {
                let w = label.chars().count() as u16;
                let rect = Rect::new(x, chunks[0].y, w, 1);
                frame.render_widget(
                    Paragraph::new(Span::styled(label, Style::default().fg(theme.accent))),
                    rect,
                );
                hit_map.push(rect, HitTarget::Action(ActionId::Assistant(action)));
                x += w + 2;
            }
        }

        // 1b. Local model discovery banner (when local Ollama/LM Studio/llama.cpp models are found)
        if let Some(m) = self.discovered_models.get(self.discovered_idx) {
            let total = self.discovered_models.len();
            let counter = if total > 1 {
                format!(" ({}/{total})", self.discovered_idx + 1)
            } else {
                String::new()
            };
            let next_hint = if total > 1 { " │ [n] Next" } else { "" };
            let banner = Line::from(vec![
                Span::styled(
                    " ◇ Local model detected: ",
                    Style::default()
                        .fg(theme.warning)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("{} · {}{counter}", m.backend, m.model),
                    Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!(" — [Y] Use & save{next_hint} │ [x] Dismiss"),
                    Style::default().fg(theme.muted),
                ),
            ]);
            frame.render_widget(Paragraph::new(banner), chunks[1]);
        }

        // 2. Conversation pane
        let chat_inner = chunks[2];
        if self.messages.is_empty() {
            self.last_max_scroll = 0;
            self.scroll = 0;
            self.render_empty_state(frame, chat_inner, theme, hit_map);
        } else {
            let card_w = chat_inner.width.max(12) as usize;
            let mut lines: Vec<Line<'static>> = Vec::new();
            for (idx, msg) in self.messages.iter().enumerate() {
                if idx > 0 && idx == self.last_cut {
                    lines.push(Line::from(Span::styled(
                        "── earlier messages not sent to the model ──",
                        Style::default().fg(theme.muted),
                    )));
                }
                let (title, title_color, border_color) = match msg.role {
                    ChatRole::User => ("› You", theme.accent, theme.accent),
                    ChatRole::Assistant => ("◈ Assistant", theme.success, theme.border),
                    ChatRole::System => ("◇ System", theme.muted, theme.border),
                };
                let body = render_markdown(&msg.content, card_w.saturating_sub(4), theme);
                lines.extend(card_lines(title, title_color, border_color, body, card_w));
            }
            if self.in_flight.is_some() {
                lines.push(Line::from(vec![
                    Span::styled(
                        format!("{} ", self.spinner_glyph()),
                        Style::default()
                            .fg(theme.warning)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled("Assistant thinking...", Style::default().fg(theme.muted)),
                ]));
            }

            let viewport_h = chat_inner.height as usize;
            let max_scroll = lines.len().saturating_sub(viewport_h) as u16;
            self.last_max_scroll = max_scroll;
            if self.follow_bottom {
                self.scroll = max_scroll;
            } else {
                self.scroll = self.scroll.min(max_scroll);
            }
            frame.render_widget(Paragraph::new(lines).scroll((self.scroll, 0)), chat_inner);
        }

        // 3. Pending actions banner
        if preview_height > 0 {
            let n = self.pending_actions.len();
            let act_block = Block::default()
                .title(format!(
                    " ◇ {n} proposed orch.db action(s) pending confirmation: "
                ))
                .borders(Borders::ALL)
                .border_style(Style::default().fg(theme.warning));
            let mut act_lines: Vec<Line<'static>> = Vec::new();
            self.banner_scroll = self.banner_scroll.min(n.saturating_sub(BANNER_MAX_ROWS));
            for a in self
                .pending_actions
                .iter()
                .skip(self.banner_scroll)
                .take(BANNER_MAX_ROWS)
            {
                let (sigil, color, text) = match a {
                    AssistantAction::CreateTicket {
                        feature, id, title, ..
                    } => {
                        let full = match (feature.is_empty(), id) {
                            (false, Some(id)) => format!("{feature}/{id}"),
                            (true, Some(id)) => id.clone(),
                            _ => "auto".to_string(),
                        };
                        ("+ ", theme.success, format!("create {full}: \"{title}\""))
                    }
                    AssistantAction::UpdateTicket {
                        id,
                        status,
                        summary_md,
                        ..
                    } => {
                        let mut fields = Vec::new();
                        if status.is_some() {
                            fields.push("status");
                        }
                        if summary_md.is_some() {
                            fields.push("summary");
                        }
                        (
                            "~ ",
                            theme.warning,
                            format!("update {id}: {}", fields.join(", ")),
                        )
                    }
                };
                act_lines.push(Line::from(vec![
                    Span::styled(
                        sigil,
                        Style::default().fg(color).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(text, Style::default().fg(theme.text)),
                ]));
            }
            let banner = chunks[3];
            self.banner_rect = banner;
            let inner = act_block.inner(banner);
            frame.render_widget(act_block, banner);
            frame.render_widget(Paragraph::new(act_lines), inner);

            // Buttons, right-aligned on the top border row (title row).
            let apply = "[A] Apply";
            let discard = "[D] Discard";
            let dw = discard.chars().count() as u16;
            let aw = apply.chars().count() as u16;
            if banner.width > aw + dw + 24 {
                let dx = banner.x + banner.width - dw - 2;
                let ax = dx - aw - 1;
                let drect = Rect::new(dx, banner.y, dw, 1);
                let arect = Rect::new(ax, banner.y, aw, 1);
                frame.render_widget(
                    Paragraph::new(Span::styled(
                        apply,
                        Style::default()
                            .fg(theme.success)
                            .add_modifier(Modifier::BOLD),
                    )),
                    arect,
                );
                frame.render_widget(
                    Paragraph::new(Span::styled(
                        discard,
                        Style::default()
                            .fg(theme.danger)
                            .add_modifier(Modifier::BOLD),
                    )),
                    drect,
                );
                hit_map.push(
                    arect,
                    HitTarget::Action(ActionId::Assistant(AssistantUiAction::Apply)),
                );
                hit_map.push(
                    drect,
                    HitTarget::Action(ActionId::Assistant(AssistantUiAction::Discard)),
                );
            }
        }

        // 4. Input bar (multiline, soft-wrapped, mouse-clickable)
        let hint = |on: bool, text: &str| {
            if on {
                format!(" │ {text}")
            } else {
                String::new()
            }
        };
        let has_pending = !self.pending_actions.is_empty();
        let input_title = if self.editing_input {
            " ▸ Message [Enter send │ Shift+Enter/Ctrl+J newline │ Ctrl+G $EDITOR │ Esc exit] "
                .to_string()
        } else {
            format!(
                " [i] Type │ [p] /plan │ [s] Summarize selected{}{} │ [c] Clear │ [Ctrl+G] $EDITOR │ [L] Local models ",
                hint(has_pending, "[A] Apply"),
                hint(has_pending, "[D] Discard"),
            )
        };
        let input_block = Block::default()
            .title(input_title)
            .borders(Borders::ALL)
            .border_style(Style::default().fg(theme.border_focus));
        let input_inner = input_block.inner(chunks[4]);
        frame.render_widget(input_block, chunks[4]);

        hit_map.push(chunks[4], HitTarget::AssistantInput(input_inner));

        // Send button on the bottom border, right-aligned.
        let send_label = " Send ▸ ";
        let send_w = send_label.chars().count() as u16;
        if chunks[4].width > send_w + 4 && chunks[4].height >= 2 {
            let rect = Rect::new(
                chunks[4].x + chunks[4].width - send_w - 2,
                chunks[4].y + chunks[4].height - 1,
                send_w,
                1,
            );
            frame.render_widget(
                Paragraph::new(Span::styled(
                    send_label,
                    Style::default()
                        .fg(theme.accent_fg)
                        .bg(theme.accent)
                        .add_modifier(Modifier::BOLD),
                )),
                rect,
            );
            hit_map.push(
                rect,
                HitTarget::Action(ActionId::Assistant(AssistantUiAction::Send)),
            );
        }

        let rendered_input = self.input.render_lines(
            (input_inner.width as usize).max(1),
            (input_inner.height as usize).max(1),
            self.editing_input,
            "Press [i] or click here to type...",
            theme,
        );
        frame.render_widget(Paragraph::new(rendered_input), input_inner);
    }

    fn render_empty_state(
        &self,
        frame: &mut Frame,
        area: Rect,
        theme: &Theme,
        hit_map: &mut HitMap,
    ) {
        let heading = vec![
            Line::from(""),
            Line::from(Span::styled(
                "  Tchelvis Board Assistant",
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD),
            )),
            Line::from(Span::styled(
                "  Ask about board state, plan tickets, or summarize deliveries.",
                Style::default().fg(theme.muted),
            )),
        ];
        let heading_h = heading.len() as u16;
        frame.render_widget(
            Paragraph::new(heading),
            Rect::new(area.x, area.y, area.width, heading_h.min(area.height)),
        );

        let mut suggestions = vec![
            (
                format!("Ask: \"{ASK_BLOCKED_PROMPT}\""),
                AssistantUiAction::AskBlocked,
            ),
            ("Try: /plan <goal>".to_string(), AssistantUiAction::Plan),
        ];
        if self.has_selected_ticket {
            suggestions.push((
                "Summarize selected ticket".to_string(),
                AssistantUiAction::Summarize,
            ));
        }
        let box_w = area.width.saturating_sub(4).min(60);
        let mut y = area.y + heading_h + 1;
        for (label, action) in suggestions {
            if y + 3 > area.y + area.height || box_w < 4 {
                break;
            }
            let rect = Rect::new(area.x + 2, y, box_w, 3);
            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(theme.border));
            frame.render_widget(
                Paragraph::new(Span::styled(label, Style::default().fg(theme.text))).block(block),
                rect,
            );
            hit_map.push(rect, HitTarget::Action(ActionId::Assistant(action)));
            y += 3;
        }
    }
}

/// Wraps `body` in a rounded card of total width `width` with `title` on the top border.
fn card_lines(
    title: &str,
    title_color: ratatui::style::Color,
    border_color: ratatui::style::Color,
    body: Vec<Line<'static>>,
    width: usize,
) -> Vec<Line<'static>> {
    let border = Style::default().fg(border_color);
    let inner = width.saturating_sub(4);
    let title_w = title.chars().count();
    let mut out = Vec::with_capacity(body.len() + 2);
    out.push(Line::from(vec![
        Span::styled("╭─ ", border),
        Span::styled(
            title.to_string(),
            Style::default()
                .fg(title_color)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(" {}╮", "─".repeat(width.saturating_sub(title_w + 5))),
            border,
        ),
    ]));
    for line in body {
        let pad = inner.saturating_sub(line.width());
        let mut spans = Vec::with_capacity(line.spans.len() + 2);
        spans.push(Span::styled("│ ", border));
        spans.extend(line.spans);
        spans.push(Span::styled(format!("{} │", " ".repeat(pad)), border));
        out.push(Line::from(spans));
    }
    out.push(Line::from(Span::styled(
        format!("╰{}╯", "─".repeat(width.saturating_sub(2))),
        border,
    )));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    use std::fs;

    #[test]
    fn assistant_tui_polls_actions_renders_preview_and_applies_to_orch_db() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        let db_path = tmp.path().join("orch.db");
        let _ = OrchStore::open(&db_path).unwrap();

        let mut assistant = AssistantTuiState::new(
            repo.clone(),
            db_path.clone(),
            AssistantConfig::default(),
            None,
        );

        let (tx, rx) = mpsc::channel();
        assistant.in_flight = Some(rx);
        tx.send(Ok(r###"I suggest creating this ticket:

```tchelvis-actions
[
  {
    "action": "create_ticket",
    "id": "01",
    "feature": "api",
    "title": "Add status endpoint",
    "status": "ready",
    "briefing_md": "## Goal\nReturn 200."
  }
]
```"###
            .to_string()))
            .unwrap();

        assistant.poll_response();
        assert_eq!(assistant.pending_actions.len(), 1);

        let theme = Theme::default();
        let mut hit_map = HitMap::default();
        let backend = TestBackend::new(110, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| assistant.render(f, f.area(), &theme, &mut hit_map))
            .unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(text.contains("create api/01: \"Add status endpoint\""));
        assert!(
            !text.contains('⏳'),
            "emojis should be replaced by icons/spinner"
        );

        let changed = assistant
            .handle_key(KeyEvent::from(KeyCode::Char('A')), None)
            .unwrap();
        assert!(changed);
        assert!(assistant.pending_actions.is_empty());

        let store = OrchStore::open(&db_path).unwrap();
        let created = store.get_ticket("api/01").unwrap().unwrap();
        assert_eq!(created.title, "Add status endpoint");
        assert!(PathBuf::from(created.source_path.unwrap()).is_file());
    }

    #[test]
    fn assistant_spinner_animates_without_emoji_and_input_wraps_and_clicks() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        let db_path = tmp.path().join("orch.db");
        let _ = OrchStore::open(&db_path).unwrap();

        let mut assistant = AssistantTuiState::new(repo, db_path, AssistantConfig::default(), None);

        let (_tx, rx) = mpsc::channel::<Result<String>>();
        assistant.in_flight = Some(rx);
        let first_glyph = assistant.spinner_glyph();
        assistant.tick();
        let second_glyph = assistant.spinner_glyph();
        assert_ne!(first_glyph, second_glyph);

        // Long input text wraps across multiple visible rows
        assistant.editing_input = true;
        assistant.input.set_text(
            "This text is deliberately long to verify automatic line wrapping in the chat input box",
        );

        let theme = Theme::default();
        let mut hit_map = HitMap::default();
        let backend = TestBackend::new(50, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| assistant.render(f, f.area(), &theme, &mut hit_map))
            .unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(!text.contains('⏳'));
        assert!(text.contains(second_glyph));
        assert!(text.contains("chat input box"));

        // Clicking inside the input box positions cursor and allows editing mid-text
        let input_rect = match hit_map.hit_test(5, 22) {
            Some(HitTarget::AssistantInput(r)) => *r,
            other => panic!("expected AssistantInput hit target, got {other:?}"),
        };
        assistant.editing_input = false;
        assistant.click_input(input_rect.x + 4, input_rect.y, input_rect);
        assert!(assistant.editing_input);
        assert_eq!(assistant.input.cursor(), 4);

        // Home and End keys work while editing
        assistant
            .handle_key(KeyEvent::from(KeyCode::Home), None)
            .unwrap();
        assert_eq!(assistant.input.cursor(), 0);
        assistant
            .handle_key(KeyEvent::from(KeyCode::End), None)
            .unwrap();
        assert!(assistant.input.cursor() > 0);
    }

    #[test]
    fn assistant_ctrl_g_editor_ctrl_j_newline_and_local_model_discovery_accept() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        let db_path = tmp.path().join("orch.db");
        let _ = OrchStore::open(&db_path).unwrap();
        let cfg_path = tmp.path().join("config.toml");

        let mut assistant = AssistantTuiState::new(repo, db_path, AssistantConfig::default(), None);
        assistant.config_file_override = Some(cfg_path.clone());

        // Ctrl+J inserts newline while editing
        assistant.editing_input = true;
        assistant.input.set_text("line1");
        assistant
            .handle_key(
                KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL),
                None,
            )
            .unwrap();
        assistant
            .handle_key(KeyEvent::from(KeyCode::Char('2')), None)
            .unwrap();
        assert_eq!(assistant.input.text(), "line1\n2");

        // Ctrl+G stages temp file for $EDITOR and complete_editor reloads it
        assistant
            .handle_key(
                KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL),
                None,
            )
            .unwrap();
        let editor_path = assistant
            .pending_editor
            .take()
            .expect("Ctrl+G should set pending_editor");
        assert_eq!(fs::read_to_string(&editor_path).unwrap(), "line1\n2");
        fs::write(&editor_path, "# Structured Prompt\n\nDetails here.\n").unwrap();
        assistant.complete_editor(editor_path.clone(), Ok(()));
        assert_eq!(
            assistant.input.text(),
            "# Structured Prompt\n\nDetails here."
        );
        assert!(!editor_path.exists());

        // Local discovery banner -> cycle with 'n' and accept with 'Y'
        assistant.editing_input = false;
        assistant.discovered_models = vec![
            DiscoveredModel {
                backend: "Ollama",
                base_url: "http://127.0.0.1:11434/v1".to_string(),
                model: "llama3.2:latest".to_string(),
            },
            DiscoveredModel {
                backend: "LM Studio",
                base_url: "http://127.0.0.1:1234/v1".to_string(),
                model: "deepseek-coder-v2".to_string(),
            },
        ];
        assistant
            .handle_key(KeyEvent::from(KeyCode::Char('n')), None)
            .unwrap();
        assert_eq!(assistant.discovered_idx, 1);

        assistant
            .handle_key(KeyEvent::from(KeyCode::Char('Y')), None)
            .unwrap();
        assert!(assistant.discovered_models.is_empty());
        assert_eq!(assistant.config.base_url, "http://127.0.0.1:1234/v1");
        assert_eq!(assistant.config.model, "deepseek-coder-v2");
        let saved = fs::read_to_string(&cfg_path).unwrap();
        assert!(saved.contains("http://127.0.0.1:1234/v1"));
        assert!(saved.contains("deepseek-coder-v2"));
    }

    fn render_text(assistant: &mut AssistantTuiState) -> String {
        let theme = Theme::default();
        let mut hit_map = HitMap::default();
        let mut terminal = Terminal::new(TestBackend::new(110, 30)).unwrap();
        terminal
            .draw(|f| assistant.render(f, f.area(), &theme, &mut hit_map))
            .unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect()
    }

    const PLAN_REPLY: &str = r###"Plan:

```tchelvis-actions
[{"action":"create_ticket","id":"01","feature":"api","title":"Persisted","status":"ready"}]
```"###;

    fn new_state(repo: &std::path::Path, db: &std::path::Path) -> AssistantTuiState {
        AssistantTuiState::new(
            repo.to_path_buf(),
            db.to_path_buf(),
            AssistantConfig::default(),
            None,
        )
    }

    /// Simulates one exchange without spawning the HTTP client thread.
    fn exchange(assistant: &mut AssistantTuiState, user: &str, reply: &str) {
        assistant.push_user_message(user.to_string());
        let (tx, rx) = mpsc::channel();
        assistant.in_flight = Some(rx);
        tx.send(Ok(reply.to_string())).unwrap();
        assistant.poll_response();
    }

    fn setup() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        let db = tmp.path().join("orch.db");
        let _ = OrchStore::open(&db).unwrap();
        (tmp, repo, db)
    }

    #[test]
    fn reopening_restores_conversation_and_latest_pending_actions_then_apply_persists_outcome() {
        let (_tmp, repo, db) = setup();
        let mut first = new_state(&repo, &db);
        exchange(&mut first, "/plan add api", PLAN_REPLY);
        assert_eq!(first.pending_actions.len(), 1);
        assert!(first.history_error.is_none());

        let mut second = new_state(&repo, &db);
        second.load_persisted_history();
        assert_eq!(second.messages, first.messages);
        assert_eq!(second.pending_actions.len(), 1);
        assert!(second
            .status_message
            .as_deref()
            .unwrap()
            .contains("pending actions restored; review before applying"));

        assert!(second
            .handle_key(KeyEvent::from(KeyCode::Char('A')), None)
            .unwrap());
        assert!(OrchStore::open(&db)
            .unwrap()
            .get_ticket("api/01")
            .unwrap()
            .is_some());

        let mut third = new_state(&repo, &db);
        third.load_persisted_history();
        assert!(third.pending_actions.is_empty());
        assert_eq!(third.messages.len(), 3);
        assert!(third.messages[2].content.starts_with("Applied to orch.db"));
    }

    #[test]
    fn pending_actions_are_not_restored_in_a_different_repo() {
        let (tmp, repo, db) = setup();
        let mut first = new_state(&repo, &db);
        exchange(&mut first, "/plan add api", PLAN_REPLY);

        let other = tmp.path().join("other");
        fs::create_dir_all(&other).unwrap();
        let mut second = new_state(&other, &db);
        second.load_persisted_history();
        assert_eq!(second.messages.len(), 2);
        assert!(second.pending_actions.is_empty());
        assert!(second
            .status_message
            .as_deref()
            .unwrap()
            .contains("another repository"));
    }

    #[test]
    fn discard_persists_outcome_so_it_is_not_restored() {
        let (_tmp, repo, db) = setup();
        let mut first = new_state(&repo, &db);
        exchange(&mut first, "/plan add api", PLAN_REPLY);
        first
            .handle_key(KeyEvent::from(KeyCode::Char('D')), None)
            .unwrap();

        let mut second = new_state(&repo, &db);
        second.load_persisted_history();
        assert_eq!(second.messages.len(), 2);
        assert!(second.pending_actions.is_empty());
    }

    #[test]
    fn clear_key_also_clears_stored_history() {
        let (_tmp, repo, db) = setup();
        let mut first = new_state(&repo, &db);
        exchange(&mut first, "hello", "hi there");
        first
            .handle_key(KeyEvent::from(KeyCode::Char('c')), None)
            .unwrap();
        assert!(first.messages.is_empty());

        let mut second = new_state(&repo, &db);
        second.load_persisted_history();
        assert!(second.messages.is_empty());
    }

    #[test]
    fn corrupted_db_reports_error_starts_fresh_and_does_not_panic() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        let db = tmp.path().join("orch.db");
        fs::write(&db, vec![0xABu8; 4096]).unwrap();

        let mut assistant = new_state(&repo, &db);
        assistant.load_persisted_history();
        assert!(assistant.messages.is_empty());
        assert!(assistant.history_error.is_some());

        // Chat keeps working in memory with persistence off.
        assistant.push_user_message("still works".to_string());
        assert_eq!(assistant.messages.len(), 1);
        assert!(render_text(&mut assistant).contains("History unavailable"));
    }

    #[test]
    fn separator_marks_where_older_messages_stop_being_sent_to_the_model() {
        let (_tmp, repo, db) = setup();
        let mut assistant = new_state(&repo, &db);
        exchange(&mut assistant, "one", "two");
        assistant.last_cut = 1;
        assert!(render_text(&mut assistant).contains("earlier messages not sent to the model"));
        assistant.last_cut = 0;
        assert!(!render_text(&mut assistant).contains("earlier messages not sent to the model"));
    }

    fn render_with_hits(assistant: &mut AssistantTuiState) -> (String, HitMap) {
        let theme = Theme::default();
        let mut hit_map = HitMap::default();
        let mut terminal = Terminal::new(TestBackend::new(110, 30)).unwrap();
        terminal
            .draw(|f| assistant.render(f, f.area(), &theme, &mut hit_map))
            .unwrap();
        let text = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        (text, hit_map)
    }

    fn find_action(hit_map: &HitMap, action: AssistantUiAction) -> (u16, u16) {
        for row in 0..30 {
            for col in 0..110 {
                if hit_map.hit_test(col, row)
                    == Some(&HitTarget::Action(ActionId::Assistant(action)))
                {
                    return (col, row);
                }
            }
        }
        panic!("no hit target for {action:?}");
    }

    #[test]
    fn empty_state_shows_suggestions_and_omits_summarize_without_ticket() {
        let (_tmp, repo, db) = setup();
        let mut a = new_state(&repo, &db);
        let (text, hits) = render_with_hits(&mut a);
        assert!(text.contains("Tchelvis Board Assistant"));
        assert!(text.contains("On-Demand Assistant"));
        assert!(text.contains("What is blocked right now?"));
        assert!(text.contains("Try: /plan <goal>"));
        assert!(!text.contains("Summarize selected ticket"));
        find_action(&hits, AssistantUiAction::AskBlocked);
        find_action(&hits, AssistantUiAction::Plan);
        find_action(&hits, AssistantUiAction::Clear);

        a.has_selected_ticket = true;
        let (text, hits) = render_with_hits(&mut a);
        assert!(text.contains("Summarize selected ticket"));
        find_action(&hits, AssistantUiAction::Summarize);
    }

    #[test]
    fn suggestion_actions_have_their_effects() {
        let (_tmp, repo, db) = setup();
        let mut a = new_state(&repo, &db);

        a.handle_ui_action(AssistantUiAction::Plan, None);
        assert_eq!(a.input.text(), "/plan ");
        assert!(a.editing_input);

        a.handle_ui_action(AssistantUiAction::Summarize, None);
        assert!(a
            .status_message
            .as_deref()
            .unwrap()
            .contains("Select a ticket"));
        assert!(!a.is_busy());

        a.handle_ui_action(AssistantUiAction::AskBlocked, None);
        assert!(a.is_busy());
        assert_eq!(a.messages[0].content, ASK_BLOCKED_PROMPT);

        a.in_flight = None;
        a.handle_ui_action(AssistantUiAction::Summarize, Some("api/01"));
        assert!(a.is_busy());
        assert_eq!(a.messages[1].content, "Summarize ticket api/01");

        a.in_flight = None;
        a.handle_ui_action(AssistantUiAction::Clear, None);
        assert!(a.messages.is_empty());
    }

    #[test]
    fn send_button_sends_input_and_cards_render_roles() {
        let (_tmp, repo, db) = setup();
        let mut a = new_state(&repo, &db);
        a.input.set_text("hello there");
        let (_, hits) = render_with_hits(&mut a);
        find_action(&hits, AssistantUiAction::Send);
        a.handle_ui_action(AssistantUiAction::Send, None);
        assert!(a.input.is_empty());
        assert!(a.is_busy());
        a.in_flight = None;
        a.messages.push(ChatMessage {
            role: ChatRole::Assistant,
            content: "use `cargo test` here".to_string(),
        });
        let (text, _) = render_with_hits(&mut a);
        assert!(text.contains("› You"));
        assert!(text.contains("◈ Assistant"));
        assert!(text.contains("hello there"));
        assert!(text.contains("cargo test"));
    }

    #[test]
    fn banner_lists_actions_and_buttons_apply_and_discard() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("orch.db");
        let mut a = new_state(tmp.path(), &db);
        let reply = r###"```tchelvis-actions
[{"action":"create_ticket","id":"01","feature":"api","title":"One","status":"ready"},
 {"action":"create_ticket","id":"02","feature":"api","title":"Two","status":"ready"},
 {"action":"create_ticket","id":"03","feature":"api","title":"Three","status":"ready"},
 {"action":"create_ticket","id":"04","feature":"api","title":"Four","status":"ready"},
 {"action":"create_ticket","id":"05","feature":"api","title":"Five","status":"ready"}]
```"###;
        exchange(&mut a, "plan", reply);
        let (text, hits) = render_with_hits(&mut a);
        assert!(text.contains("5 proposed orch.db action(s) pending confirmation:"));
        assert!(text.contains("+ create api/01: \"One\""));
        assert!(!text.contains("more") && !text.contains("api/05"),);
        a.scroll_banner_by(5);
        let (text, _) = render_with_hits(&mut a);
        assert!(text.contains("api/05"));
        a.scroll_banner_by(-5);
        find_action(&hits, AssistantUiAction::Apply);
        let (c, r) = find_action(&hits, AssistantUiAction::Discard);
        assert_eq!(
            hits.hit_test(c, r),
            Some(&HitTarget::Action(ActionId::Assistant(
                AssistantUiAction::Discard
            )))
        );
        a.handle_ui_action(AssistantUiAction::Discard, None);
        assert!(a.pending_actions.is_empty());
        assert!(OrchStore::open(&db)
            .unwrap()
            .get_ticket("api/01")
            .unwrap()
            .is_none());
    }

    #[test]
    fn apply_button_writes_to_orch_db() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("orch.db");
        let mut a = new_state(tmp.path(), &db);
        exchange(&mut a, "plan", PLAN_REPLY);
        a.handle_ui_action(AssistantUiAction::Apply, None);
        assert!(a.pending_actions.is_empty());
        assert!(OrchStore::open(&db)
            .unwrap()
            .get_ticket("api/01")
            .unwrap()
            .is_some());
    }
}
