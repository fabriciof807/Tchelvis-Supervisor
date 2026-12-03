pub mod markdown;
pub mod mouse;
pub mod theme;
pub mod workflows;

use crate::config::{CockpitConfig, CockpitPaths};
use crate::git::resolve_git_workspace;
use anyhow::{Context, Result};
use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use mouse::{copy_to_clipboard, HitMap, HitTarget};
use ratatui::backend::{Backend, CrosstermBackend};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use ratatui::{Frame, Terminal};
use std::io;
use std::path::PathBuf;
use std::time::Duration;
use theme::Theme;
use workflows::{launch_external_editor, InputMode, WorkflowSubTab, WorkflowTuiState};

struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let mut stdout = io::stdout();
        let _ = execute!(stdout, DisableMouseCapture, LeaveAlternateScreen);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyAction {
    Continue,
    Quit,
    SetMouseCapture(bool),
}

pub struct TuiApp {
    pub repo_name: String,
    pub git_branch: String,
    pub workflow_tui: WorkflowTuiState,
    pub theme: Theme,
    pub mouse_captured: bool,
    pub hit_map: HitMap,
    pub status_toast: Option<String>,
}

impl TuiApp {
    pub fn new(repo_root: PathBuf) -> Self {
        Self::with_theme(repo_root, Theme::default())
    }

    pub fn with_theme(repo_root: PathBuf, theme: Theme) -> Self {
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
            theme,
            mouse_captured: true,
            hit_map: HitMap::default(),
            status_toast: None,
        }
    }

    pub fn render(&mut self, frame: &mut Frame) {
        self.hit_map.clear();
        let root_chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(3),
                Constraint::Min(8),
                Constraint::Length(1),
            ])
            .split(frame.area());

        self.render_header(frame, root_chunks[0]);
        self.workflow_tui.render(frame, root_chunks[1]);
        self.register_subtab_hits(root_chunks[1]);
        self.render_footer(frame, root_chunks[2]);
    }

    fn render_header(&mut self, frame: &mut Frame, area: Rect) {
        let mouse_label = if self.mouse_captured {
            "Mouse: ON"
        } else {
            "Mouse: OFF"
        };
        let theme_label = format!("Tema: {}", self.theme.name.label());
        let line = Line::from(vec![
            Span::styled(
                format!(" {} ", self.repo_name),
                Style::default()
                    .fg(self.theme.accent)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" │ ", Style::default().fg(self.theme.border)),
            Span::styled(
                format!("branch: {}", self.git_branch),
                Style::default().fg(self.theme.success),
            ),
            Span::styled(" │ ", Style::default().fg(self.theme.border)),
            Span::styled(
                "Workflows & Loops",
                Style::default()
                    .fg(self.theme.text)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" │ ", Style::default().fg(self.theme.border)),
            Span::styled(
                format!("[{theme_label}]"),
                Style::default().fg(self.theme.info),
            ),
            Span::raw(" "),
            Span::styled(
                format!("[{mouse_label}]"),
                Style::default().fg(if self.mouse_captured {
                    self.theme.success
                } else {
                    self.theme.warning
                }),
            ),
        ]);
        let header = Paragraph::new(line).block(
            Block::default()
                .title(" Tchelvis ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(self.theme.border)),
        );
        frame.render_widget(header, area);

        // Register clickable header badges on row area.y + 1
        let inner_y = area.y.saturating_add(1);
        let prefix_len = format!(
            " {}  │ branch: {} │ Workflows & Loops │ ",
            self.repo_name, self.git_branch
        )
        .chars()
        .count() as u16;
        let theme_w = (theme_label.chars().count() + 2) as u16;
        let mouse_w = (mouse_label.chars().count() + 2) as u16;
        let theme_x = area.x.saturating_add(1).saturating_add(prefix_len);
        self.hit_map
            .push(Rect::new(theme_x, inner_y, theme_w, 1), HitTarget::CycleTheme);
        let mouse_x = theme_x.saturating_add(theme_w).saturating_add(1);
        self.hit_map
            .push(Rect::new(mouse_x, inner_y, mouse_w, 1), HitTarget::ToggleMouse);
    }

    fn register_subtab_hits(&mut self, body_area: Rect) {
        if body_area.height == 0 {
            return;
        }
        let y = body_area.y;
        let prefix = " Sub-abas: ".chars().count() as u16;
        let t0 = " [1] Pipelines ".chars().count() as u16;
        let t1 = " [2] Loops ".chars().count() as u16;
        let t2 = " [3] Blocos (Roles & Gates) ".chars().count() as u16;

        let x0 = body_area.x.saturating_add(prefix);
        let x1 = x0.saturating_add(t0).saturating_add(1);
        let x2 = x1.saturating_add(t1).saturating_add(1);

        self.hit_map.push(Rect::new(x0, y, t0, 1), HitTarget::SubTab(0));
        self.hit_map.push(Rect::new(x1, y, t1, 1), HitTarget::SubTab(1));
        self.hit_map.push(Rect::new(x2, y, t2, 1), HitTarget::SubTab(2));
    }

    fn render_footer(&self, frame: &mut Frame, area: Rect) {
        let mouse_state = if self.mouse_captured { "ON" } else { "OFF" };
        let mut spans = vec![
            Span::styled(
                format!(" [M] Mouse: {mouse_state}"),
                Style::default().fg(self.theme.muted),
            ),
            Span::styled(" │ ", Style::default().fg(self.theme.border)),
            Span::styled(
                format!("[T] Tema: {}", self.theme.name.label()),
                Style::default().fg(self.theme.muted),
            ),
            Span::styled(" │ ", Style::default().fg(self.theme.border)),
            Span::styled("[y] Copiar", Style::default().fg(self.theme.muted)),
            Span::styled(" │ ", Style::default().fg(self.theme.border)),
            Span::styled("[q] Sair", Style::default().fg(self.theme.muted)),
        ];
        if let Some(toast) = &self.status_toast {
            spans.push(Span::styled(" │ ", Style::default().fg(self.theme.border)));
            spans.push(Span::styled(
                toast.clone(),
                Style::default().fg(self.theme.success),
            ));
        }
        frame.render_widget(Paragraph::new(Line::from(spans)), area);
    }

    pub fn cycle_theme(&mut self) {
        let next = self.theme.name.next_builtin();
        self.theme = Theme::builtin(next);
        self.status_toast = Some(format!("Tema: {}", self.theme.name.label()));
    }

    pub fn active_copy_text(&self) -> Option<String> {
        match self.workflow_tui.sub_tab {
            WorkflowSubTab::Pipelines => self
                .workflow_tui
                .active_workflow()
                .map(|w| format!("{} ({})", w.name, w.path.display())),
            WorkflowSubTab::Loops => self.workflow_tui.active_loop().map(|l| {
                let p = l
                    .path
                    .as_ref()
                    .map(|p| format!(" ({})", p.display()))
                    .unwrap_or_default();
                format!("{}{}", l.name, p)
            }),
            WorkflowSubTab::Blocos => Some("Blocos (Roles & Gates)".to_string()),
        }
    }
}

pub fn run_tui() -> Result<()> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let paths = CockpitPaths::resolve()?;
    let cfg = CockpitConfig::load_or_default(&paths)?;
    let theme = Theme::load(cfg.theme.as_deref(), Some(&paths.theme_file()));
    let mut app = TuiApp::with_theme(cwd, theme);

    enable_raw_mode().context("Failed to enable terminal raw mode")?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)
        .context("Failed to enter alternate screen")?;
    let _guard = TerminalGuard;

    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend).context("Failed to initialize Ratatui terminal")?;
    run_tui_loop(&mut terminal, &mut app)
}

fn run_tui_loop<B: Backend + io::Write>(
    terminal: &mut Terminal<B>,
    app: &mut TuiApp,
) -> Result<()> {
    loop {
        terminal.draw(|frame| app.render(frame))?;

        if event::poll(Duration::from_millis(250)).context("Failed to poll terminal events")? {
            match event::read().context("Failed to read terminal event")? {
                Event::Key(key) => {
                    if key.kind != KeyEventKind::Press {
                        continue;
                    }
                    match handle_key_event(key, app)? {
                        KeyAction::Quit => break,
                        KeyAction::SetMouseCapture(on) => {
                            if on {
                                let _ = execute!(terminal.backend_mut(), EnableMouseCapture);
                            } else {
                                let _ = execute!(terminal.backend_mut(), DisableMouseCapture);
                            }
                        }
                        KeyAction::Continue => {}
                    }
                    if let Some(req) = app.workflow_tui.pending_editor.take() {
                        let res = launch_external_editor(terminal, &req.path);
                        app.workflow_tui.complete_editor_request(req, res);
                    }
                }
                Event::Mouse(mouse) => {
                    if let KeyAction::SetMouseCapture(on) = handle_mouse_event(mouse, app)? {
                        if on {
                            let _ = execute!(terminal.backend_mut(), EnableMouseCapture);
                        } else {
                            let _ = execute!(terminal.backend_mut(), DisableMouseCapture);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    Ok(())
}

fn handle_key_event(key: KeyEvent, app: &mut TuiApp) -> Result<KeyAction> {
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
        if app.workflow_tui.running_workflow_cancel.is_some() {
            let quit = app.workflow_tui.handle_key(KeyEvent::from(KeyCode::Char('C')))?;
            return Ok(if quit { KeyAction::Quit } else { KeyAction::Continue });
        }
        return Ok(KeyAction::Quit);
    }
    if app.workflow_tui.input_mode == InputMode::Normal {
        match key.code {
            KeyCode::Char('q') | KeyCode::Char('Q') => return Ok(KeyAction::Quit),
            KeyCode::Char('M') => {
                app.mouse_captured = !app.mouse_captured;
                app.status_toast = Some(if app.mouse_captured {
                    "Mouse: ON".to_string()
                } else {
                    "Mouse: OFF (seleção de texto livre)".to_string()
                });
                return Ok(KeyAction::SetMouseCapture(app.mouse_captured));
            }
            KeyCode::Char('T') => {
                app.cycle_theme();
                return Ok(KeyAction::Continue);
            }
            KeyCode::Char('y') => {
                if let Some(text) = app.active_copy_text() {
                    let via = copy_to_clipboard(&text)?;
                    app.status_toast = Some(format!("Copiado ({via})"));
                }
                return Ok(KeyAction::Continue);
            }
            _ => {}
        }
    }
    let quit = app.workflow_tui.handle_key(key)?;
    Ok(if quit {
        KeyAction::Quit
    } else {
        KeyAction::Continue
    })
}

fn handle_mouse_event(mouse: MouseEvent, app: &mut TuiApp) -> Result<KeyAction> {
    match mouse.kind {
        MouseEventKind::Down(MouseButton::Left) => {
            if let Some(target) = app.hit_map.hit_test(mouse.column, mouse.row).cloned() {
                match target {
                    HitTarget::SubTab(0) => {
                        app.workflow_tui.sub_tab = WorkflowSubTab::Pipelines;
                    }
                    HitTarget::SubTab(1) => {
                        app.workflow_tui.sub_tab = WorkflowSubTab::Loops;
                    }
                    HitTarget::SubTab(2) => {
                        app.workflow_tui.sub_tab = WorkflowSubTab::Blocos;
                    }
                    HitTarget::CycleTheme => {
                        app.cycle_theme();
                    }
                    HitTarget::ToggleMouse => {
                        app.mouse_captured = !app.mouse_captured;
                        return Ok(KeyAction::SetMouseCapture(app.mouse_captured));
                    }
                    HitTarget::CopySelected => {
                        if let Some(text) = app.active_copy_text() {
                            let via = copy_to_clipboard(&text)?;
                            app.status_toast = Some(format!("Copiado ({via})"));
                        }
                    }
                    _ => {}
                }
            }
        }
        MouseEventKind::ScrollUp => {
            let _ = app.workflow_tui.handle_key(KeyEvent::from(KeyCode::Up))?;
        }
        MouseEventKind::ScrollDown => {
            let _ = app.workflow_tui.handle_key(KeyEvent::from(KeyCode::Down))?;
        }
        _ => {}
    }
    Ok(KeyAction::Continue)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use theme::ThemeName;

    #[test]
    fn tui_app_renders_clean_header_footer_and_cycles_themes_and_mouse() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = TuiApp::new(tmp.path().to_path_buf());
        let backend = TestBackend::new(120, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| app.render(f)).unwrap();
        let buf = terminal.backend().buffer();
        let text: String = buf.content().iter().map(|c| c.symbol()).collect();
        assert!(text.contains("Tchelvis"));
        assert!(text.contains("[M] Mouse: ON"));
        assert!(text.contains("[T] Tema: Default"));
        assert!(!text.contains("Durable Supervisor"));
        assert!(!text.contains("VRAM"));

        // [T] cycles theme
        handle_key_event(KeyEvent::from(KeyCode::Char('T')), &mut app).unwrap();
        assert_eq!(app.theme.name, ThemeName::Kanagawa);

        // [M] toggles mouse capture
        let act = handle_key_event(KeyEvent::from(KeyCode::Char('M')), &mut app).unwrap();
        assert_eq!(act, KeyAction::SetMouseCapture(false));
        assert!(!app.mouse_captured);

        // Mouse click on SubTab(1) switches to Loops
        let loop_rect = Rect::new(28, 3, 10, 1);
        app.hit_map.push(loop_rect, HitTarget::SubTab(1));
        handle_mouse_event(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 30,
                row: 3,
                modifiers: KeyModifiers::NONE,
            },
            &mut app,
        )
        .unwrap();
        assert_eq!(app.workflow_tui.sub_tab, WorkflowSubTab::Loops);
    }
}
