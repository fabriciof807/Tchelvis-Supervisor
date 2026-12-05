pub mod assistant;
pub mod board;
pub mod markdown;
pub mod mouse;
pub mod projects;
pub mod text_input;
pub mod theme;
pub mod workflows;

use crate::assistant::client::resolve_assistant_key;
use crate::config::{AssistantConfig, CockpitConfig, CockpitPaths};
use crate::git::resolve_git_workspace;
use crate::tui::assistant::AssistantTuiState;
use anyhow::{Context, Result};
use board::{BoardItem, BoardTuiState};
use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, KeyboardEnhancementFlags, MouseButton, MouseEvent, MouseEventKind,
    PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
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
use std::time::{Duration, Instant};
use theme::Theme;
use workflows::{launch_external_editor, InputMode, WorkflowSubTab, WorkflowTuiState};

struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let mut stdout = io::stdout();
        let _ = execute!(
            stdout,
            PopKeyboardEnhancementFlags,
            DisableMouseCapture,
            LeaveAlternateScreen
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TopTab {
    #[default]
    Board,
    Workflows,
    Assistant,
}

impl TopTab {
    fn next(self) -> Self {
        match self {
            Self::Board => Self::Workflows,
            Self::Workflows => Self::Assistant,
            Self::Assistant => Self::Board,
        }
    }

    fn prev(self) -> Self {
        match self {
            Self::Board => Self::Assistant,
            Self::Workflows => Self::Board,
            Self::Assistant => Self::Workflows,
        }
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
    pub active_tab: TopTab,
    pub board_tui: BoardTuiState,
    pub workflow_tui: WorkflowTuiState,
    pub assistant_tui: AssistantTuiState,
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
        let db_path = CockpitPaths::resolve()
            .map(|p| p.orch_db_file())
            .unwrap_or_else(|_| repo_root.join(".loops/orch.db"));
        Self::with_paths(repo_root, db_path, theme)
    }

    pub fn with_paths(repo_root: PathBuf, db_path: PathBuf, theme: Theme) -> Self {
        Self::with_config(
            repo_root,
            db_path,
            theme,
            AssistantConfig::default(),
            None,
            Vec::new(),
        )
    }

    pub fn with_config(
        repo_root: PathBuf,
        db_path: PathBuf,
        theme: Theme,
        assistant_cfg: AssistantConfig,
        assistant_key: Option<String>,
        project_paths: Vec<PathBuf>,
    ) -> Self {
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
        let mut assistant_tui =
            AssistantTuiState::new(root_path.clone(), db_path.clone(), assistant_cfg, assistant_key);
        assistant_tui.load_persisted_history();
        Self {
            repo_name,
            git_branch,
            active_tab: TopTab::Board,
            board_tui: BoardTuiState::with_projects(
                root_path.clone(),
                db_path.clone(),
                project_paths,
            ),
            workflow_tui: WorkflowTuiState::new(root_path.clone(), None),
            assistant_tui,
            theme,
            mouse_captured: true,
            hit_map: HitMap::default(),
            status_toast: None,
        }
    }

    pub fn is_normal_mode(&self) -> bool {
        match self.active_tab {
            TopTab::Board => self.board_tui.is_normal_mode(),
            TopTab::Workflows => self.workflow_tui.input_mode == InputMode::Normal,
            TopTab::Assistant => self.assistant_tui.is_normal_mode(),
        }
    }

    pub fn render(&mut self, frame: &mut Frame) {
        self.hit_map.clear();
        let root_chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(4),
                Constraint::Min(8),
                Constraint::Length(1),
            ])
            .split(frame.area());

        self.render_header(frame, root_chunks[0]);
        match self.active_tab {
            TopTab::Board => {
                self.board_tui
                    .render(frame, root_chunks[1], &self.theme, &mut self.hit_map);
            }
            TopTab::Workflows => {
                self.workflow_tui.render(frame, root_chunks[1]);
                self.register_subtab_hits(root_chunks[1]);
            }
            TopTab::Assistant => {
                self.assistant_tui
                    .render(frame, root_chunks[1], &self.theme, &mut self.hit_map);
            }
        }
        self.render_footer(frame, root_chunks[2]);
    }

    fn render_header(&mut self, frame: &mut Frame, area: Rect) {
        let (active_loops, running_tickets, ready_tickets, done_tickets) =
            self.board_tui.header_counts();
        let mouse_label = if self.mouse_captured {
            "Mouse: ON"
        } else {
            "Mouse: OFF"
        };
        let theme_label = format!("Theme: {}", self.theme.name.label());

        let line1 = Line::from(vec![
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
                format!("active loops: {active_loops}"),
                Style::default().fg(if active_loops > 0 {
                    self.theme.info
                } else {
                    self.theme.muted
                }),
            ),
            Span::styled(" │ ", Style::default().fg(self.theme.border)),
            Span::styled(
                format!(
                    "tickets: {running_tickets} running · {ready_tickets} ready · {done_tickets} done"
                ),
                Style::default().fg(self.theme.text),
            ),
        ]);

        let tab_style = |active: bool| {
            if active {
                Style::default()
                    .fg(self.theme.accent_fg)
                    .bg(self.theme.accent)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(self.theme.muted)
            }
        };
        let t0_lbl = " [1] Board & Runs ";
        let t1_lbl = " [2] Loops ";
        let t2_lbl = " [3] Assistant ";

        let line2 = Line::from(vec![
            Span::raw(" "),
            Span::styled(t0_lbl, tab_style(self.active_tab == TopTab::Board)),
            Span::raw(" "),
            Span::styled(t1_lbl, tab_style(self.active_tab == TopTab::Workflows)),
            Span::raw(" "),
            Span::styled(t2_lbl, tab_style(self.active_tab == TopTab::Assistant)),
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

        let header = Paragraph::new(vec![line1, line2]).block(
            Block::default()
                .title(" Tchelvis ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(self.theme.border)),
        );
        frame.render_widget(header, area);

        // Register clickable top-tab and badge rects on line2 (area.y + 2)
        let row_y = area.y.saturating_add(2);
        let x0 = area.x.saturating_add(2);
        let w0 = t0_lbl.chars().count() as u16;
        let x1 = x0.saturating_add(w0).saturating_add(1);
        let w1 = t1_lbl.chars().count() as u16;
        let x2 = x1.saturating_add(w1).saturating_add(1);
        let w2 = t2_lbl.chars().count() as u16;

        self.hit_map.push(Rect::new(x0, row_y, w0, 1), HitTarget::TopTab(0));
        self.hit_map.push(Rect::new(x1, row_y, w1, 1), HitTarget::TopTab(1));
        self.hit_map.push(Rect::new(x2, row_y, w2, 1), HitTarget::TopTab(2));

        let theme_x = x2.saturating_add(w2).saturating_add(3);
        let theme_w = (theme_label.chars().count() + 2) as u16;
        let mouse_x = theme_x.saturating_add(theme_w).saturating_add(1);
        let mouse_w = (mouse_label.chars().count() + 2) as u16;
        self.hit_map
            .push(Rect::new(theme_x, row_y, theme_w, 1), HitTarget::CycleTheme);
        self.hit_map
            .push(Rect::new(mouse_x, row_y, mouse_w, 1), HitTarget::ToggleMouse);
    }

    fn register_subtab_hits(&mut self, body_area: Rect) {
        if body_area.height == 0 {
            return;
        }
        let y = body_area.y;
        let prefix = " Sub-tabs: ".chars().count() as u16;
        let t0 = " [1] Loops ".chars().count() as u16;
        let t1 = " [2] Blocks (Roles & Gates) ".chars().count() as u16;

        let x0 = body_area.x.saturating_add(prefix);
        let x1 = x0.saturating_add(t0).saturating_add(1);

        self.hit_map.push(Rect::new(x0, y, t0, 1), HitTarget::SubTab(0));
        self.hit_map.push(Rect::new(x1, y, t1, 1), HitTarget::SubTab(1));
    }

    fn render_footer(&self, frame: &mut Frame, area: Rect) {
        let mouse_state = if self.mouse_captured { "ON" } else { "OFF" };
        let mut spans = vec![
            Span::styled(" [F1-F3/Alt+1-3] Tabs", Style::default().fg(self.theme.muted)),
            Span::styled(" │ ", Style::default().fg(self.theme.border)),
            Span::styled(
                format!("[M] Mouse: {mouse_state}"),
                Style::default().fg(self.theme.muted),
            ),
            Span::styled(" │ ", Style::default().fg(self.theme.border)),
            Span::styled(
                format!("[T] Theme: {}", self.theme.name.label()),
                Style::default().fg(self.theme.muted),
            ),
            Span::styled(" │ ", Style::default().fg(self.theme.border)),
            Span::styled("[y] Copy", Style::default().fg(self.theme.muted)),
            Span::styled(" │ ", Style::default().fg(self.theme.border)),
            Span::styled("[q] Quit", Style::default().fg(self.theme.muted)),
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
        self.status_toast = Some(format!("Theme: {}", self.theme.name.label()));
    }

    pub fn active_copy_text(&self) -> Option<String> {
        match self.active_tab {
            TopTab::Board => self.board_tui.active_copy_text(),
            TopTab::Workflows => match self.workflow_tui.sub_tab {
                WorkflowSubTab::Loops => self.workflow_tui.active_loop().map(|l| {
                    let p = l
                        .path
                        .as_ref()
                        .map(|p| format!(" ({})", p.display()))
                        .unwrap_or_default();
                    format!("{}{}", l.name, p)
                }),
                WorkflowSubTab::Blocks => Some("Blocks (Roles & Gates)".to_string()),
            },
            TopTab::Assistant => self.assistant_tui.active_copy_text(),
        }
    }
}

pub fn run_tui() -> Result<()> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let paths = CockpitPaths::resolve()?;
    let cfg = CockpitConfig::load_or_default(&paths)?;
    let theme = Theme::load(cfg.theme.as_deref(), Some(&paths.theme_file()));
    let assistant_key = resolve_assistant_key(&cfg.assistant, &paths);
    let mut app = TuiApp::with_config(
        cwd,
        paths.orch_db_file(),
        theme,
        cfg.assistant.clone(),
        assistant_key,
        cfg.projects.iter().map(|p| p.path.clone()).collect(),
    );

    enable_raw_mode().context("Failed to enable terminal raw mode")?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)
        .context("Failed to enter alternate screen")?;
    let _ = execute!(
        stdout,
        PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
    );
    let _guard = TerminalGuard;

    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend).context("Failed to initialize Ratatui terminal")?;
    run_tui_loop(&mut terminal, &mut app)
}

fn run_tui_loop<B: Backend + io::Write>(
    terminal: &mut Terminal<B>,
    app: &mut TuiApp,
) -> Result<()> {
    let mut last_refresh = Instant::now();
    loop {
        app.assistant_tui.poll_response();
        app.assistant_tui.tick();
        if app.active_tab == TopTab::Assistant {
            app.assistant_tui.maybe_auto_discover();
        }
        if app.active_tab == TopTab::Board
            && app.is_normal_mode()
            && last_refresh.elapsed() >= Duration::from_secs(2)
        {
            let _ = app.board_tui.refresh(false);
            last_refresh = Instant::now();
        }

        terminal.draw(|frame| app.render(frame))?;

        let poll_ms = if app.assistant_tui.is_busy() { 100 } else { 250 };
        if event::poll(Duration::from_millis(poll_ms)).context("Failed to poll terminal events")? {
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
                        if app.mouse_captured {
                            let _ = execute!(terminal.backend_mut(), EnableMouseCapture);
                        }
                    }
                    if let Some(path) = app.board_tui.pending_editor.take() {
                        let res = launch_external_editor(terminal, &path);
                        app.board_tui.complete_editor(res);
                        if app.mouse_captured {
                            let _ = execute!(terminal.backend_mut(), EnableMouseCapture);
                        }
                    }
                    if let Some(path) = app.assistant_tui.pending_editor.take() {
                        let res = launch_external_editor(terminal, &path);
                        app.assistant_tui.complete_editor(path, res);
                        if app.mouse_captured {
                            let _ = execute!(terminal.backend_mut(), EnableMouseCapture);
                        }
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
        return Ok(KeyAction::Quit);
    }

    if app.is_normal_mode() {
        // Tab switching works everywhere via F1-F3, Alt+1..3, or '[' / ']'
        match (key.modifiers, key.code) {
            (_, KeyCode::F(1)) | (KeyModifiers::ALT, KeyCode::Char('1')) => {
                app.active_tab = TopTab::Board;
                return Ok(KeyAction::Continue);
            }
            (_, KeyCode::F(2)) | (KeyModifiers::ALT, KeyCode::Char('2')) => {
                app.active_tab = TopTab::Workflows;
                return Ok(KeyAction::Continue);
            }
            (_, KeyCode::F(3)) | (KeyModifiers::ALT, KeyCode::Char('3')) => {
                app.active_tab = TopTab::Assistant;
                return Ok(KeyAction::Continue);
            }
            (KeyModifiers::NONE, KeyCode::Char('[')) => {
                app.active_tab = app.active_tab.prev();
                return Ok(KeyAction::Continue);
            }
            (KeyModifiers::NONE, KeyCode::Char(']')) => {
                app.active_tab = app.active_tab.next();
                return Ok(KeyAction::Continue);
            }
            // Plain 1/2/3 switch top tabs when not inside Workflows (where 1/2 switch sub-tabs; 3 is ignored)
            (KeyModifiers::NONE, KeyCode::Char('1')) if app.active_tab != TopTab::Workflows => {
                app.active_tab = TopTab::Board;
                return Ok(KeyAction::Continue);
            }
            (KeyModifiers::NONE, KeyCode::Char('2')) if app.active_tab != TopTab::Workflows => {
                app.active_tab = TopTab::Workflows;
                return Ok(KeyAction::Continue);
            }
            (KeyModifiers::NONE, KeyCode::Char('3')) if app.active_tab != TopTab::Workflows => {
                app.active_tab = TopTab::Assistant;
                return Ok(KeyAction::Continue);
            }
            (_, KeyCode::Char('q') | KeyCode::Char('Q')) => return Ok(KeyAction::Quit),
            (_, KeyCode::Char('M')) => {
                app.mouse_captured = !app.mouse_captured;
                app.status_toast = Some(if app.mouse_captured {
                    "Mouse: ON".to_string()
                } else {
                    "Mouse: OFF (free text selection)".to_string()
                });
                return Ok(KeyAction::SetMouseCapture(app.mouse_captured));
            }
            (_, KeyCode::Char('T')) => {
                app.cycle_theme();
                return Ok(KeyAction::Continue);
            }
            (_, KeyCode::Char('y')) => {
                if let Some(text) = app.active_copy_text() {
                    let via = copy_to_clipboard(&text)?;
                    app.status_toast = Some(format!("Copied ({via})"));
                }
                return Ok(KeyAction::Continue);
            }
            _ => {}
        }
    }

    let selected_ticket_id = match app.board_tui.selected_item() {
        Some(BoardItem::Ticket(t)) => Some(t.id.clone()),
        _ => None,
    };

    match app.active_tab {
        TopTab::Board => {
            if app.board_tui.is_normal_mode() && key.code == KeyCode::Char('a') {
                if let Some(tid) = selected_ticket_id {
                    app.active_tab = TopTab::Assistant;
                    app.assistant_tui.start_summarize_ticket(&tid);
                    return Ok(KeyAction::Continue);
                }
            }
            app.board_tui.handle_key(key)?;
            Ok(KeyAction::Continue)
        }
        TopTab::Workflows => {
            let quit = app.workflow_tui.handle_key(key)?;
            Ok(if quit {
                KeyAction::Quit
            } else {
                KeyAction::Continue
            })
        }
        TopTab::Assistant => {
            if app
                .assistant_tui
                .handle_key(key, selected_ticket_id.as_deref())?
            {
                let _ = app.board_tui.refresh(false);
            }
            Ok(KeyAction::Continue)
        }
    }
}

fn handle_mouse_event(mouse: MouseEvent, app: &mut TuiApp) -> Result<KeyAction> {
    match mouse.kind {
        MouseEventKind::Down(MouseButton::Left) => {
            if let Some(target) = app.hit_map.hit_test(mouse.column, mouse.row).cloned() {
                match target {
                    HitTarget::TopTab(0) => app.active_tab = TopTab::Board,
                    HitTarget::TopTab(1) => app.active_tab = TopTab::Workflows,
                    HitTarget::TopTab(2) => app.active_tab = TopTab::Assistant,
                    HitTarget::SubTab(0) => app.workflow_tui.sub_tab = WorkflowSubTab::Loops,
                    HitTarget::SubTab(1) => app.workflow_tui.sub_tab = WorkflowSubTab::Blocks,
                    HitTarget::ListRow(idx) if app.active_tab == TopTab::Board => {
                        app.board_tui.click_row(idx);
                    }
                    HitTarget::ProjectTab(idx) if app.active_tab == TopTab::Board => {
                        app.board_tui.select_project(idx);
                    }
                    HitTarget::AssistantInput(rect) if app.active_tab == TopTab::Assistant => {
                        app.assistant_tui.click_input(mouse.column, mouse.row, rect);
                    }
                    HitTarget::CycleTheme => app.cycle_theme(),
                    HitTarget::ToggleMouse => {
                        app.mouse_captured = !app.mouse_captured;
                        return Ok(KeyAction::SetMouseCapture(app.mouse_captured));
                    }
                    HitTarget::CopySelected => {
                        if let Some(text) = app.active_copy_text() {
                            let via = copy_to_clipboard(&text)?;
                            app.status_toast = Some(format!("Copied ({via})"));
                        }
                    }
                    _ => {}
                }
            }
        }
        MouseEventKind::ScrollUp => match app.active_tab {
            TopTab::Board => app.board_tui.scroll_detail(-3),
            TopTab::Workflows => {
                let _ = app.workflow_tui.handle_key(KeyEvent::from(KeyCode::Up))?;
            }
            TopTab::Assistant => {
                app.assistant_tui.scroll_by(-3);
            }
        },
        MouseEventKind::ScrollDown => match app.active_tab {
            TopTab::Board => app.board_tui.scroll_detail(3),
            TopTab::Workflows => {
                let _ = app.workflow_tui.handle_key(KeyEvent::from(KeyCode::Down))?;
            }
            TopTab::Assistant => {
                app.assistant_tui.scroll_by(3);
            }
        },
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
    fn tui_app_renders_board_by_default_and_switches_tabs_and_themes() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("orch.db");
        let mut app = TuiApp::with_paths(tmp.path().to_path_buf(), db_path, Theme::default());
        assert_eq!(app.active_tab, TopTab::Board);

        let backend = TestBackend::new(120, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| app.render(f)).unwrap();
        let buf = terminal.backend().buffer();
        let text: String = buf.content().iter().map(|c| c.symbol()).collect();
        assert!(text.contains("Tchelvis"));
        assert!(text.contains("[1] Board & Runs"));
        assert!(text.contains("[2] Loops"));
        assert!(!text.contains("Workflows & Loops"));
        assert!(text.contains("[3] Assistant"));
        assert!(text.contains("[M] Mouse: ON"));
        assert!(text.contains("[T] Theme: Default"));
        assert!(!text.contains("Durable Supervisor"));
        assert!(!text.contains("VRAM"));

        // [T] cycles theme
        handle_key_event(KeyEvent::from(KeyCode::Char('T')), &mut app).unwrap();
        assert_eq!(app.theme.name, ThemeName::Kanagawa);

        // [M] toggles mouse capture
        let act = handle_key_event(KeyEvent::from(KeyCode::Char('M')), &mut app).unwrap();
        assert_eq!(act, KeyAction::SetMouseCapture(false));
        assert!(!app.mouse_captured);

        // Pressing '2' on Board switches to Workflows tab
        handle_key_event(KeyEvent::from(KeyCode::Char('2')), &mut app).unwrap();
        assert_eq!(app.active_tab, TopTab::Workflows);

        // Re-render in Workflows tab and click SubTab(1) to switch to Blocks
        terminal.draw(|f| app.render(f)).unwrap();
        let blocks_rect = Rect::new(28, 4, 10, 1);
        app.hit_map.push(blocks_rect, HitTarget::SubTab(1));
        handle_mouse_event(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 30,
                row: 4,
                modifiers: KeyModifiers::NONE,
            },
            &mut app,
        )
        .unwrap();
        assert_eq!(app.workflow_tui.sub_tab, WorkflowSubTab::Blocks);

        // F3 switches to Assistant tab and renders live assistant UI
        handle_key_event(KeyEvent::from(KeyCode::F(3)), &mut app).unwrap();
        assert_eq!(app.active_tab, TopTab::Assistant);
        terminal.draw(|f| app.render(f)).unwrap();
        let ast_text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(ast_text.contains("[i] Type"));
    }

    #[test]
    fn clicking_a_project_tab_switches_board_project() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("orch.db");
        let mut app = TuiApp::with_paths(tmp.path().to_path_buf(), db_path, Theme::default());
        assert_eq!(app.board_tui.active_project, 0);
        app.hit_map
            .push(Rect::new(0, 0, 5, 1), HitTarget::ProjectTab(1));
        let click = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 1,
            row: 0,
            modifiers: KeyModifiers::NONE,
        };
        handle_mouse_event(click, &mut app).unwrap();
        assert_eq!(app.board_tui.active_project, 1);
        // Only the Board tab reacts.
        app.active_tab = TopTab::Workflows;
        app.board_tui.select_project(0);
        handle_mouse_event(click, &mut app).unwrap();
        assert_eq!(app.board_tui.active_project, 0);
    }

    #[test]
    fn loops_tab_registers_only_loops_and_blocks_subtab_hits() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("orch.db");
        let mut app = TuiApp::with_paths(tmp.path().to_path_buf(), db_path, Theme::default());
        app.active_tab = TopTab::Workflows;

        let backend = TestBackend::new(120, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| app.render(f)).unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(text.contains("[1] Loops"));
        assert!(text.contains("[2] Blocks"));
        assert!(!text.contains("Pipelines"));
        assert!(!text.contains("[3] Blocks"));

        let mut subtab_targets = Vec::new();
        for row in 0..30u16 {
            for col in 0..120u16 {
                if let Some(HitTarget::SubTab(n)) = app.hit_map.hit_test(col, row) {
                    if !subtab_targets.contains(n) {
                        subtab_targets.push(*n);
                    }
                }
            }
        }
        subtab_targets.sort_unstable();
        assert_eq!(subtab_targets, vec![0, 1]);
    }

    #[test]
    fn loops_tab_clicks_map_subtab_zero_to_loops_and_one_to_blocks() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("orch.db");
        let mut app = TuiApp::with_paths(tmp.path().to_path_buf(), db_path, Theme::default());
        app.active_tab = TopTab::Workflows;
        app.workflow_tui.sub_tab = WorkflowSubTab::Blocks;
        app.hit_map.push(Rect::new(0, 0, 5, 1), HitTarget::SubTab(0));
        app.hit_map.push(Rect::new(10, 0, 5, 1), HitTarget::SubTab(1));
        let click = |col| MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: col,
            row: 0,
            modifiers: KeyModifiers::NONE,
        };
        handle_mouse_event(click(1), &mut app).unwrap();
        assert_eq!(app.workflow_tui.sub_tab, WorkflowSubTab::Loops);
        handle_mouse_event(click(11), &mut app).unwrap();
        assert_eq!(app.workflow_tui.sub_tab, WorkflowSubTab::Blocks);
    }

    #[test]
    fn key_three_is_ignored_inside_loops_tab() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("orch.db");
        let mut app = TuiApp::with_paths(tmp.path().to_path_buf(), db_path, Theme::default());
        app.active_tab = TopTab::Workflows;
        handle_key_event(KeyEvent::from(KeyCode::Char('2')), &mut app).unwrap();
        assert_eq!(app.workflow_tui.sub_tab, WorkflowSubTab::Blocks);
        handle_key_event(KeyEvent::from(KeyCode::Char('3')), &mut app).unwrap();
        assert_eq!(app.active_tab, TopTab::Workflows);
        assert_eq!(app.workflow_tui.sub_tab, WorkflowSubTab::Blocks);
        handle_key_event(KeyEvent::from(KeyCode::Char('1')), &mut app).unwrap();
        assert_eq!(app.workflow_tui.sub_tab, WorkflowSubTab::Loops);
    }
}
