pub mod assistant;
pub mod board;
pub mod keys;
pub mod launch;
pub mod markdown;
pub mod mouse;
pub mod projects;
pub mod text_input;
pub mod theme;
pub mod ticket_form;
pub mod ui;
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
use mouse::{copy_to_clipboard, ActionId, HitMap, HitTarget};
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
use ui::{Clock, Toast};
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
    pub toast: Option<Toast>,
    /// Scroll offset of the `?` window while it is open.
    pub keys_modal: Option<u16>,
    clock: Clock,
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
        let mut assistant_tui = AssistantTuiState::new(
            root_path.clone(),
            db_path.clone(),
            assistant_cfg,
            assistant_key,
        );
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
            toast: None,
            keys_modal: None,
            clock: Box::new(Instant::now),
        }
    }

    /// Replaces the time source (tests inject a fake clock).
    pub fn set_clock(&mut self, clock: Clock) {
        self.clock = clock;
    }

    pub fn set_toast(&mut self, text: impl Into<String>) {
        self.toast = Some(Toast::new(text, (self.clock)()));
    }

    /// Moves the per-tab status messages into the global toast and drops it once expired.
    fn sync_toast(&mut self) {
        let board = self.board_tui.status_message.take();
        let workflows = self.workflow_tui.status_message.take();
        let assistant = self.assistant_tui.status_message.take();
        // The active tab's message wins if several arrived in the same frame.
        let (first, second, third) = match self.active_tab {
            TopTab::Board => (board, workflows, assistant),
            TopTab::Workflows => (workflows, board, assistant),
            TopTab::Assistant => (assistant, board, workflows),
        };
        let pending = first.or(second).or(third);
        if let Some(msg) = pending {
            self.set_toast(msg);
        }
        let now = (self.clock)();
        if self.toast.as_ref().is_some_and(|t| t.is_expired(now)) {
            self.toast = None;
        }
    }

    /// True while a text field has focus: `?` must be typed, not open the help.
    pub fn in_text_input(&self) -> bool {
        match self.active_tab {
            TopTab::Board => matches!(
                self.board_tui.input_mode,
                board::BoardInputMode::NewTicket(_)
            ),
            TopTab::Workflows => self.workflow_tui.input_mode == InputMode::EditingText,
            TopTab::Assistant => !self.assistant_tui.is_normal_mode(),
        }
    }

    /// Screen name and sections (Global + the active screen) for the `?` window.
    pub fn keybindings(&self) -> (String, Vec<keys::KeySection>) {
        let ctx = match self.active_tab {
            TopTab::Board => self.board_tui.keybindings(),
            TopTab::Workflows => self.workflow_tui.keybindings(),
            TopTab::Assistant => self.assistant_tui.keybindings(),
        };
        let screen = ctx.screen.clone();
        (screen, keys::keybindings(ctx))
    }

    /// Single dispatch for clicks on `HitTarget::Action`; the equivalent key reaches the same handler.
    pub fn handle_action(&mut self, id: ActionId) -> Result<()> {
        match id {
            ActionId::Board(action) if self.active_tab == TopTab::Board => {
                if action == board::BoardAction::Summarize {
                    if let Some(BoardItem::Ticket(t)) = self.board_tui.selected_item() {
                        let tid = t.id.clone();
                        self.active_tab = TopTab::Assistant;
                        self.assistant_tui.start_summarize_ticket(&tid);
                    }
                    return Ok(());
                }
                self.board_tui.handle_action(action)
            }
            ActionId::Loops(action) if self.active_tab == TopTab::Workflows => {
                self.workflow_tui.handle_action(action);
                Ok(())
            }
            ActionId::Assistant(action) if self.active_tab == TopTab::Assistant => {
                let selected = match self.board_tui.selected_item() {
                    Some(BoardItem::Ticket(t)) => Some(t.id.clone()),
                    _ => None,
                };
                self.assistant_tui
                    .handle_ui_action(action, selected.as_deref());
                if action == assistant::AssistantUiAction::Apply {
                    let _ = self.board_tui.refresh(false);
                }
                Ok(())
            }
            ActionId::Board(_) | ActionId::Loops(_) | ActionId::Assistant(_) => Ok(()),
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
        self.sync_toast();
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
                self.workflow_tui
                    .render(frame, root_chunks[1], &self.theme, &mut self.hit_map);
            }
            TopTab::Assistant => {
                self.assistant_tui.has_selected_ticket =
                    matches!(self.board_tui.selected_item(), Some(BoardItem::Ticket(_)));
                self.assistant_tui
                    .render(frame, root_chunks[1], &self.theme, &mut self.hit_map);
            }
        }
        self.render_footer(frame, root_chunks[2]);
        if let Some(mut scroll) = self.keys_modal {
            let (screen, sections) = self.keybindings();
            keys::render_modal(frame, &screen, &sections, &mut scroll, &self.theme);
            self.keys_modal = Some(scroll);
        }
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
        let t1_lbl = " [2] Workflows & Loops ";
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

        self.hit_map
            .push(Rect::new(x0, row_y, w0, 1), HitTarget::TopTab(0));
        self.hit_map
            .push(Rect::new(x1, row_y, w1, 1), HitTarget::TopTab(1));
        self.hit_map
            .push(Rect::new(x2, row_y, w2, 1), HitTarget::TopTab(2));

        let theme_x = x2.saturating_add(w2).saturating_add(3);
        let theme_w = (theme_label.chars().count() + 2) as u16;
        let mouse_x = theme_x.saturating_add(theme_w).saturating_add(1);
        let mouse_w = (mouse_label.chars().count() + 2) as u16;
        self.hit_map
            .push(Rect::new(theme_x, row_y, theme_w, 1), HitTarget::CycleTheme);
        self.hit_map.push(
            Rect::new(mouse_x, row_y, mouse_w, 1),
            HitTarget::ToggleMouse,
        );
    }

    fn render_footer(&mut self, frame: &mut Frame, area: Rect) {
        let mouse_state = if self.mouse_captured { "ON" } else { "OFF" };
        let spans = vec![
            Span::styled(
                " [F1-F3/Alt+1-3] Tabs",
                Style::default().fg(self.theme.muted),
            ),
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
            Span::styled("[?] Keys", Style::default().fg(self.theme.muted)),
            Span::styled(" │ ", Style::default().fg(self.theme.border)),
            Span::styled("[q] Quit", Style::default().fg(self.theme.muted)),
        ];
        let toast_width = self
            .toast
            .as_ref()
            .map(|t| t.text.chars().count() as u16 + 2)
            .unwrap_or(0)
            .min(area.width / 2);
        let pending = self.assistant_tui.pending_actions.len();
        let notice = (pending > 0).then(|| {
            (
                format!("{pending} proposed action(s) — "),
                "[A] Apply",
                " │ ",
                "[D] Discard",
            )
        });
        let notice_width = notice
            .as_ref()
            .map(|(a, b, c, d)| {
                (a.chars().count() + b.len() + c.chars().count() + d.len()) as u16 + 1
            })
            .unwrap_or(0)
            .min(area.width);
        let [hints_area, notice_area, toast_area] = Layout::horizontal([
            Constraint::Min(0),
            Constraint::Length(notice_width),
            Constraint::Length(toast_width),
        ])
        .areas(area);
        frame.render_widget(Paragraph::new(Line::from(spans)), hints_area);
        if let Some((label, apply, sep, discard)) = notice {
            let warn = Style::default()
                .fg(self.theme.warning)
                .add_modifier(Modifier::BOLD);
            frame.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::styled(label, warn),
                    Span::styled(apply, Style::default().fg(self.theme.success)),
                    Span::styled(sep, Style::default().fg(self.theme.border)),
                    Span::styled(discard, Style::default().fg(self.theme.danger)),
                    Span::raw(" "),
                ]))
                .alignment(ratatui::layout::Alignment::Right),
                notice_area,
            );
            if self.active_tab == TopTab::Assistant {
                // Same semantics as the banner buttons.
                let dw = 11u16;
                let aw = 9u16;
                let end = notice_area.x + notice_area.width.saturating_sub(1);
                if end >= dw + aw + 3 {
                    let dx = end - dw;
                    let ax = dx - 3 - aw;
                    self.hit_map.push(
                        Rect::new(ax, area.y, aw, 1),
                        HitTarget::Action(ActionId::Assistant(assistant::AssistantUiAction::Apply)),
                    );
                    self.hit_map.push(
                        Rect::new(dx, area.y, dw, 1),
                        HitTarget::Action(ActionId::Assistant(
                            assistant::AssistantUiAction::Discard,
                        )),
                    );
                }
            } else {
                self.hit_map.push(notice_area, HitTarget::PendingNotice);
            }
        }
        if let Some(toast) = &self.toast {
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    format!("{} ", toast.text),
                    Style::default().fg(self.theme.success),
                )))
                .alignment(ratatui::layout::Alignment::Right),
                toast_area,
            );
        }
    }

    pub fn cycle_theme(&mut self) {
        let next = self.theme.name.next_builtin();
        self.theme = Theme::builtin(next);
        self.set_toast(format!("Theme: {}", self.theme.name.label()));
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
                WorkflowSubTab::Workflows => None,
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
        app.board_tui.poll_spawn_failures();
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

        let poll_ms = if app.assistant_tui.is_busy() {
            100
        } else {
            250
        };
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

    if let Some(scroll) = app.keys_modal.as_mut() {
        match key.code {
            KeyCode::Char('?') | KeyCode::Esc | KeyCode::Char('q') => app.keys_modal = None,
            KeyCode::Char('j') | KeyCode::Down => *scroll = scroll.saturating_add(1),
            KeyCode::Char('k') | KeyCode::Up => *scroll = scroll.saturating_sub(1),
            KeyCode::PageDown => *scroll = scroll.saturating_add(10),
            KeyCode::PageUp => *scroll = scroll.saturating_sub(10),
            _ => {}
        }
        return Ok(KeyAction::Continue);
    }
    if key.code == KeyCode::Char('?') && !app.in_text_input() {
        app.keys_modal = Some(0);
        return Ok(KeyAction::Continue);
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
            // Plain 1/2/3 switch top tabs when not inside Workflows (where 1/2/3 switch sub-tabs)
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
                app.set_toast(if app.mouse_captured {
                    "Mouse: ON"
                } else {
                    "Mouse: OFF (free text selection)"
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
                    app.set_toast(format!("Copied ({via})"));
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
                    HitTarget::SubTab(idx) if app.active_tab == TopTab::Workflows => {
                        app.workflow_tui.sub_tab = match idx {
                            0 => WorkflowSubTab::Workflows,
                            1 => WorkflowSubTab::Loops,
                            _ => WorkflowSubTab::Blocks,
                        };
                    }
                    HitTarget::ListRow(idx) if app.active_tab == TopTab::Board => {
                        app.board_tui.click_row(idx);
                    }
                    HitTarget::ProjectTab(idx) if app.active_tab == TopTab::Board => {
                        app.board_tui.select_project(idx);
                    }
                    HitTarget::AssistantInput(rect) if app.active_tab == TopTab::Assistant => {
                        app.assistant_tui.click_input(mouse.column, mouse.row, rect);
                    }
                    HitTarget::PendingNotice => app.active_tab = TopTab::Assistant,
                    HitTarget::Action(id) => app.handle_action(id)?,
                    HitTarget::CycleTheme => app.cycle_theme(),
                    HitTarget::ToggleMouse => {
                        app.mouse_captured = !app.mouse_captured;
                        return Ok(KeyAction::SetMouseCapture(app.mouse_captured));
                    }
                    HitTarget::CopySelected => {
                        if let Some(text) = app.active_copy_text() {
                            let via = copy_to_clipboard(&text)?;
                            app.set_toast(format!("Copied ({via})"));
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
                app.assistant_tui.scroll_at(mouse.column, mouse.row, -3);
            }
        },
        MouseEventKind::ScrollDown => match app.active_tab {
            TopTab::Board => app.board_tui.scroll_detail(3),
            TopTab::Workflows => {
                let _ = app.workflow_tui.handle_key(KeyEvent::from(KeyCode::Down))?;
            }
            TopTab::Assistant => {
                app.assistant_tui.scroll_at(mouse.column, mouse.row, 3);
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
        assert!(text.contains("[2] Workflows & Loops"));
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

        // Re-render in Workflows tab and click the rendered Blocks sub-tab
        terminal.draw(|f| app.render(f)).unwrap();
        let (col, row) = find_subtab_cell(&app, 2);
        handle_mouse_event(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: col,
                row,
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

    fn find_subtab_cell(app: &TuiApp, n: usize) -> (u16, u16) {
        for row in 0..30u16 {
            for col in 0..120u16 {
                if app.hit_map.hit_test(col, row) == Some(&HitTarget::SubTab(n)) {
                    return (col, row);
                }
            }
        }
        panic!("no hit rect for SubTab({n})");
    }

    #[test]
    fn workflows_tab_registers_three_subtab_hits_from_rendered_text() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("orch.db");
        let mut app = TuiApp::with_paths(tmp.path().to_path_buf(), db_path, Theme::default());
        app.active_tab = TopTab::Workflows;

        let rows = render_text(&mut app, 120, 30);
        let text = rows.join("\n");
        assert!(text.contains("[1] Workflows"));
        assert!(text.contains("[2] Loops"));
        assert!(text.contains("[3] Blocks"));
        assert!(!text.contains("Pipelines"));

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
        assert_eq!(subtab_targets, vec![0, 1, 2]);

        // Each hit rect starts on its rendered label.
        for (n, label) in [(0, "[1] Workflows"), (1, "[2] Loops"), (2, "[3] Blocks")] {
            let (col, row) = find_subtab_cell(&app, n);
            let line: Vec<char> = rows[row as usize].chars().collect();
            let at: String = line[col as usize..].iter().collect();
            assert!(at.trim_start().starts_with(label), "{n}: {at}");
        }
    }

    #[test]
    fn clicking_each_subtab_selects_its_target() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("orch.db");
        let mut app = TuiApp::with_paths(tmp.path().to_path_buf(), db_path, Theme::default());
        app.active_tab = TopTab::Workflows;
        render_text(&mut app, 120, 30);
        for (n, want) in [
            (0, WorkflowSubTab::Workflows),
            (2, WorkflowSubTab::Blocks),
            (1, WorkflowSubTab::Loops),
        ] {
            let (col, row) = find_subtab_cell(&app, n);
            handle_mouse_event(
                MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: col,
                    row,
                    modifiers: KeyModifiers::NONE,
                },
                &mut app,
            )
            .unwrap();
            assert_eq!(app.workflow_tui.sub_tab, want);
        }
    }

    #[test]
    fn digit_keys_switch_subtabs_inside_workflows_tab() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("orch.db");
        let mut app = TuiApp::with_paths(tmp.path().to_path_buf(), db_path, Theme::default());
        app.active_tab = TopTab::Workflows;
        assert_eq!(app.workflow_tui.sub_tab, WorkflowSubTab::Loops);
        handle_key_event(KeyEvent::from(KeyCode::Char('3')), &mut app).unwrap();
        assert_eq!(app.active_tab, TopTab::Workflows);
        assert_eq!(app.workflow_tui.sub_tab, WorkflowSubTab::Blocks);
        handle_key_event(KeyEvent::from(KeyCode::Char('1')), &mut app).unwrap();
        assert_eq!(app.workflow_tui.sub_tab, WorkflowSubTab::Workflows);
        handle_key_event(KeyEvent::from(KeyCode::Char('2')), &mut app).unwrap();
        assert_eq!(app.workflow_tui.sub_tab, WorkflowSubTab::Loops);
    }

    fn fake_clock() -> (Clock, std::rc::Rc<std::cell::Cell<Duration>>) {
        let base = Instant::now();
        let offset = std::rc::Rc::new(std::cell::Cell::new(Duration::ZERO));
        let o = offset.clone();
        (Box::new(move || base + o.get()), offset)
    }

    fn render_text(app: &mut TuiApp, w: u16, h: u16) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal.draw(|f| app.render(f)).unwrap();
        let buf = terminal.backend().buffer().clone();
        (0..h)
            .map(|y| (0..w).map(|x| buf[(x, y)].symbol().to_string()).collect())
            .collect()
    }

    #[test]
    fn toast_is_right_aligned_and_expires_after_five_seconds() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = TuiApp::with_paths(
            tmp.path().to_path_buf(),
            tmp.path().join("orch.db"),
            Theme::default(),
        );
        let (clock, offset) = fake_clock();
        app.set_clock(clock);
        app.set_toast("Saved");

        let rows = render_text(&mut app, 120, 30);
        let footer = rows.last().unwrap();
        assert!(footer.trim_end().ends_with("Saved"), "footer: {footer:?}");
        let toast_col = footer.find("Saved").unwrap();
        assert!(
            toast_col > 100,
            "toast should sit at the right edge, got col {toast_col}"
        );

        offset.set(Duration::from_millis(4900));
        assert!(render_text(&mut app, 120, 30)
            .last()
            .unwrap()
            .contains("Saved"));
        offset.set(Duration::from_secs(5));
        assert!(!render_text(&mut app, 120, 30)
            .last()
            .unwrap()
            .contains("Saved"));
        assert!(app.toast.is_none());
    }

    #[test]
    fn board_status_message_moves_to_global_footer_not_hint_line() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = TuiApp::with_paths(
            tmp.path().to_path_buf(),
            tmp.path().join("orch.db"),
            Theme::default(),
        );
        app.board_tui.status_message = Some("Ticket created: t-1".to_string());
        let rows = render_text(&mut app, 120, 30);
        assert!(app.board_tui.status_message.is_none());
        let footer = rows.last().unwrap();
        assert!(footer.trim_end().ends_with("Ticket created: t-1"));
        let occurrences = rows
            .iter()
            .filter(|r| r.contains("Ticket created: t-1"))
            .count();
        assert_eq!(occurrences, 1, "message must only appear in the footer");
    }

    #[test]
    fn clicking_an_action_matches_pressing_its_key() {
        let tmp = tempfile::tempdir().unwrap();
        let new_app = || {
            TuiApp::with_paths(
                tmp.path().to_path_buf(),
                tmp.path().join("orch.db"),
                Theme::default(),
            )
        };
        let action = board::BoardAction::New;

        let mut by_key = new_app();
        handle_key_event(KeyEvent::from(KeyCode::Char(action.key())), &mut by_key).unwrap();

        let mut by_click = new_app();
        by_click.hit_map.push(
            Rect::new(0, 0, 5, 1),
            HitTarget::Action(ActionId::Board(action)),
        );
        handle_mouse_event(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 1,
                row: 0,
                modifiers: KeyModifiers::NONE,
            },
            &mut by_click,
        )
        .unwrap();

        assert!(
            !by_key.board_tui.is_normal_mode(),
            "key must open the new-ticket input"
        );
        assert_eq!(by_click.board_tui.input_mode, by_key.board_tui.input_mode);
    }

    #[test]
    fn rendered_chrome_has_no_emoji() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = TuiApp::with_paths(
            tmp.path().to_path_buf(),
            tmp.path().join("orch.db"),
            Theme::default(),
        );
        for tab in [TopTab::Board, TopTab::Workflows, TopTab::Assistant] {
            app.active_tab = tab;
            ui::assert_no_emoji(&render_text(&mut app, 120, 30).join("\n"));
        }
    }

    fn press(app: &mut TuiApp, c: KeyCode) {
        handle_key_event(KeyEvent::from(c), app).unwrap();
    }

    fn new_app(tmp: &tempfile::TempDir) -> TuiApp {
        TuiApp::with_paths(
            tmp.path().to_path_buf(),
            tmp.path().join("orch.db"),
            Theme::default(),
        )
    }

    #[test]
    fn question_mark_opens_and_esc_q_or_question_mark_close_the_keys_window() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = new_app(&tmp);
        for closer in [KeyCode::Char('?'), KeyCode::Esc, KeyCode::Char('q')] {
            press(&mut app, KeyCode::Char('?'));
            assert!(app.keys_modal.is_some());
            let text = render_text(&mut app, 120, 40).join("\n");
            assert!(text.contains("Keybindings — Board & Runs"), "{text}");
            assert!(text.contains("Global"));
            press(&mut app, closer);
            assert!(app.keys_modal.is_none(), "{closer:?} must close");
        }
        // `q` closed the window instead of quitting the app.
        assert_eq!(app.active_tab, TopTab::Board);
    }

    #[test]
    fn keys_window_scrolls_with_j_and_k() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = new_app(&tmp);
        press(&mut app, KeyCode::Char('?'));
        render_text(&mut app, 120, 14);
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char('j'));
        render_text(&mut app, 120, 14);
        assert_eq!(app.keys_modal, Some(2));
        press(&mut app, KeyCode::Char('k'));
        assert_eq!(app.keys_modal, Some(1));
    }

    #[test]
    fn question_mark_is_typed_into_the_assistant_input() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = new_app(&tmp);
        app.active_tab = TopTab::Assistant;
        press(&mut app, KeyCode::Char('i'));
        press(&mut app, KeyCode::Char('?'));
        assert!(app.keys_modal.is_none());
        assert!(app.assistant_tui.input.text().contains('?'));
    }

    #[test]
    fn question_mark_is_typed_into_the_new_ticket_title() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = new_app(&tmp);
        press(&mut app, KeyCode::Char('n'));
        press(&mut app, KeyCode::Char('?'));
        assert!(app.keys_modal.is_none());
        assert!(matches!(
            &app.board_tui.input_mode,
            board::BoardInputMode::NewTicket(form) if form.title() == "?"
        ));
    }

    #[test]
    fn keys_window_content_differs_per_screen() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = new_app(&tmp);
        let mut screens = Vec::new();
        let open = |app: &mut TuiApp| {
            app.keys_modal = Some(0);
            let text = render_text(app, 140, 60).join("\n");
            app.keys_modal = None;
            text
        };
        screens.push(open(&mut app));
        app.active_tab = TopTab::Workflows;
        app.workflow_tui.sub_tab = WorkflowSubTab::Loops;
        screens.push(open(&mut app));
        app.workflow_tui.sub_tab = WorkflowSubTab::Blocks;
        screens.push(open(&mut app));
        app.active_tab = TopTab::Assistant;
        screens.push(open(&mut app));
        for needle in [
            "Keybindings — Board & Runs",
            "Keybindings — Loops › Loops",
            "Keybindings — Loops › Blocks",
            "Keybindings — Assistant",
        ] {
            assert_eq!(
                screens.iter().filter(|t| t.contains(needle)).count(),
                1,
                "{needle}"
            );
        }
        assert!(screens[1].contains("Run the selected loop"));
        assert!(!screens[2].contains("Run the selected loop"));
    }

    #[test]
    fn keys_window_shows_the_open_modal_shortcuts() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = new_app(&tmp);
        press(&mut app, KeyCode::Char('n'));
        app.board_tui.input_mode = board::BoardInputMode::StatusPicker {
            ticket_id: "x".into(),
            current: crate::tickets::TicketStatus::Ready,
            selected: 0,
        };
        press(&mut app, KeyCode::Char('?'));
        let text = render_text(&mut app, 120, 40).join("\n");
        assert!(
            text.contains("Keybindings — Board & Runs — Set status"),
            "{text}"
        );
    }

    #[test]
    fn footer_lists_the_keys_shortcut_and_board_hints_come_from_keybindings() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = new_app(&tmp);
        let rows = render_text(&mut app, 140, 30);
        assert!(rows.last().unwrap().contains("[?] Keys"));
        let hints = keys::hint_line(&app.board_tui.keybindings().tab_sections);
        assert_eq!(
            hints,
            "[r] Sync [n] New [s] Set status [e] Edit [l] Loop [x] Stop [o] Log [d] Done"
        );
        assert!(rows.iter().any(|r| r.contains(&hints)));
    }

    fn app_with_pending() -> TuiApp {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("orch.db");
        let mut app = TuiApp::with_paths(tmp.path().to_path_buf(), db_path, Theme::default());
        std::mem::forget(tmp);
        app.assistant_tui.pending_actions = vec![assistant_action_fixture()];
        app
    }

    fn assistant_action_fixture() -> crate::assistant::context::AssistantAction {
        serde_json::from_str(
            r#"{"action":"create_ticket","id":"01","feature":"api","title":"T","status":"ready"}"#,
        )
        .unwrap()
    }

    fn footer_text(app: &mut TuiApp) -> String {
        let mut terminal = Terminal::new(TestBackend::new(140, 30)).unwrap();
        terminal.draw(|f| app.render(f)).unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect()
    }

    #[test]
    fn board_d_keeps_pending_and_footer_warns() {
        let mut app = app_with_pending();
        assert_eq!(app.active_tab, TopTab::Board);
        let text = footer_text(&mut app);
        assert!(text.contains("1 proposed action(s) — [A] Apply │ [D] Discard"));
        handle_key_event(KeyEvent::from(KeyCode::Char('D')), &mut app).unwrap();
        assert_eq!(app.assistant_tui.pending_actions.len(), 1);
    }

    #[test]
    fn clicking_footer_notice_outside_assistant_opens_assistant() {
        let mut app = app_with_pending();
        footer_text(&mut app);
        let (w, h) = (140u16, 30u16);
        let col = w - 20;
        let row = h - 1;
        assert_eq!(
            app.hit_map.hit_test(col, row),
            Some(&HitTarget::PendingNotice)
        );
        handle_mouse_event(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: col,
                row,
                modifiers: KeyModifiers::NONE,
            },
            &mut app,
        )
        .unwrap();
        assert_eq!(app.active_tab, TopTab::Assistant);
        assert_eq!(app.assistant_tui.pending_actions.len(), 1);
    }

    fn expected_key_token(id: &ActionId) -> String {
        use assistant::AssistantUiAction as A;
        use workflows::LoopAction as L;
        match id {
            ActionId::Board(a) => a.key().to_string(),
            ActionId::Loops(a) => match a {
                L::MaxCyclesDec => "-",
                L::MaxCyclesInc => "+",
                L::AddLlmStage => "L",
                L::AddGateStage => "G",
                L::RemoveStage => "d",
                L::Toml => "v",
                L::SelectStage(_) | L::OpenSettings => "Enter",
            }
            .to_string(),
            ActionId::Assistant(a) => match a {
                A::Plan => "p",
                A::Summarize => "s",
                A::Clear => "c",
                A::AskBlocked => "b",
                A::Send => "Enter",
                A::Apply => "A",
                A::Discard => "D",
            }
            .to_string(),
        }
    }

    fn has_key(sections: &[keys::KeySection], token: &str) -> bool {
        sections
            .iter()
            .flat_map(|s| s.entries.iter())
            .any(|e| e.key.split(['/', ' ']).any(|k| k == token))
    }

    fn seeded_ticket(
        repo: &str,
        id: &str,
        status: crate::tickets::TicketStatus,
    ) -> crate::tickets::TicketRecord {
        crate::tickets::TicketRecord {
            id: id.to_string(),
            repo_root: repo.to_string(),
            feature: "general".to_string(),
            title: format!("Ticket {id}"),
            status,
            blocked_by: vec![],
            files: vec![],
            workflow: None,
            gate_cmds: vec![],
            domain: vec![],
            priority: "normal".to_string(),
            source_path: None,
            content_hash: None,
            briefing_md: String::new(),
            active_loop_run_id: None,
            last_cycle: None,
            last_stage: None,
            last_verdict: None,
            summary_md: None,
            worktree_path: None,
            created_at_ms: 100,
            updated_at_ms: 100,
        }
    }

    #[test]
    fn every_screen_has_no_emoji_no_panic_and_every_clickable_action_has_a_key() {
        use crate::tickets::TicketStatus as S;
        let tmp = tempfile::tempdir().unwrap();
        let repo = std::fs::canonicalize(tmp.path()).unwrap();
        let repo_str = repo.to_string_lossy().to_string();
        let db_path = tmp.path().join("orch.db");
        let store = crate::orch::store::OrchStore::open(&db_path).unwrap();
        let statuses = [
            S::Backlog,
            S::Ready,
            S::Running,
            S::NeedsDecision,
            S::Merged,
            S::Done,
            S::Failed,
            S::Cancelled,
        ];
        for (i, st) in statuses.into_iter().enumerate() {
            let mut t = seeded_ticket(&repo_str, &format!("{:02}", i + 1), st);
            if st == S::Running {
                t.active_loop_run_id = Some("run-1".to_string());
                t.last_cycle = Some(2);
                t.last_stage = Some("worker".to_string());
            }
            if st == S::Ready {
                t.blocked_by = vec!["03".to_string()];
            }
            store.create_ticket(&t).unwrap();
        }
        store
            .register_loop(&crate::orch::store::LoopRunRecord {
                run_id: "run-1".to_string(),
                workflow: "w".to_string(),
                dir: String::new(),
                status: "running".to_string(),
                caller_terminal: None,
                caller_created_ms: None,
                engine_pid: None,
                engine_start_ticks: None,
                orch_run_id: None,
                notify_state: "none".to_string(),
                created_at_ms: 1,
                updated_at_ms: 1,
            })
            .unwrap();
        store
            .register_loop(&crate::orch::store::LoopRunRecord {
                run_id: "run-2".to_string(),
                workflow: "pipe".to_string(),
                dir: String::new(),
                status: "paused".to_string(),
                caller_terminal: None,
                caller_created_ms: None,
                engine_pid: None,
                engine_start_ticks: None,
                orch_run_id: None,
                notify_state: "none".to_string(),
                created_at_ms: 2,
                updated_at_ms: 2,
            })
            .unwrap();
        drop(store);

        // Loop, workflow with a paused run (with step executions), role and gate (Blocks).
        let loops_dir = repo.join(".loops");
        for sub in [
            "loops",
            "workflows",
            "roles",
            "gates",
            "workflow-runs/run-2",
        ] {
            std::fs::create_dir_all(loops_dir.join(sub)).unwrap();
        }
        std::fs::write(
            loops_dir.join("loops/sample.toml"),
            "name = \"sample\"\nmax_cycles = 3\n\n\
             [[stages]]\nid = \"implement\"\nrole = \"worker\"\nedits = true\nnext = \"gate\"\n\n\
             [[stages]]\nid = \"gate\"\nchecks = [\"cargo test\"]\nwrites = \"gate.log\"\n\
             on_pass = \"review\"\non_fail = \"implement\"\n\n\
             [[stages]]\nid = \"review\"\nrole = \"reviewer\"\nreads = [\"gate.log\"]\n",
        )
        .unwrap();
        std::fs::write(
            loops_dir.join("workflows/pipe.toml"),
            "name = \"pipe\"\ndescription = \"demo\"\n\n\
             [[steps]]\nid = \"s1\"\nloop = \"sample\"\nprompt = \"Step 1\"\n\n\
             [[steps]]\nid = \"s2\"\nloop = \"sample\"\nprompt = \"Step 2\"\n",
        )
        .unwrap();
        std::fs::write(
            loops_dir.join("roles/custom.md"),
            "Custom role.\nVERDICT: PASS\n",
        )
        .unwrap();
        std::fs::write(
            loops_dir.join("gates/fmt.toml"),
            "name = \"fmt\"\nchecks = [\"cargo fmt --check\"]\n",
        )
        .unwrap();
        {
            use crate::loops::pipeline::{
                save_pipeline_state, StepOutcomeStatus, StepRunRecord, WorkflowRunState,
                WorkflowRunStatus, PIPELINE_STATE_SCHEMA_VERSION,
            };
            let step = |i: usize, status| StepRunRecord {
                step_index: i,
                step_id: format!("s{}", i + 1),
                loop_name: "sample".to_string(),
                loop_run_id: None,
                status,
                committed_sha: None,
                prompt_override: None,
                reason: None,
            };
            save_pipeline_state(
                &loops_dir.join("workflow-runs/run-2"),
                &WorkflowRunState {
                    schema_version: PIPELINE_STATE_SCHEMA_VERSION,
                    pipeline_run_id: "run-2".to_string(),
                    workflow_name: "pipe".to_string(),
                    status: WorkflowRunStatus::Paused,
                    branch: "workflow/pipe-run-2".to_string(),
                    base_commit: "abc".to_string(),
                    current_head_commit: "abc".to_string(),
                    current_step_index: 1,
                    started_at_ms: 1000,
                    finished_at_ms: None,
                    steps: vec![
                        step(0, StepOutcomeStatus::Pass),
                        step(1, StepOutcomeStatus::Escalate),
                    ],
                    active_loop_run_id: None,
                    runner_pid: None,
                },
            )
            .unwrap();
        }

        let mut app = TuiApp::with_paths(repo.clone(), db_path, Theme::default());
        let _ = app.board_tui.refresh(false);

        let mut seen = 0usize;
        let mut sweep = |app: &mut TuiApp, label: &str| {
            for (w, h) in [(120u16, 30u16), (80, 24)] {
                let text = render_text(app, w, h).join("\n");
                ui::assert_no_emoji(&text);
                let (_, sections) = app.keybindings();
                for id in app.hit_map.actions() {
                    let token = expected_key_token(&id);
                    assert!(
                        has_key(&sections, &token),
                        "{label} {w}x{h}: {id:?} has no key `{token}` in the keybindings"
                    );
                    seen += 1;
                }
                app.keys_modal = Some(0);
                let text = render_text(app, w, h).join("\n");
                ui::assert_no_emoji(&text);
                app.keys_modal = None;
            }
        };

        app.active_tab = TopTab::Board;
        sweep(&mut app, "board");
        app.workflow_tui.sub_tab = WorkflowSubTab::Workflows;
        app.active_tab = TopTab::Workflows;
        assert!(app
            .workflow_tui
            .active_workflow()
            .and_then(|w| w.run_state.as_ref())
            .is_some_and(|s| s.status == crate::loops::pipeline::WorkflowRunStatus::Paused));
        sweep(&mut app, "workflows");
        app.workflow_tui.sub_tab = WorkflowSubTab::Loops;
        app.workflow_tui.active_loop_idx = app
            .workflow_tui
            .loops
            .iter()
            .position(|l| l.name == "sample")
            .expect("seeded loop is loaded");
        render_text(&mut app, 120, 30);
        assert!(
            app.hit_map
                .actions()
                .iter()
                .any(|a| matches!(a, ActionId::Loops(_))),
            "the seeded loop must register clickable Loops actions"
        );
        sweep(&mut app, "loops");
        app.workflow_tui.sub_tab = WorkflowSubTab::Blocks;
        sweep(&mut app, "blocks");

        app.active_tab = TopTab::Assistant;
        sweep(&mut app, "assistant empty");
        let empty_actions = {
            render_text(&mut app, 120, 30);
            app.hit_map.actions()
        };
        assert!(empty_actions.contains(&ActionId::Assistant(
            assistant::AssistantUiAction::AskBlocked
        )));

        app.assistant_tui.pending_actions = vec![assistant_action_fixture()];
        sweep(&mut app, "assistant pending");
        assert!(seen > 0, "the sweep must have checked some actions");
    }
}
