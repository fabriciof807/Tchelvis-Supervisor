use crate::assistant::client::{ChatMessage, ChatRole, HttpLlmClient, LlmClient};
use crate::assistant::context::{
    apply_assistant_actions, build_board_context, build_chat_messages,
    build_plan_tickets_messages, build_summarize_ticket_messages, parse_assistant_actions,
    AssistantAction,
};
use crate::config::AssistantConfig;
use crate::orch::store::OrchStore;
use crate::tui::markdown::render_markdown;
use crate::tui::theme::Theme;
use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};
use ratatui::Frame;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::time::{SystemTime, UNIX_EPOCH};

pub struct AssistantTuiState {
    pub repo_root: PathBuf,
    pub db_path: PathBuf,
    pub config: AssistantConfig,
    pub api_key: Option<String>,
    pub messages: Vec<ChatMessage>,
    pub pending_actions: Vec<AssistantAction>,
    pub input_buf: String,
    pub editing_input: bool,
    pub scroll: u16,
    pub status_message: Option<String>,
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
            input_buf: String::new(),
            editing_input: false,
            scroll: 0,
            status_message: None,
            in_flight: None,
        }
    }

    pub fn is_normal_mode(&self) -> bool {
        !self.editing_input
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
                if !actions.is_empty() {
                    self.status_message = Some(format!(
                        "{} ação(ões) proposta(s) — [A] Aplicar | [D] Descartar",
                        actions.len()
                    ));
                    self.pending_actions = actions;
                } else {
                    self.status_message = None;
                }
            }
            Ok(Err(e)) => {
                self.in_flight = None;
                self.status_message = Some(format!("Erro LLM: {e}"));
            }
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => {
                self.in_flight = None;
                self.status_message = Some("Consulta LLM encerrada inesperadamente".to_string());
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
        self.spawn_request(msgs);
    }

    fn spawn_request(&mut self, msgs: Vec<ChatMessage>) {
        let (tx, rx) = mpsc::channel();
        self.in_flight = Some(rx);
        self.status_message = Some("Consultando LLM...".to_string());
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
        self.status_message = Some(format!("{count} ação(ões) aplicada(s) no orch.db"));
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
            match key.code {
                KeyCode::Esc => {
                    self.editing_input = false;
                }
                KeyCode::Backspace => {
                    self.input_buf.pop();
                }
                KeyCode::Char(c) => {
                    self.input_buf.push(c);
                }
                KeyCode::Enter => {
                    let prompt = std::mem::take(&mut self.input_buf);
                    self.editing_input = false;
                    self.start_chat(prompt, selected_ticket_id);
                }
                _ => {}
            }
            return Ok(false);
        }

        match key.code {
            KeyCode::Char('i') | KeyCode::Enter => {
                self.editing_input = true;
            }
            KeyCode::Char('p') => {
                if self.input_buf.is_empty() {
                    self.input_buf = "/plan ".to_string();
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
                self.status_message = Some("Conversa limpa".to_string());
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.scroll = self.scroll.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.scroll = self.scroll.saturating_add(1);
            }
            KeyCode::PageUp => {
                self.scroll = self.scroll.saturating_sub(8);
            }
            KeyCode::PageDown => {
                self.scroll = self.scroll.saturating_add(8);
            }
            _ => {}
        }
        Ok(false)
    }

    pub fn render(&mut self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let preview_height = if self.pending_actions.is_empty() {
            0
        } else {
            (self.pending_actions.len() as u16 + 3).min(8)
        };
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),
                Constraint::Min(5),
                Constraint::Length(preview_height),
                Constraint::Length(3),
            ])
            .split(area);

        // 1. Top status bar
        let busy = if self.in_flight.is_some() {
            " │ ⏳ Consultando LLM..."
        } else {
            ""
        };
        let status_extra = self
            .status_message
            .as_deref()
            .map(|s| format!(" │ {s}"))
            .unwrap_or_default();
        let top_line = Line::from(vec![
            Span::styled(
                format!(
                    " Assistente ({} • {} • {})",
                    self.config.provider.as_str(),
                    self.config.model,
                    self.config.base_url
                ),
                Style::default().fg(theme.info),
            ),
            Span::styled(busy, Style::default().fg(theme.warning)),
            Span::styled(status_extra, Style::default().fg(theme.success)),
        ]);
        frame.render_widget(Paragraph::new(top_line), chunks[0]);

        // 2. Conversation pane
        let chat_block = Block::default()
            .title(" [3] Assistente LLM sob demanda ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(theme.border));
        let chat_inner = chat_block.inner(chunks[1]);
        frame.render_widget(chat_block, chunks[1]);

        let width = chat_inner.width.saturating_sub(1) as usize;
        let mut lines: Vec<Line<'static>> = Vec::new();
        if self.messages.is_empty() {
            lines.push(Line::from(Span::styled(
                "Pergunte sobre o estado do board, use [p] para quebrar uma meta em tickets, ou [s] para resumir o ticket selecionado.",
                Style::default().fg(theme.muted),
            )));
        } else {
            for msg in &self.messages {
                let (who, color) = match msg.role {
                    ChatRole::User => ("Você", theme.accent),
                    ChatRole::Assistant => ("Assistente", theme.success),
                    ChatRole::System => ("Sistema", theme.muted),
                };
                lines.push(Line::from(Span::styled(
                    format!("── {who} ──"),
                    Style::default().fg(color).add_modifier(Modifier::BOLD),
                )));
                lines.extend(render_markdown(&msg.content, width, theme));
                lines.push(Line::from(""));
            }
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
                .title(" Ações propostas ([A] Aplicar no orch.db | [D] Descartar) ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(theme.warning));
            let act_lines: Vec<Line<'static>> = self
                .pending_actions
                .iter()
                .map(|a| match a {
                    AssistantAction::CreateTicket { feature, id, title, .. } => Line::from(
                        Span::styled(
                            format!(
                                "+ create_ticket {}/{}: {}",
                                if feature.is_empty() { "general" } else { feature },
                                id.as_deref().unwrap_or("auto"),
                                title
                            ),
                            Style::default().fg(theme.text),
                        ),
                    ),
                    AssistantAction::UpdateTicket { id, status, summary_md, .. } => Line::from(
                        Span::styled(
                            format!(
                                "~ update_ticket {} (status={:?}, summary={})",
                                id,
                                status,
                                summary_md.is_some()
                            ),
                            Style::default().fg(theme.text),
                        ),
                    ),
                })
                .collect();
            frame.render_widget(Paragraph::new(act_lines).block(act_block), chunks[2]);
        }

        // 4. Input bar
        let input_border = if self.editing_input {
            theme.border_focus
        } else {
            theme.border
        };
        let input_block = Block::default()
            .title(if self.editing_input {
                " Mensagem [Enter enviar | Esc sair] "
            } else {
                " [i] Digitar | [p] /plan | [s] Resumir ticket | [A] Aplicar | [c] Limpar "
            })
            .borders(Borders::ALL)
            .border_style(Style::default().fg(input_border));
        let input_text = if self.editing_input {
            format!("> {}_", self.input_buf)
        } else {
            format!("> {}", self.input_buf)
        };
        frame.render_widget(
            Paragraph::new(Span::styled(input_text, Style::default().fg(theme.text)))
                .block(input_block),
            chunks[3],
        );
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
        let backend = TestBackend::new(110, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| assistant.render(f, f.area(), &theme))
            .unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(text.contains("create_ticket api/01: Add status endpoint"));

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
}
