pub mod workflows;

use crate::git::resolve_git_workspace;
use anyhow::{Context, Result};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::{Backend, CrosstermBackend};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use ratatui::{Frame, Terminal};
use std::io;
use std::path::PathBuf;
use std::time::Duration;
use workflows::{launch_external_editor, InputMode, WorkflowTuiState};

struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let mut stdout = io::stdout();
        let _ = execute!(stdout, LeaveAlternateScreen);
    }
}

pub struct TuiApp {
    pub repo_name: String,
    pub git_branch: String,
    pub workflow_tui: WorkflowTuiState,
}

impl TuiApp {
    pub fn new(repo_root: PathBuf) -> Self {
        let cwd_str = repo_root.to_string_lossy().to_string();
        let ws = resolve_git_workspace(&cwd_str);
        let root_path = ws
            .repo_root
            .as_deref()
            .map(PathBuf::from)
            .unwrap_or(repo_root);
        let repo_name = root_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("workspace")
            .to_string();
        let git_branch = ws.git_branch.unwrap_or_else(|| "detached".to_string());
        Self {
            repo_name,
            git_branch,
            workflow_tui: WorkflowTuiState::new(root_path, None),
        }
    }

    pub fn render(&self, frame: &mut Frame) {
        let root_chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(3), Constraint::Min(10)])
            .split(frame.area());

        render_header(frame, root_chunks[0], &self.repo_name, &self.git_branch);
        self.workflow_tui.render(frame, root_chunks[1]);
    }
}

fn render_header(frame: &mut Frame, area: Rect, repo_name: &str, git_branch: &str) {
    let line = Line::from(vec![
        Span::styled(
            format!(" {repo_name} "),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" │ "),
        Span::styled(
            format!("branch: {git_branch}"),
            Style::default().fg(Color::Green),
        ),
        Span::raw(" │ "),
        Span::styled(
            "Workflows & Loops",
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ),
    ]);
    let header = Paragraph::new(line).block(
        Block::default()
            .title(" Tchelvis ")
            .borders(Borders::ALL),
    );
    frame.render_widget(header, area);
}

pub fn run_tui() -> Result<()> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut app = TuiApp::new(cwd);

    enable_raw_mode().context("Failed to enable terminal raw mode")?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen).context("Failed to enter alternate screen")?;
    let _guard = TerminalGuard;

    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend).context("Failed to initialize Ratatui terminal")?;
    run_tui_loop(&mut terminal, &mut app)
}

fn run_tui_loop<B: Backend>(terminal: &mut Terminal<B>, app: &mut TuiApp) -> Result<()> {
    loop {
        terminal.draw(|frame| app.render(frame))?;

        if event::poll(Duration::from_millis(250)).context("Failed to poll terminal events")? {
            if let Event::Key(key) = event::read().context("Failed to read terminal event")? {
                if key.kind != KeyEventKind::Press {
                    continue;
                }
                if handle_key_event(key, app)? {
                    break;
                }
                if let Some(req) = app.workflow_tui.pending_editor.take() {
                    let res = launch_external_editor(terminal, &req.path);
                    app.workflow_tui.complete_editor_request(req, res);
                }
            }
        }
    }
    Ok(())
}

fn handle_key_event(key: KeyEvent, app: &mut TuiApp) -> Result<bool> {
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
        if app.workflow_tui.running_workflow_cancel.is_some() {
            return app.workflow_tui.handle_key(KeyEvent::from(KeyCode::Char('C')));
        }
        return Ok(true);
    }
    if app.workflow_tui.input_mode == InputMode::Normal
        && matches!(key.code, KeyCode::Char('q') | KeyCode::Char('Q'))
    {
        return Ok(true);
    }
    app.workflow_tui.handle_key(key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;

    #[test]
    fn tui_app_renders_clean_header_without_supervisor_labels() {
        let tmp = tempfile::tempdir().unwrap();
        let app = TuiApp::new(tmp.path().to_path_buf());
        let backend = TestBackend::new(100, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| app.render(f)).unwrap();
        let buf = terminal.backend().buffer();
        let text: String = buf.content().iter().map(|c| c.symbol()).collect();
        assert!(text.contains("Tchelvis"));
        assert!(!text.contains("Durable Supervisor"));
        assert!(!text.contains("VRAM"));
    }
}
