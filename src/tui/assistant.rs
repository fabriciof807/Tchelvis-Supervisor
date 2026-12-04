use crate::assistant::client::{ChatMessage, ChatRole, HttpLlmClient, LlmClient};
use crate::assistant::context::{
    apply_assistant_actions, build_board_context, build_chat_messages,
    build_plan_tickets_messages, build_summarize_ticket_messages, parse_assistant_actions,
    AssistantAction,
};
use crate::config::AssistantConfig;
use crate::orch::store::OrchStore;
use crate::tui::markdown::render_markdown;
use crate::tui::mouse::{HitMap, HitTarget};
use crate::tui::text_input::TextInput;
use crate::tui::theme::Theme;
use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};
use ratatui::Frame;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::time::{SystemTime, UNIX_EPOCH};

const SPINNER_FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const MAX_INPUT_VISIBLE_ROWS: u16 = 6;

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
    last_input_width: usize,
    last_max_scroll: u16,
    in_flight: Option<Receiver<Result<String>>>,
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
            last_input_width: 60,
            last_max_scroll: 0,
            in_flight: None,
        }
    }

    pub fn is_normal_mode(&self) -> bool {
        !self.editing_input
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
        let Some(ref rx) = self.in_flight else {
            return;
        };
        match rx.try_recv() {
            Ok(Ok(raw)) => {
                self.in_flight = None;
                let (cleaned, actions) = parse_assistant_actions(&raw);
                let body = if cleaned.is_empty() {
                    format!("({} ação(ões) proposta(s))", actions.len())
                } else {
                    cleaned
                };
                self.messages.push(ChatMessage {
                    role: ChatRole::Assistant,
                    content: body,
                });
                self.follow_bottom = true;
                if !actions.is_empty() {
                    self.status_message = Some(format!(
                        "{} ação(ões) proposta(s) — [A] Aplicar │ [D] Descartar",
                        actions.len()
                    ));
                    self.pending_actions = actions;
                } else {
                    self.status_message = None;
                }
            }
            Ok(Err(e)) => {
                self.in_flight = None;
                self.status_message = Some(format!("✗ Erro LLM: {e}"));
            }
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => {
                self.in_flight = None;
                self.status_message =
                    Some("✗ Consulta LLM encerrada inesperadamente".to_string());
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
            .unwrap_or_else(|e| format!("(falha ao carregar contexto: {e})"));

        let msgs = if let Some(goal) = trimmed.strip_prefix("/plan ") {
            build_plan_tickets_messages(&context, goal.trim())
        } else {
            build_chat_messages(&context, &self.messages, &trimmed)
        };
        self.messages.push(ChatMessage {
            role: ChatRole::User,
            content: trimmed,
        });
        self.follow_bottom = true;
        self.spawn_request(msgs);
    }

    pub fn start_summarize_ticket(&mut self, ticket_id: &str) {
        if self.in_flight.is_some() {
            return;
        }
        let context = OrchStore::open(&self.db_path)
            .and_then(|s| build_board_context(&s, &self.repo_root, Some(ticket_id)))
            .unwrap_or_else(|e| format!("(falha ao carregar contexto: {e})"));
        let msgs = build_summarize_ticket_messages(&context, ticket_id);
        self.messages.push(ChatMessage {
            role: ChatRole::User,
            content: format!("Resumir ticket {ticket_id}"),
        });
        self.follow_bottom = true;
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
        self.messages.push(ChatMessage {
            role: ChatRole::Assistant,
            content: format!("Aplicado no orch.db:\n{}", applied.join("\n")),
        });
        self.follow_bottom = true;
        self.status_message = Some(format!("✓ {count} ação(ões) aplicada(s) no orch.db"));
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
                if self.input.is_empty() {
                    self.input.set_text("/plan ");
                }
                self.editing_input = true;
            }
            KeyCode::Char('s') => {
                if let Some(tid) = selected_ticket_id {
                    self.start_summarize_ticket(tid);
                } else {
                    self.status_message = Some(
                        "Selecione um ticket na aba [1] Board & Runs para resumir".to_string(),
                    );
                }
            }
            KeyCode::Char('A') => {
                let count = self.apply_pending_actions()?;
                return Ok(count > 0);
            }
            KeyCode::Char('D') => {
                self.pending_actions.clear();
                self.status_message = Some("Ações descartadas".to_string());
            }
            KeyCode::Char('c') => {
                self.messages.clear();
                self.pending_actions.clear();
                self.scroll = 0;
                self.follow_bottom = true;
                self.status_message = Some("Conversa limpa".to_string());
            }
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
        let preview_height = if self.pending_actions.is_empty() {
            0
        } else {
            (self.pending_actions.len() as u16 + 3).min(8)
        };
        let input_inner_width = area.width.saturating_sub(2).max(1) as usize;
        self.last_input_width = input_inner_width;
        let max_input_rows = area
            .height
            .saturating_sub(preview_height + 7)
            .clamp(1, MAX_INPUT_VISIBLE_ROWS);
        let input_height = self
            .input
            .desired_box_height(input_inner_width, max_input_rows);

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),
                Constraint::Min(4),
                Constraint::Length(preview_height),
                Constraint::Length(input_height),
            ])
            .split(area);

        // 1. Top status bar (no emojis — clean glyphs & animated Braille spinner)
        let mut top_spans = vec![
            Span::styled(
                " ◆ Assistente ",
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled("│ ", Style::default().fg(theme.border)),
        ];
        if self.in_flight.is_some() {
            top_spans.push(Span::styled(
                format!("{} Consultando LLM...", self.spinner_glyph()),
                Style::default()
                    .fg(theme.warning)
                    .add_modifier(Modifier::BOLD),
            ));
        } else {
            top_spans.push(Span::styled("● Pronto", Style::default().fg(theme.success)));
        }
        top_spans.push(Span::styled(" │ ", Style::default().fg(theme.border)));
        top_spans.push(Span::styled(
            format!("{} · {}", self.config.provider.as_str(), self.config.model),
            Style::default().fg(theme.muted),
        ));
        if let Some(status) = self.status_message.as_deref() {
            top_spans.push(Span::styled(" │ ", Style::default().fg(theme.border)));
            let color = if status.starts_with('✗') {
                theme.danger
            } else {
                theme.info
            };
            top_spans.push(Span::styled(status.to_string(), Style::default().fg(color)));
        }
        frame.render_widget(Paragraph::new(Line::from(top_spans)), chunks[0]);

        // 2. Conversation pane
        let chat_title = if self.messages.is_empty() {
            " Conversa ".to_string()
        } else {
            format!(" Conversa ({}) ", self.messages.len())
        };
        let chat_block = Block::default()
            .title(chat_title)
            .borders(Borders::ALL)
            .border_style(Style::default().fg(theme.border));
        let chat_inner = chat_block.inner(chunks[1]);
        frame.render_widget(chat_block, chunks[1]);

        let body_width = chat_inner.width.saturating_sub(3).max(8) as usize;
        let mut lines: Vec<Line<'static>> = Vec::new();
        if self.messages.is_empty() {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                "  ◆ Assistente Tchelvis",
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD),
            )));
            lines.push(Line::from(Span::styled(
                "  Converse sobre o board, planeje tickets ou resuma entregas.",
                Style::default().fg(theme.muted),
            )));
            lines.push(Line::from(""));
            for (key_hint, desc) in [
                ("[i] ou clique abaixo", "Digitar mensagem (Shift+Enter quebra linha)"),
                ("[p]", "Iniciar /plan para quebrar uma meta em tickets"),
                ("[s]", "Resumir o ticket selecionado na aba Board"),
                ("[y]", "Copiar última resposta do assistente"),
            ] {
                lines.push(Line::from(vec![
                    Span::styled("    ▸ ", Style::default().fg(theme.accent)),
                    Span::styled(
                        format!("{key_hint:<22}"),
                        Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(desc, Style::default().fg(theme.muted)),
                ]));
            }
        } else {
            for msg in &self.messages {
                let (glyph, who, accent_color, bar_color) = match msg.role {
                    ChatRole::User => ("▸", "Você", theme.accent, theme.accent),
                    ChatRole::Assistant => ("◆", "Assistente", theme.success, theme.border),
                    ChatRole::System => ("◇", "Sistema", theme.muted, theme.border),
                };
                lines.push(Line::from(vec![
                    Span::styled(
                        format!("{glyph} {who}"),
                        Style::default()
                            .fg(accent_color)
                            .add_modifier(Modifier::BOLD),
                    ),
                ]));
                for md_line in render_markdown(&msg.content, body_width, theme) {
                    let mut spans = Vec::with_capacity(md_line.spans.len() + 1);
                    spans.push(Span::styled("│ ", Style::default().fg(bar_color)));
                    spans.extend(md_line.spans);
                    lines.push(Line::from(spans));
                }
                lines.push(Line::from(""));
            }
            if self.in_flight.is_some() {
                lines.push(Line::from(vec![
                    Span::styled(
                        format!("{} ", self.spinner_glyph()),
                        Style::default()
                            .fg(theme.warning)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        "Assistente pensando...",
                        Style::default().fg(theme.muted),
                    ),
                ]));
            }
        }

        let viewport_h = chat_inner.height as usize;
        let max_scroll = lines.len().saturating_sub(viewport_h) as u16;
        self.last_max_scroll = max_scroll;
        if self.follow_bottom {
            self.scroll = max_scroll;
        } else {
            self.scroll = self.scroll.min(max_scroll);
        }

        frame.render_widget(
            Paragraph::new(lines)
                .scroll((self.scroll, 0))
                .wrap(Wrap { trim: false }),
            chat_inner,
        );

        // 3. Pending actions preview
        if preview_height > 0 {
            let act_block = Block::default()
                .title(" ◇ Ações propostas ([A] Aplicar no orch.db │ [D] Descartar) ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(theme.warning));
            let act_lines: Vec<Line<'static>> = self
                .pending_actions
                .iter()
                .map(|a| match a {
                    AssistantAction::CreateTicket {
                        feature, id, title, ..
                    } => Line::from(vec![
                        Span::styled(
                            "+ ",
                            Style::default()
                                .fg(theme.success)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            format!(
                                "create_ticket {}/{}: {}",
                                if feature.is_empty() { "general" } else { feature },
                                id.as_deref().unwrap_or("auto"),
                                title
                            ),
                            Style::default().fg(theme.text),
                        ),
                    ]),
                    AssistantAction::UpdateTicket {
                        id,
                        status,
                        summary_md,
                        ..
                    } => Line::from(vec![
                        Span::styled(
                            "~ ",
                            Style::default()
                                .fg(theme.warning)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            format!(
                                "update_ticket {} (status={:?}, summary={})",
                                id,
                                status,
                                summary_md.is_some()
                            ),
                            Style::default().fg(theme.text),
                        ),
                    ]),
                })
                .collect();
            frame.render_widget(Paragraph::new(act_lines).block(act_block), chunks[2]);
        }

        // 4. Input bar (multiline, soft-wrapped, mouse-clickable)
        let input_border = if self.editing_input {
            theme.border_focus
        } else {
            theme.border
        };
        let input_title = if self.editing_input {
            " ▸ Mensagem [Enter enviar │ Shift+Enter nova linha │ Esc sair] "
        } else {
            " [i] Digitar │ [p] /plan │ [s] Resumir │ [A] Aplicar │ [c] Limpar "
        };
        let input_block = Block::default()
            .title(input_title)
            .borders(Borders::ALL)
            .border_style(Style::default().fg(input_border));
        let input_inner = input_block.inner(chunks[3]);
        frame.render_widget(input_block, chunks[3]);

        hit_map.push(chunks[3], HitTarget::AssistantInput(input_inner));

        let rendered_input = self.input.render_lines(
            (input_inner.width as usize).max(1),
            (input_inner.height as usize).max(1),
            self.editing_input,
            "Pressione [i] ou clique aqui para digitar...",
            theme,
        );
        frame.render_widget(Paragraph::new(rendered_input), input_inner);
    }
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
        tx.send(Ok(r###"Sugiro criar este ticket:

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
        assert!(text.contains("create_ticket api/01: Add status endpoint"));
        assert!(!text.contains('⏳'), "emojis should be replaced by icons/spinner");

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

        let mut assistant = AssistantTuiState::new(
            repo,
            db_path,
            AssistantConfig::default(),
            None,
        );

        let (_tx, rx) = mpsc::channel::<Result<String>>();
        assistant.in_flight = Some(rx);
        let first_glyph = assistant.spinner_glyph();
        assistant.tick();
        let second_glyph = assistant.spinner_glyph();
        assert_ne!(first_glyph, second_glyph);

        // Long input text wraps across multiple visible rows
        assistant.editing_input = true;
        assistant.input.set_text(
            "Este texto e propositalmente longo para verificar a quebra de linha automatica na caixa do chat",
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
        assert!(text.contains("caixa do chat"));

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
}
