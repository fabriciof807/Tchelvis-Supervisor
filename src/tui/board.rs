use crate::loops::state::{load_state, RunState, RunStatus};
use crate::orch::store::{LoopRunRecord, OrchStore};
use crate::tickets::markdown::{
    materialize_ticket_file, sha256_hex, sync_repo_tickets, update_ticket_frontmatter_file,
};
use crate::tickets::{
    unmet_dependencies, TicketBoardColumn, TicketPatch, TicketRecord, TicketStatus,
};
use crate::tui::markdown::render_markdown;
use crate::tui::mouse::{HitMap, HitTarget};
use crate::tui::theme::Theme;
use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};
use ratatui::Frame;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone)]
pub enum BoardItem {
    Ticket(TicketRecord),
    StandaloneRun(LoopRunRecord),
}

#[derive(Debug, Clone)]
pub enum BoardRow {
    GroupHeader {
        label: String,
        count: usize,
        collapsible_done: bool,
    },
    Item(usize),
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum BoardInputMode {
    #[default]
    Normal,
    NewTicketTitle {
        buf: String,
    },
    LogModal {
        title: String,
        lines: Vec<String>,
        scroll: u16,
    },
    StatusPicker {
        ticket_id: String,
        current: TicketStatus,
        selected: usize,
    },
}

/// Statuses a user may pick by hand. `running`/`merged` belong to the loop and
/// `failed` is an execution result, so they are not manual targets.
pub const MANUAL_STATUS_TARGETS: [TicketStatus; 5] = [
    TicketStatus::Backlog,
    TicketStatus::Ready,
    TicketStatus::NeedsDecision,
    TicketStatus::Done,
    TicketStatus::Cancelled,
];

pub struct BoardTuiState {
    pub repo_root: PathBuf,
    pub db_path: PathBuf,
    pub tickets: Vec<TicketRecord>,
    pub loop_runs: Vec<LoopRunRecord>,
    pub run_states: BTreeMap<String, RunState>,
    pub items: Vec<BoardItem>,
    pub rows: Vec<BoardRow>,
    pub selected_row: usize,
    pub done_collapsed: bool,
    pub detail_scroll: u16,
    pub input_mode: BoardInputMode,
    pub pending_editor: Option<PathBuf>,
    pub status_message: Option<String>,
}

fn unix_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

impl BoardTuiState {
    pub fn new(repo_root: PathBuf, db_path: PathBuf) -> Self {
        let mut state = Self {
            repo_root,
            db_path,
            tickets: Vec::new(),
            loop_runs: Vec::new(),
            run_states: BTreeMap::new(),
            items: Vec::new(),
            rows: Vec::new(),
            selected_row: 0,
            done_collapsed: true,
            detail_scroll: 0,
            input_mode: BoardInputMode::Normal,
            pending_editor: None,
            status_message: None,
        };
        let _ = state.refresh(false);
        state
    }

    pub fn is_normal_mode(&self) -> bool {
        matches!(self.input_mode, BoardInputMode::Normal)
    }

    pub fn header_counts(&self) -> (usize, usize, usize, usize) {
        let active_loops = self
            .loop_runs
            .iter()
            .filter(|r| r.status == "RUNNING")
            .count();
        let running_tickets = self
            .tickets
            .iter()
            .filter(|t| t.status == TicketStatus::Running)
            .count();
        let ready_tickets = self
            .tickets
            .iter()
            .filter(|t| matches!(t.status, TicketStatus::Ready | TicketStatus::NeedsDecision))
            .count();
        let done_tickets = self
            .tickets
            .iter()
            .filter(|t| t.status.is_complete())
            .count();
        (active_loops, running_tickets, ready_tickets, done_tickets)
    }

    pub fn refresh(&mut self, sync_fs: bool) -> Result<()> {
        let store = OrchStore::open(&self.db_path)?;
        let now_ms = unix_now_ms();
        if sync_fs {
            match sync_repo_tickets(&store, &self.repo_root, now_ms) {
                Ok(rep) => {
                    if !rep.warnings.is_empty() {
                        self.status_message = Some(format!(
                            "Sync: +{} ~{} ({} warnings)",
                            rep.created,
                            rep.updated,
                            rep.warnings.len()
                        ));
                    } else {
                        self.status_message = Some(format!(
                            "Sync: +{} ~{} ={}",
                            rep.created, rep.updated, rep.unchanged
                        ));
                    }
                }
                Err(e) => {
                    self.status_message = Some(format!("Sync error: {e}"));
                }
            }
        }

        let canon_root =
            fs::canonicalize(&self.repo_root).unwrap_or_else(|_| self.repo_root.clone());
        let root_str = canon_root.to_string_lossy().to_string();
        let mut tickets = store.list_tickets(Some(&root_str), None, None)?;
        let legacy = store.list_tickets(Some(""), None, None)?;
        for t in legacy {
            if !tickets.iter().any(|x| x.id == t.id) {
                tickets.push(t);
            }
        }
        self.tickets = tickets;
        self.loop_runs = store.list_loops()?;
        self.run_states.clear();
        for rec in &self.loop_runs {
            let dir = Path::new(&rec.dir);
            if dir.is_dir() {
                if let Ok(st) = load_state(dir) {
                    self.run_states.insert(rec.run_id.clone(), st);
                }
            }
        }

        self.rebuild_rows();
        Ok(())
    }

    pub fn rebuild_rows(&mut self) {
        self.items.clear();
        self.rows.clear();

        let mut in_progress = Vec::new();
        let mut ready_blocked = Vec::new();
        let mut backlog = Vec::new();
        let mut done = Vec::new();
        let mut linked_runs = BTreeSet::new();

        for t in &self.tickets {
            if let Some(ref rid) = t.active_loop_run_id {
                linked_runs.insert(rid.clone());
            }
            match t.status.board_column() {
                TicketBoardColumn::InProgress => in_progress.push(t.clone()),
                TicketBoardColumn::ReadyOrBlocked => ready_blocked.push(t.clone()),
                TicketBoardColumn::Backlog => backlog.push(t.clone()),
                TicketBoardColumn::Done => done.push(t.clone()),
            }
        }

        self.push_ticket_group("In Progress", in_progress, false, false);
        self.push_ticket_group("Ready / Blocked", ready_blocked, false, false);
        self.push_ticket_group("Backlog", backlog, false, false);
        self.push_ticket_group("Done", done, true, self.done_collapsed);

        let standalone: Vec<LoopRunRecord> = self
            .loop_runs
            .iter()
            .rev()
            .filter(|r| !linked_runs.contains(&r.run_id))
            .take(10)
            .cloned()
            .collect();
        if !standalone.is_empty() {
            self.rows.push(BoardRow::GroupHeader {
                label: "Runs Avulsos".to_string(),
                count: standalone.len(),
                collapsible_done: false,
            });
            for run in standalone {
                let idx = self.items.len();
                self.items.push(BoardItem::StandaloneRun(run));
                self.rows.push(BoardRow::Item(idx));
            }
        }

        if self.rows.is_empty() {
            self.selected_row = 0;
        } else if self.selected_row >= self.rows.len() {
            self.selected_row = self.rows.len().saturating_sub(1);
        }
        if matches!(
            self.rows.get(self.selected_row),
            Some(BoardRow::GroupHeader { .. })
        ) {
            if let Some(first_item) = self
                .rows
                .iter()
                .position(|r| matches!(r, BoardRow::Item(_)))
            {
                self.selected_row = first_item;
            }
        }
    }

    fn push_ticket_group(
        &mut self,
        label: &str,
        tickets: Vec<TicketRecord>,
        collapsible_done: bool,
        collapsed: bool,
    ) {
        if tickets.is_empty() && !collapsible_done {
            return;
        }
        self.rows.push(BoardRow::GroupHeader {
            label: label.to_string(),
            count: tickets.len(),
            collapsible_done,
        });
        if collapsed {
            return;
        }
        for t in tickets {
            let idx = self.items.len();
            self.items.push(BoardItem::Ticket(t));
            self.rows.push(BoardRow::Item(idx));
        }
    }

    pub fn selected_item(&self) -> Option<&BoardItem> {
        match self.rows.get(self.selected_row) {
            Some(BoardRow::Item(idx)) => self.items.get(*idx),
            _ => None,
        }
    }

    pub fn click_row(&mut self, row_idx: usize) {
        if row_idx >= self.rows.len() {
            return;
        }
        self.selected_row = row_idx;
        self.detail_scroll = 0;
        if let Some(BoardRow::GroupHeader {
            collapsible_done: true,
            ..
        }) = self.rows.get(row_idx)
        {
            self.done_collapsed = !self.done_collapsed;
            self.rebuild_rows();
        }
    }

    pub fn scroll_detail(&mut self, delta: i16) {
        if let BoardInputMode::LogModal {
            ref lines,
            ref mut scroll,
            ..
        } = self.input_mode
        {
            let max_scroll = lines.len().saturating_sub(5) as u16;
            if delta < 0 {
                *scroll = scroll.saturating_sub((-delta) as u16);
            } else {
                *scroll = (*scroll).saturating_add(delta as u16).min(max_scroll);
            }
            return;
        }
        if delta < 0 {
            self.detail_scroll = self.detail_scroll.saturating_sub((-delta) as u16);
        } else {
            self.detail_scroll = self.detail_scroll.saturating_add(delta as u16);
        }
    }

    pub fn active_copy_text(&self) -> Option<String> {
        match self.selected_item()? {
            BoardItem::Ticket(t) => {
                let mut text = format!("{} — {} [{}]", t.id, t.title, t.status.as_str());
                if let Some(ref s) = t.summary_md {
                    if !s.trim().is_empty() {
                        text.push_str("\n\n");
                        text.push_str(s.trim());
                    }
                } else if !t.briefing_md.trim().is_empty() {
                    text.push_str("\n\n");
                    text.push_str(t.briefing_md.trim());
                }
                Some(text)
            }
            BoardItem::StandaloneRun(r) => {
                Some(format!("{} ({} [{}])", r.run_id, r.workflow, r.status))
            }
        }
    }

    pub fn complete_editor(&mut self, res: Result<()>) {
        match res {
            Ok(()) => {
                let _ = self.refresh(true);
                self.status_message = Some("Briefing updated".to_string());
            }
            Err(e) => {
                self.status_message = Some(format!("Editor failed: {e}"));
            }
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> Result<()> {
        match &mut self.input_mode {
            BoardInputMode::LogModal { lines, scroll, .. } => {
                let max_scroll = lines.len().saturating_sub(5) as u16;
                match key.code {
                    KeyCode::Esc | KeyCode::Char('o') | KeyCode::Char('q') => {
                        self.input_mode = BoardInputMode::Normal;
                    }
                    KeyCode::Up | KeyCode::Char('k') => {
                        *scroll = scroll.saturating_sub(1);
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        *scroll = (*scroll).saturating_add(1).min(max_scroll);
                    }
                    KeyCode::PageUp => {
                        *scroll = scroll.saturating_sub(10);
                    }
                    KeyCode::PageDown => {
                        *scroll = (*scroll).saturating_add(10).min(max_scroll);
                    }
                    _ => {}
                }
                return Ok(());
            }
            BoardInputMode::NewTicketTitle { buf } => {
                match key.code {
                    KeyCode::Esc => {
                        self.input_mode = BoardInputMode::Normal;
                    }
                    KeyCode::Backspace => {
                        buf.pop();
                    }
                    KeyCode::Char(c) => {
                        buf.push(c);
                    }
                    KeyCode::Enter => {
                        let title = buf.trim().to_string();
                        self.input_mode = BoardInputMode::Normal;
                        if !title.is_empty() {
                            self.create_quick_ticket(&title)?;
                        }
                    }
                    _ => {}
                }
                return Ok(());
            }
            BoardInputMode::StatusPicker {
                ticket_id,
                selected,
                ..
            } => {
                match key.code {
                    KeyCode::Esc | KeyCode::Char('q') => {
                        self.input_mode = BoardInputMode::Normal;
                    }
                    KeyCode::Up | KeyCode::Char('k') => {
                        *selected = selected.saturating_sub(1);
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        *selected = (*selected + 1).min(MANUAL_STATUS_TARGETS.len() - 1);
                    }
                    KeyCode::Enter => {
                        let id = ticket_id.clone();
                        let target = MANUAL_STATUS_TARGETS[*selected];
                        self.input_mode = BoardInputMode::Normal;
                        self.apply_status_choice(&id, target)?;
                    }
                    _ => {}
                }
                return Ok(());
            }
            BoardInputMode::Normal => {}
        }

        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                if self.selected_row > 0 {
                    self.selected_row -= 1;
                    self.detail_scroll = 0;
                }
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if self.selected_row + 1 < self.rows.len() {
                    self.selected_row += 1;
                    self.detail_scroll = 0;
                }
            }
            KeyCode::PageDown | KeyCode::Char('J') => {
                self.detail_scroll = self.detail_scroll.saturating_add(5);
            }
            KeyCode::PageUp | KeyCode::Char('K') => {
                self.detail_scroll = self.detail_scroll.saturating_sub(5);
            }
            KeyCode::Char('d') => {
                self.done_collapsed = !self.done_collapsed;
                self.rebuild_rows();
            }
            KeyCode::Enter => {
                if matches!(
                    self.rows.get(self.selected_row),
                    Some(BoardRow::GroupHeader {
                        collapsible_done: true,
                        ..
                    })
                ) {
                    self.done_collapsed = !self.done_collapsed;
                    self.rebuild_rows();
                }
            }
            KeyCode::Char('r') => {
                self.refresh(true)?;
            }
            KeyCode::Char('n') => {
                self.input_mode = BoardInputMode::NewTicketTitle { buf: String::new() };
            }
            KeyCode::Char('s') => {
                self.open_status_picker();
            }
            KeyCode::Char('e') => {
                self.open_selected_in_editor()?;
            }
            KeyCode::Char('o') => {
                self.open_log_modal()?;
            }
            KeyCode::Char('l') => {
                self.launch_selected_loop()?;
            }
            KeyCode::Char('x') => {
                self.stop_selected_loop()?;
            }
            _ => {}
        }
        Ok(())
    }

    fn create_quick_ticket(&mut self, title: &str) -> Result<()> {
        let store = OrchStore::open(&self.db_path)?;
        let now_ms = unix_now_ms();
        let canon_root =
            fs::canonicalize(&self.repo_root).unwrap_or_else(|_| self.repo_root.clone());
        let local_id = format!("t-{}", now_ms % 1_000_000);
        let id = format!("general/{local_id}");
        let mut record = TicketRecord {
            id,
            repo_root: canon_root.to_string_lossy().to_string(),
            feature: "general".to_string(),
            title: title.to_string(),
            status: TicketStatus::Ready,
            blocked_by: Vec::new(),
            files: Vec::new(),
            workflow: Some("implement-gate-review".to_string()),
            gate_cmds: Vec::new(),
            priority: "normal".to_string(),
            source_path: None,
            content_hash: None,
            briefing_md: format!("## Goal\n{title}\n"),
            active_loop_run_id: None,
            last_cycle: None,
            last_stage: None,
            last_verdict: None,
            summary_md: None,
            worktree_path: None,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
        };
        let path = materialize_ticket_file(&canon_root, &record)?;
        let raw = fs::read_to_string(&path)?;
        record.source_path = Some(path.to_string_lossy().to_string());
        record.content_hash = Some(sha256_hex(&raw));
        store.create_ticket(&record)?;
        self.refresh(false)?;
        self.status_message = Some(format!("Ticket created: {}", record.id));
        Ok(())
    }

    fn open_status_picker(&mut self) {
        let Some(BoardItem::Ticket(ticket)) = self.selected_item().cloned() else {
            self.status_message = Some("Select a ticket to change status".to_string());
            return;
        };
        let loop_active = ticket.active_loop_run_id.as_ref().is_some_and(|rid| {
            self.loop_runs
                .iter()
                .any(|r| &r.run_id == rid && r.status == "RUNNING")
        });
        if loop_active {
            self.status_message =
                Some("Loop running: stop it with [x] before changing status".to_string());
            return;
        }
        let selected = MANUAL_STATUS_TARGETS
            .iter()
            .position(|s| *s == ticket.status)
            .unwrap_or(0);
        self.input_mode = BoardInputMode::StatusPicker {
            ticket_id: ticket.id,
            current: ticket.status,
            selected,
        };
    }

    fn apply_status_choice(&mut self, ticket_id: &str, target: TicketStatus) -> Result<()> {
        if !MANUAL_STATUS_TARGETS.contains(&target) {
            return Ok(());
        }
        let store = OrchStore::open(&self.db_path)?;
        let Some(current) = store.get_ticket(ticket_id)? else {
            self.status_message = Some(format!("Ticket not found: {ticket_id}"));
            return Ok(());
        };
        if current.status == target {
            self.status_message = Some("Status unchanged".to_string());
            return Ok(());
        }
        let updated = store.update_ticket(
            ticket_id,
            &TicketPatch {
                status: Some(target),
                ..Default::default()
            },
            unix_now_ms(),
        )?;
        let mut message = format!("{} -> {}", updated.id, target.as_str());
        if let Some(ref src) = updated.source_path {
            let p = Path::new(src);
            if p.is_file() {
                if let Err(e) = update_ticket_frontmatter_file(p, Some(target), None) {
                    message = format!("{message} (frontmatter not updated: {e})");
                }
            }
        }
        self.refresh(false)?;
        self.reselect_ticket(ticket_id);
        self.status_message = Some(message);
        Ok(())
    }

    /// Point `selected_row` at `ticket_id`, or at the Done group header when a
    /// collapsed Done group hides it.
    fn reselect_ticket(&mut self, ticket_id: &str) {
        let pos = self.rows.iter().position(|r| match r {
            BoardRow::Item(idx) => matches!(
                self.items.get(*idx),
                Some(BoardItem::Ticket(t)) if t.id == ticket_id
            ),
            _ => false,
        });
        if let Some(i) = pos {
            self.selected_row = i;
        } else if let Some(i) = self.rows.iter().position(|r| {
            matches!(
                r,
                BoardRow::GroupHeader {
                    collapsible_done: true,
                    ..
                }
            )
        }) {
            self.selected_row = i;
        }
        self.detail_scroll = 0;
    }

    fn open_selected_in_editor(&mut self) -> Result<()> {
        let Some(BoardItem::Ticket(ticket)) = self.selected_item().cloned() else {
            self.status_message = Some("Select a ticket to edit in $EDITOR".to_string());
            return Ok(());
        };
        let path = if let Some(ref src) = ticket.source_path {
            let p = PathBuf::from(src);
            if p.is_file() {
                p
            } else {
                materialize_ticket_file(&self.repo_root, &ticket)?
            }
        } else {
            let p = materialize_ticket_file(&self.repo_root, &ticket)?;
            let store = OrchStore::open(&self.db_path)?;
            let raw = fs::read_to_string(&p).unwrap_or_default();
            let _ = store.update_ticket(
                &ticket.id,
                &TicketPatch {
                    source_path: Some(Some(p.to_string_lossy().to_string())),
                    content_hash: Some(Some(sha256_hex(&raw))),
                    ..Default::default()
                },
                unix_now_ms(),
            );
            p
        };
        self.pending_editor = Some(path);
        Ok(())
    }

    fn selected_run_id_and_dir(&self) -> Option<(String, Option<PathBuf>)> {
        match self.selected_item()? {
            BoardItem::Ticket(t) => {
                let rid = t.active_loop_run_id.as_ref()?.clone();
                let dir = self
                    .loop_runs
                    .iter()
                    .find(|r| r.run_id == rid)
                    .map(|r| PathBuf::from(&r.dir));
                Some((rid, dir))
            }
            BoardItem::StandaloneRun(r) => Some((r.run_id.clone(), Some(PathBuf::from(&r.dir)))),
        }
    }

    fn open_log_modal(&mut self) -> Result<()> {
        let Some((run_id, dir_opt)) = self.selected_run_id_and_dir() else {
            self.status_message = Some("No loop associated with this item".to_string());
            return Ok(());
        };
        let dir = dir_opt.unwrap_or_else(|| self.repo_root.join(".loops/runs").join(&run_id));
        let lines = load_run_logs_on_demand(&dir);
        self.input_mode = BoardInputMode::LogModal {
            title: format!("Loop {run_id} Logs"),
            lines,
            scroll: 0,
        };
        Ok(())
    }

    fn launch_selected_loop(&mut self) -> Result<()> {
        let Some(BoardItem::Ticket(ticket)) = self.selected_item().cloned() else {
            return Ok(());
        };
        let workflow = ticket
            .workflow
            .clone()
            .filter(|w| !w.trim().is_empty())
            .unwrap_or_else(|| "implement-gate-review".to_string());
        let exe = std::env::current_exe()?;
        let mut cmd = Command::new(exe);
        cmd.current_dir(&self.repo_root)
            .args(["loop", "run", &workflow, "--ticket", &ticket.id]);
        if std::env::var_os("HC_TERMINAL_ID").is_some() {
            cmd.arg("--detach");
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        match cmd.spawn() {
            Ok(_) => {
                self.status_message = Some(format!("Loop '{workflow}' launched for {}", ticket.id));
            }
            Err(e) => {
                self.status_message = Some(format!("Failed to launch loop: {e}"));
            }
        }
        Ok(())
    }

    fn stop_selected_loop(&mut self) -> Result<()> {
        let Some((run_id, _)) = self.selected_run_id_and_dir() else {
            self.status_message = Some("No active loop selected".to_string());
            return Ok(());
        };
        let exe = std::env::current_exe()?;
        let status = Command::new(exe)
            .current_dir(&self.repo_root)
            .args(["loop", "stop", &run_id])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        match status {
            Ok(st) if st.success() => {
                self.refresh(false)?;
                self.status_message = Some(format!("Loop {run_id} stopped"));
            }
            Ok(st) => {
                self.status_message = Some(format!("loop stop exited with {st}"));
            }
            Err(e) => {
                self.status_message = Some(format!("Failed to stop loop: {e}"));
            }
        }
        Ok(())
    }

    pub fn render(&mut self, frame: &mut Frame, area: Rect, theme: &Theme, hit_map: &mut HitMap) {
        let panes = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(42), Constraint::Percentage(58)])
            .split(area);

        self.render_left_pane(frame, panes[0], theme, hit_map);
        self.render_right_pane(frame, panes[1], theme);

        match &self.input_mode {
            BoardInputMode::LogModal {
                title,
                lines,
                scroll,
            } => {
                render_log_modal(frame, area, title, lines, *scroll, theme);
            }
            BoardInputMode::NewTicketTitle { buf } => {
                render_new_ticket_modal(frame, area, buf, theme);
            }
            BoardInputMode::StatusPicker {
                current, selected, ..
            } => {
                render_status_picker_modal(frame, area, *current, *selected, theme);
            }
            BoardInputMode::Normal => {}
        }
    }

    fn render_left_pane(&self, frame: &mut Frame, area: Rect, theme: &Theme, hit_map: &mut HitMap) {
        let block = Block::default()
            .title(" Tickets & DAG ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(theme.border_focus));
        let inner = block.inner(area);
        frame.render_widget(block, area);

        if self.rows.is_empty() {
            let empty = Paragraph::new(vec![
                Line::from(Span::styled(
                    "No tickets found.",
                    Style::default().fg(theme.muted),
                )),
                Line::from(Span::styled(
                    "Press [r] to sync .loops/tickets or [n] to create.",
                    Style::default().fg(theme.muted),
                )),
            ])
            .wrap(Wrap { trim: false });
            frame.render_widget(empty, inner);
            return;
        }

        let by_id: BTreeMap<String, TicketRecord> = self
            .tickets
            .iter()
            .map(|t| (t.id.clone(), t.clone()))
            .collect();

        let visible_height = inner.height as usize;
        let offset = if self.selected_row >= visible_height {
            self.selected_row + 1 - visible_height
        } else {
            0
        };

        let mut lines: Vec<Line<'static>> = Vec::new();
        for (vis_idx, (row_idx, row)) in self
            .rows
            .iter()
            .enumerate()
            .skip(offset)
            .take(visible_height)
            .enumerate()
        {
            let selected = row_idx == self.selected_row;
            let row_rect = Rect::new(
                inner.x,
                inner.y.saturating_add(vis_idx as u16),
                inner.width,
                1,
            );
            hit_map.push(row_rect, HitTarget::ListRow(row_idx));

            match row {
                BoardRow::GroupHeader {
                    label,
                    count,
                    collapsible_done,
                } => {
                    let chevron = if *collapsible_done {
                        if self.done_collapsed {
                            "▸ "
                        } else {
                            "▾ "
                        }
                    } else {
                        ""
                    };
                    let style = if selected {
                        Style::default()
                            .fg(theme.selection_fg)
                            .bg(theme.selection_bg)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default()
                            .fg(theme.accent)
                            .add_modifier(Modifier::BOLD)
                    };
                    lines.push(Line::from(Span::styled(
                        format!("{chevron}{label} ({count})"),
                        style,
                    )));
                }
                BoardRow::Item(item_idx) => {
                    let line = match &self.items[*item_idx] {
                        BoardItem::Ticket(t) => {
                            let (icon, icon_color) = status_icon_and_color(t.status, theme);
                            let unmet = unmet_dependencies(t, &by_id);
                            let mut spans = vec![
                                Span::styled(
                                    if selected { "▶ " } else { "  " },
                                    Style::default().fg(theme.accent),
                                ),
                                Span::styled(format!("{icon} "), Style::default().fg(icon_color)),
                                Span::styled(
                                    format!("{} ", t.id),
                                    Style::default()
                                        .fg(if selected {
                                            theme.selection_fg
                                        } else {
                                            theme.text
                                        })
                                        .add_modifier(Modifier::BOLD),
                                ),
                                Span::styled(
                                    truncate_chars(&t.title, 24),
                                    Style::default().fg(if selected {
                                        theme.selection_fg
                                    } else {
                                        theme.text
                                    }),
                                ),
                            ];
                            if !unmet.is_empty() {
                                spans.push(Span::styled(
                                    format!(" [waiting: {}]", unmet.join(",")),
                                    Style::default().fg(theme.warning),
                                ));
                            } else if let Some(ref rid) = t.active_loop_run_id {
                                if let Some(st) = self.run_states.get(rid) {
                                    let stage_lbl = st
                                        .active_stage
                                        .as_ref()
                                        .map(|a| a.stage_id.as_str())
                                        .or_else(|| {
                                            st.executions.last().map(|e| e.stage_id.as_str())
                                        })
                                        .unwrap_or(st.status.as_str());
                                    spans.push(Span::styled(
                                        format!(
                                            " (c{}/{} • {})",
                                            st.current_cycle, st.max_cycles, stage_lbl
                                        ),
                                        Style::default().fg(theme.info),
                                    ));
                                } else if let (Some(c), Some(st)) =
                                    (t.last_cycle, t.last_stage.as_deref())
                                {
                                    spans.push(Span::styled(
                                        format!(" (c{c} • {st})"),
                                        Style::default().fg(theme.muted),
                                    ));
                                }
                            }
                            if selected {
                                Line::from(spans).style(Style::default().bg(theme.selection_bg))
                            } else {
                                Line::from(spans)
                            }
                        }
                        BoardItem::StandaloneRun(r) => {
                            let color = if r.status == "RUNNING" {
                                theme.info
                            } else if r.status == "PASS" {
                                theme.success
                            } else {
                                theme.warning
                            };
                            let spans = vec![
                                Span::styled(
                                    if selected { "▶ " } else { "  " },
                                    Style::default().fg(theme.accent),
                                ),
                                Span::styled("⟳ ", Style::default().fg(color)),
                                Span::styled(
                                    format!("{} ", r.run_id),
                                    Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
                                ),
                                Span::styled(
                                    format!("{} [{}]", r.workflow, r.status),
                                    Style::default().fg(theme.muted),
                                ),
                            ];
                            if selected {
                                Line::from(spans).style(Style::default().bg(theme.selection_bg))
                            } else {
                                Line::from(spans)
                            }
                        }
                    };
                    lines.push(line);
                }
            }
        }
        frame.render_widget(Paragraph::new(lines), inner);
    }

    fn render_right_pane(&self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let block = Block::default()
            .title(" Details & Progress ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(theme.border));
        let inner = block.inner(area);
        frame.render_widget(block, area);

        if inner.height < 3 {
            return;
        }
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(3), Constraint::Length(1)])
            .split(inner);

        let content_width = chunks[0].width.saturating_sub(1) as usize;
        let mut lines: Vec<Line<'static>> = Vec::new();

        match self.selected_item() {
            None => {
                lines.push(Line::from(Span::styled(
                    "Select a ticket or run on the left.",
                    Style::default().fg(theme.muted),
                )));
            }
            Some(BoardItem::Ticket(t)) => {
                lines.extend(ticket_header_lines(
                    &t.id,
                    &t.title,
                    t.workflow.as_deref(),
                    content_width,
                    theme,
                ));
                if !t.blocked_by.is_empty() {
                    lines.push(Line::from(vec![
                        Span::styled("Depends on: ", Style::default().fg(theme.muted)),
                        Span::styled(t.blocked_by.join(", "), Style::default().fg(theme.warning)),
                    ]));
                }
                if !t.files.is_empty() {
                    lines.push(Line::from(vec![
                        Span::styled("Files: ", Style::default().fg(theme.muted)),
                        Span::styled(t.files.join(", "), Style::default().fg(theme.text)),
                    ]));
                }
                if !t.gate_cmds.is_empty() {
                    lines.push(Line::from(vec![
                        Span::styled("Gate cmds: ", Style::default().fg(theme.muted)),
                        Span::styled(t.gate_cmds.join(" ; "), Style::default().fg(theme.info)),
                    ]));
                }

                // Stage progress line
                if let Some(ref rid) = t.active_loop_run_id {
                    if let Some(st) = self.run_states.get(rid) {
                        lines.push(render_stage_progress_line(st, theme));
                    } else {
                        let cycle = t
                            .last_cycle
                            .map(|c| format!("c{c}"))
                            .unwrap_or_else(|| "-".to_string());
                        let stage = t.last_stage.as_deref().unwrap_or("-");
                        let verdict = t.last_verdict.as_deref().unwrap_or("-");
                        lines.push(Line::from(vec![
                            Span::styled("Loop: ", Style::default().fg(theme.muted)),
                            Span::styled(
                                format!("{rid} • {cycle} • {stage} • {verdict}"),
                                Style::default().fg(theme.info),
                            ),
                        ]));
                    }
                }

                if let Some(ref summary) = t.summary_md {
                    if !summary.trim().is_empty() {
                        lines.push(Line::from(""));
                        lines.push(Line::from(Span::styled(
                            "── Summary ──",
                            Style::default()
                                .fg(theme.accent)
                                .add_modifier(Modifier::BOLD),
                        )));
                        lines.extend(render_markdown(summary, content_width, theme));
                    }
                }

                if !t.briefing_md.trim().is_empty() {
                    lines.push(Line::from(""));
                    lines.push(Line::from(Span::styled(
                        "── Briefing ──",
                        Style::default()
                            .fg(theme.accent)
                            .add_modifier(Modifier::BOLD),
                    )));
                    lines.extend(render_markdown(&t.briefing_md, content_width, theme));
                }
            }
            Some(BoardItem::StandaloneRun(r)) => {
                lines.push(Line::from(vec![
                    Span::styled(
                        format!("Run {} ", r.run_id),
                        Style::default()
                            .fg(theme.accent)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(format!("({})", r.workflow), Style::default().fg(theme.text)),
                ]));
                if let Some(st) = self.run_states.get(&r.run_id) {
                    lines.push(render_stage_progress_line(st, theme));
                    if !st.summary.trim().is_empty() {
                        lines.push(Line::from(""));
                        lines.extend(render_markdown(&st.summary, content_width, theme));
                    }
                } else {
                    lines.push(Line::from(Span::styled(
                        format!("Status: {} | Dir: {}", r.status, r.dir),
                        Style::default().fg(theme.muted),
                    )));
                }
            }
        }

        frame.render_widget(
            Paragraph::new(lines)
                .scroll((self.detail_scroll, 0))
                .wrap(Wrap { trim: false }),
            chunks[0],
        );

        let hint = if let Some(ref msg) = self.status_message {
            format!(
                "[r] Sync [n] New [s] Set status [e] $EDITOR [l] Loop [x] Stop [o] Log [d] Done │ {msg}"
            )
        } else {
            "[r] Sync [n] New [s] Set status [e] $EDITOR [l] Loop [x] Stop [o] Log [d] Done"
                .to_string()
        };
        frame.render_widget(
            Paragraph::new(Span::styled(hint, Style::default().fg(theme.muted))),
            chunks[1],
        );
    }
}

fn status_icon_and_color(
    status: TicketStatus,
    theme: &Theme,
) -> (&'static str, ratatui::style::Color) {
    match status {
        TicketStatus::Running => ("●", theme.info),
        TicketStatus::Ready => ("◆", theme.success),
        TicketStatus::NeedsDecision => ("▲", theme.warning),
        TicketStatus::Failed => ("✗", theme.danger),
        TicketStatus::Backlog => ("○", theme.muted),
        TicketStatus::Merged | TicketStatus::Done => ("✓", theme.success),
        TicketStatus::Cancelled => ("×", theme.muted),
    }
}

pub fn render_stage_progress_line(st: &RunState, theme: &Theme) -> Line<'static> {
    let mut spans = vec![Span::styled(
        format!("Ciclo {}/{} ", st.current_cycle, st.max_cycles),
        Style::default().fg(theme.muted),
    )];

    let mut seen_stages: Vec<String> = Vec::new();
    for ex in &st.executions {
        if !seen_stages.contains(&ex.stage_id) {
            seen_stages.push(ex.stage_id.clone());
        }
    }
    if let Some(ref active) = st.active_stage {
        if !seen_stages.contains(&active.stage_id) {
            seen_stages.push(active.stage_id.clone());
        }
    }

    for (idx, stage_id) in seen_stages.iter().enumerate() {
        if idx > 0 {
            spans.push(Span::styled(" → ", Style::default().fg(theme.muted)));
        }
        let is_active = st
            .active_stage
            .as_ref()
            .is_some_and(|a| a.stage_id == *stage_id);
        let (sym, color) = if is_active {
            ("●", theme.info)
        } else {
            ("✓", theme.success)
        };
        spans.push(Span::styled(
            format!("{sym} {stage_id}"),
            Style::default().fg(color),
        ));
    }

    let verdict_color = match st.status {
        RunStatus::Pass => theme.success,
        RunStatus::Running => theme.info,
        RunStatus::Escalate => theme.warning,
        RunStatus::Error | RunStatus::Cancelled => theme.danger,
    };
    spans.push(Span::styled(
        format!("  [{}]", st.status.as_str()),
        Style::default()
            .fg(verdict_color)
            .add_modifier(Modifier::BOLD),
    ));
    Line::from(spans)
}

pub fn load_run_logs_on_demand(run_dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    if !run_dir.is_dir() {
        return vec![format!("Run directory not found: {}", run_dir.display())];
    }

    let report_path = run_dir.join("report.md");
    if let Ok(report) = fs::read_to_string(&report_path) {
        out.push("═══ report.md ═══".to_string());
        out.extend(report.lines().take(120).map(ToString::to_string));
    }

    let mut log_files = Vec::new();
    collect_log_files(run_dir, &mut log_files);
    log_files.sort();
    for path in log_files.into_iter().take(6) {
        if let Ok(content) = fs::read_to_string(&path) {
            let rel = path.strip_prefix(run_dir).unwrap_or(&path);
            out.push(String::new());
            out.push(format!("═══ {} ═══", rel.display()));
            let lines: Vec<&str> = content.lines().collect();
            let start = lines.len().saturating_sub(80);
            out.extend(lines[start..].iter().map(|s| (*s).to_string()));
        }
    }

    if out.is_empty() {
        out.push(format!("No logs generated yet in {}", run_dir.display()));
    }
    out
}

fn collect_log_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            collect_log_files(&p, out);
        } else if p.is_file() {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name.ends_with(".log") || name == "review.md" || name == "critic.md" {
                out.push(p);
            }
        }
    }
}

fn render_log_modal(
    frame: &mut Frame,
    area: Rect,
    title: &str,
    lines: &[String],
    scroll: u16,
    theme: &Theme,
) {
    let popup = centered_rect(86, 82, area);
    frame.render_widget(Clear, popup);
    let block = Block::default()
        .title(format!(" {title} [Esc/o close | ↑↓ scroll] "))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(theme.border_focus));
    let rendered: Vec<Line<'static>> = lines
        .iter()
        .map(|l| Line::from(Span::styled(l.clone(), Style::default().fg(theme.text))))
        .collect();
    frame.render_widget(
        Paragraph::new(rendered)
            .block(block)
            .scroll((scroll, 0))
            .wrap(Wrap { trim: false }),
        popup,
    );
}

fn render_new_ticket_modal(frame: &mut Frame, area: Rect, buf: &str, theme: &Theme) {
    let popup = centered_rect(64, 22, area);
    frame.render_widget(Clear, popup);
    let block = Block::default()
        .title(" New Ticket [Enter create | Esc cancel] ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(theme.border_focus));
    let text = vec![
        Line::from(Span::styled(
            "Ticket title:",
            Style::default().fg(theme.muted),
        )),
        Line::from(Span::styled(
            format!("> {buf}_"),
            Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
        )),
    ];
    frame.render_widget(Paragraph::new(text).block(block), popup);
}

fn render_status_picker_modal(
    frame: &mut Frame,
    area: Rect,
    current: TicketStatus,
    selected: usize,
    theme: &Theme,
) {
    let popup = centered_rect(40, 40, area);
    frame.render_widget(Clear, popup);
    let block = Block::default()
        .title(" Status [↑↓ move | Enter confirm | Esc cancel] ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(theme.border_focus));
    let lines: Vec<Line<'static>> = MANUAL_STATUS_TARGETS
        .iter()
        .enumerate()
        .map(|(i, status)| {
            let mut label = status.as_str().to_string();
            if *status == TicketStatus::NeedsDecision {
                label.push_str(" (blocked)");
            }
            let is_current = *status == current;
            if is_current {
                label.push_str(" (current)");
            }
            let marker = if is_current { "●" } else { " " };
            let mut style = Style::default().fg(theme.text);
            if is_current {
                style = style.add_modifier(Modifier::BOLD);
            }
            if i == selected {
                style = style
                    .fg(theme.border_focus)
                    .add_modifier(Modifier::REVERSED);
            }
            Line::from(Span::styled(format!("{marker} {label}"), style))
        })
        .collect();
    frame.render_widget(Paragraph::new(lines).block(block), popup);
}

fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
    let popup_layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(r);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(popup_layout[1])[1]
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max_chars {
        s.to_string()
    } else if max_chars > 1 {
        let mut out: String = chars[..max_chars - 1].iter().collect();
        out.push('…');
        out
    } else {
        "…".to_string()
    }
}

/// Ticket header: exactly 2 lines (`id title` / workflow), each at most `width` chars.
fn ticket_header_lines(
    id: &str,
    title: &str,
    workflow: Option<&str>,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    if width == 0 {
        return vec![Line::from(""), Line::from("")];
    }
    let id_chars = id.chars().count();
    let first = if id_chars >= width {
        // The id alone fills the line: truncate it and drop the title.
        vec![Span::styled(
            truncate_chars(id, width),
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD),
        )]
    } else {
        let budget = width - id_chars - 1;
        if budget == 0 {
            vec![Span::styled(
                id.to_string(),
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD),
            )]
        } else {
            vec![
                Span::styled(
                    format!("{id} "),
                    Style::default()
                        .fg(theme.accent)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    truncate_chars(title, budget),
                    Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
                ),
            ]
        }
    };
    let second = Span::styled(
        truncate_chars(workflow.unwrap_or("(default)"), width),
        Style::default().fg(theme.muted),
    );
    vec![Line::from(first), Line::from(second)]
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    #[test]
    fn board_renders_groups_deps_collapsed_done_and_hides_raw_logs_until_o() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let run_dir = repo.join(".loops/runs/r-1");
        fs::create_dir_all(&run_dir).unwrap();
        fs::write(run_dir.join("gate.log"), "RAW_GATE_SECRET_LINE\n").unwrap();

        let db_path = tmp.path().join("orch.db");
        let store = OrchStore::open(&db_path).unwrap();
        store
            .create_ticket(&TicketRecord {
                id: "ui/01".to_string(),
                repo_root: repo.to_string_lossy().to_string(),
                feature: "ui".to_string(),
                title: "Build header".to_string(),
                status: TicketStatus::Running,
                blocked_by: vec![],
                files: vec!["src/header.rs".to_string()],
                workflow: Some("implement-gate-review".to_string()),
                gate_cmds: vec![],
                priority: "high".to_string(),
                source_path: None,
                content_hash: None,
                briefing_md: "## Goal\nBuild clean header.".to_string(),
                active_loop_run_id: Some("r-1".to_string()),
                last_cycle: Some(1),
                last_stage: Some("gate".to_string()),
                last_verdict: Some("RUNNING".to_string()),
                summary_md: Some("Header WIP".to_string()),
                worktree_path: None,
                created_at_ms: 100,
                updated_at_ms: 100,
            })
            .unwrap();
        store
            .create_ticket(&TicketRecord {
                id: "ui/02".to_string(),
                repo_root: repo.to_string_lossy().to_string(),
                feature: "ui".to_string(),
                title: "Build body".to_string(),
                status: TicketStatus::Ready,
                blocked_by: vec!["ui/01".to_string()],
                files: vec![],
                workflow: None,
                gate_cmds: vec![],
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
                created_at_ms: 101,
                updated_at_ms: 101,
            })
            .unwrap();
        store
            .create_ticket(&TicketRecord {
                id: "ui/00".to_string(),
                repo_root: repo.to_string_lossy().to_string(),
                feature: "ui".to_string(),
                title: "Init setup".to_string(),
                status: TicketStatus::Done,
                blocked_by: vec![],
                files: vec![],
                workflow: None,
                gate_cmds: vec![],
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
                created_at_ms: 99,
                updated_at_ms: 99,
            })
            .unwrap();

        let mut board = BoardTuiState::new(repo.clone(), db_path);
        let theme = Theme::default();
        let mut hit_map = HitMap::default();
        let backend = TestBackend::new(120, 30);
        let mut terminal = Terminal::new(backend).unwrap();

        terminal
            .draw(|f| board.render(f, f.area(), &theme, &mut hit_map))
            .unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(text.contains("In Progress (1)"));
        assert!(text.contains("Ready / Blocked (1)"));
        assert!(text.contains("waiting: ui/01"));
        assert!(text.contains("Done (1)"));
        assert!(
            !text.contains("Init setup"),
            "Done should be collapsed by default"
        );
        assert!(
            !text.contains("RAW_GATE_SECRET_LINE"),
            "Raw logs must not render inline by default"
        );

        // [d] expands Done
        board
            .handle_key(KeyEvent::from(KeyCode::Char('d')))
            .unwrap();
        terminal
            .draw(|f| board.render(f, f.area(), &theme, &mut hit_map))
            .unwrap();
        let text_done: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(text_done.contains("Init setup"));

        // [o] opens on-demand log modal
        board
            .handle_key(KeyEvent::from(KeyCode::Char('o')))
            .unwrap();
        terminal
            .draw(|f| board.render(f, f.area(), &theme, &mut hit_map))
            .unwrap();
        let text_modal: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(text_modal.contains("RAW_GATE_SECRET_LINE"));

        // Esc closes modal
        board.handle_key(KeyEvent::from(KeyCode::Esc)).unwrap();
        assert!(board.is_normal_mode());
    }

    fn key(c: KeyCode) -> KeyEvent {
        KeyEvent::from(c)
    }

    fn mk_ticket(
        id: &str,
        status: TicketStatus,
        src: Option<&Path>,
        run: Option<&str>,
    ) -> TicketRecord {
        TicketRecord {
            id: id.to_string(),
            repo_root: String::new(),
            feature: "general".to_string(),
            title: format!("Title {id}"),
            status,
            blocked_by: vec![],
            files: vec![],
            workflow: None,
            gate_cmds: vec![],
            priority: "normal".to_string(),
            source_path: src.map(|p| p.to_string_lossy().to_string()),
            content_hash: None,
            briefing_md: String::new(),
            active_loop_run_id: run.map(|r| r.to_string()),
            last_cycle: None,
            last_stage: None,
            last_verdict: None,
            summary_md: None,
            worktree_path: None,
            created_at_ms: 100,
            updated_at_ms: 100,
        }
    }

    fn mk_file(dir: &Path, name: &str, status: &str) -> PathBuf {
        let p = dir.join(name);
        fs::write(
            &p,
            format!("---\nid: {name}\ntitle: T\nstatus: {status}\nblocked_by: []\nfiles: []\n---\n## Goal\nx\n"),
        )
        .unwrap();
        p
    }

    fn mk_loop(run_id: &str, status: &str) -> LoopRunRecord {
        LoopRunRecord {
            run_id: run_id.to_string(),
            workflow: "w".to_string(),
            dir: String::new(),
            status: status.to_string(),
            caller_terminal: None,
            caller_created_ms: None,
            engine_pid: None,
            engine_start_ticks: None,
            orch_run_id: None,
            notify_state: "none".to_string(),
            created_at_ms: 1,
            updated_at_ms: 1,
        }
    }

    /// Board with a single ticket selected; returns (tmp, board, db_path).
    fn board_with(ticket: TicketRecord) -> (tempfile::TempDir, BoardTuiState, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        let db_path = tmp.path().join("orch.db");
        let store = OrchStore::open(&db_path).unwrap();
        let mut t = ticket;
        t.repo_root = fs::canonicalize(&repo)
            .unwrap()
            .to_string_lossy()
            .to_string();
        store.create_ticket(&t).unwrap();
        let board = BoardTuiState::new(repo, db_path.clone());
        (tmp, board, db_path)
    }

    fn db_status(db: &Path, id: &str) -> TicketStatus {
        OrchStore::open(db)
            .unwrap()
            .get_ticket(id)
            .unwrap()
            .unwrap()
            .status
    }

    fn select_ticket(board: &mut BoardTuiState, id: &str) {
        board.done_collapsed = false;
        board.rebuild_rows();
        board.reselect_ticket(id);
    }

    fn render_text(board: &mut BoardTuiState) -> String {
        let theme = Theme::default();
        let mut hit_map = HitMap::default();
        let mut terminal = Terminal::new(TestBackend::new(140, 40)).unwrap();
        terminal
            .draw(|f| board.render(f, f.area(), &theme, &mut hit_map))
            .unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect()
    }

    #[test]
    fn s_opens_picker_at_current_status_without_writing() {
        let (_t, mut board, db) =
            board_with(mk_ticket("general/a", TicketStatus::Ready, None, None));
        select_ticket(&mut board, "general/a");
        board.handle_key(key(KeyCode::Char('s'))).unwrap();
        assert_eq!(
            board.input_mode,
            BoardInputMode::StatusPicker {
                ticket_id: "general/a".to_string(),
                current: TicketStatus::Ready,
                selected: 1,
            }
        );
        assert_eq!(db_status(&db, "general/a"), TicketStatus::Ready);
    }

    #[test]
    fn s_without_ticket_selected_sets_message() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        let mut board = BoardTuiState::new(repo, tmp.path().join("orch.db"));
        board.handle_key(key(KeyCode::Char('s'))).unwrap();
        assert!(board.is_normal_mode());
        assert_eq!(
            board.status_message.as_deref(),
            Some("Select a ticket to change status")
        );
    }

    #[test]
    fn picker_cursor_saturates_and_picker_starts_at_zero_for_non_manual_status() {
        let (_t, mut board, _db) =
            board_with(mk_ticket("general/a", TicketStatus::Failed, None, None));
        select_ticket(&mut board, "general/a");
        board.handle_key(key(KeyCode::Char('s'))).unwrap();
        let sel = |b: &BoardTuiState| match &b.input_mode {
            BoardInputMode::StatusPicker { selected, .. } => *selected,
            _ => panic!("not in picker"),
        };
        assert_eq!(sel(&board), 0);
        board.handle_key(key(KeyCode::Up)).unwrap();
        board.handle_key(key(KeyCode::Char('k'))).unwrap();
        assert_eq!(sel(&board), 0);
        board.handle_key(key(KeyCode::Down)).unwrap();
        board.handle_key(key(KeyCode::Char('j'))).unwrap();
        assert_eq!(sel(&board), 2);
        for _ in 0..10 {
            board.handle_key(key(KeyCode::Down)).unwrap();
        }
        assert_eq!(sel(&board), MANUAL_STATUS_TARGETS.len() - 1);
    }

    #[test]
    fn enter_applies_every_manual_target_to_db_and_frontmatter() {
        for target in MANUAL_STATUS_TARGETS {
            let tmp = tempfile::tempdir().unwrap();
            let repo = tmp.path().join("repo");
            fs::create_dir_all(&repo).unwrap();
            let db_path = tmp.path().join("orch.db");
            // Start from Failed (never a manual target, so never a no-op).
            let file = mk_file(&repo, "t.md", "failed");
            let mut t = mk_ticket("general/a", TicketStatus::Failed, Some(&file), None);
            t.repo_root = fs::canonicalize(&repo)
                .unwrap()
                .to_string_lossy()
                .to_string();
            OrchStore::open(&db_path)
                .unwrap()
                .create_ticket(&t)
                .unwrap();
            let mut board = BoardTuiState::new(repo, db_path.clone());
            select_ticket(&mut board, "general/a");
            board.handle_key(key(KeyCode::Char('s'))).unwrap();
            let idx = MANUAL_STATUS_TARGETS
                .iter()
                .position(|s| *s == target)
                .unwrap();
            for _ in 0..idx {
                board.handle_key(key(KeyCode::Down)).unwrap();
            }
            board.handle_key(key(KeyCode::Enter)).unwrap();
            assert!(board.is_normal_mode());
            assert_eq!(db_status(&db_path, "general/a"), target);
            let raw = fs::read_to_string(&file).unwrap();
            assert!(
                raw.contains(&format!("status: {}", target.as_str())),
                "frontmatter for {target:?}: {raw}"
            );
            assert_eq!(
                board.status_message.as_deref(),
                Some(format!("general/a -> {}", target.as_str()).as_str())
            );
        }
    }

    #[test]
    fn esc_and_q_cancel_without_changes() {
        for cancel in [KeyCode::Esc, KeyCode::Char('q')] {
            let tmp = tempfile::tempdir().unwrap();
            let repo = tmp.path().join("repo");
            fs::create_dir_all(&repo).unwrap();
            let db_path = tmp.path().join("orch.db");
            let file = mk_file(&repo, "t.md", "ready");
            let mut t = mk_ticket("general/a", TicketStatus::Ready, Some(&file), None);
            t.repo_root = fs::canonicalize(&repo)
                .unwrap()
                .to_string_lossy()
                .to_string();
            OrchStore::open(&db_path)
                .unwrap()
                .create_ticket(&t)
                .unwrap();
            let mut board = BoardTuiState::new(repo, db_path.clone());
            select_ticket(&mut board, "general/a");
            let before = fs::read_to_string(&file).unwrap();
            board.handle_key(key(KeyCode::Char('s'))).unwrap();
            board.handle_key(key(KeyCode::Down)).unwrap();
            board.handle_key(key(KeyCode::Down)).unwrap();
            board.handle_key(key(cancel)).unwrap();
            assert!(board.is_normal_mode());
            assert_eq!(db_status(&db_path, "general/a"), TicketStatus::Ready);
            assert_eq!(fs::read_to_string(&file).unwrap(), before);
        }
    }

    #[test]
    fn choosing_current_status_is_a_noop() {
        let (_t, mut board, db) =
            board_with(mk_ticket("general/a", TicketStatus::Ready, None, None));
        select_ticket(&mut board, "general/a");
        board.handle_key(key(KeyCode::Char('s'))).unwrap();
        board.handle_key(key(KeyCode::Enter)).unwrap();
        let t = OrchStore::open(&db)
            .unwrap()
            .get_ticket("general/a")
            .unwrap()
            .unwrap();
        assert_eq!(t.updated_at_ms, 100);
        assert_eq!(board.status_message.as_deref(), Some("Status unchanged"));
    }

    #[test]
    fn forbidden_targets_are_not_manual_and_not_applied() {
        for s in [
            TicketStatus::Running,
            TicketStatus::Merged,
            TicketStatus::Failed,
        ] {
            assert!(!MANUAL_STATUS_TARGETS.contains(&s));
        }
        let (_t, mut board, db) =
            board_with(mk_ticket("general/a", TicketStatus::Ready, None, None));
        for s in [
            TicketStatus::Running,
            TicketStatus::Merged,
            TicketStatus::Failed,
        ] {
            board.apply_status_choice("general/a", s).unwrap();
            assert_eq!(db_status(&db, "general/a"), TicketStatus::Ready);
        }
    }

    #[test]
    fn picker_blocked_only_while_linked_loop_is_running() {
        for (run_status, opens) in [
            ("RUNNING", false),
            ("PASS", true),
            ("ERROR", true),
            ("CANCELLED", true),
        ] {
            let (_t, mut board, db) = board_with(mk_ticket(
                "general/a",
                TicketStatus::Running,
                None,
                Some("r-1"),
            ));
            let store = OrchStore::open(&db).unwrap();
            store.register_loop(&mk_loop("r-1", run_status)).unwrap();
            board.refresh(false).unwrap();
            select_ticket(&mut board, "general/a");
            board.handle_key(key(KeyCode::Char('s'))).unwrap();
            assert_eq!(!board.is_normal_mode(), opens, "run status {run_status}");
            if !opens {
                assert_eq!(
                    board.status_message.as_deref(),
                    Some("Loop running: stop it with [x] before changing status")
                );
            }
        }
        // Run id absent from loop_runs: opens.
        let (_t, mut board, _db) = board_with(mk_ticket(
            "general/a",
            TicketStatus::Running,
            None,
            Some("gone"),
        ));
        select_ticket(&mut board, "general/a");
        board.handle_key(key(KeyCode::Char('s'))).unwrap();
        assert!(!board.is_normal_mode());
    }

    #[test]
    fn picker_renders_targets_current_marker_and_footer_hint() {
        let (_t, mut board, _db) =
            board_with(mk_ticket("general/a", TicketStatus::Ready, None, None));
        select_ticket(&mut board, "general/a");
        assert!(render_text(&mut board).contains("[s] Set status"));
        board.handle_key(key(KeyCode::Char('s'))).unwrap();
        let text = render_text(&mut board);
        for want in [
            "backlog",
            "ready (current)",
            "needs_decision (blocked)",
            "done",
            "cancelled",
            "Esc cancel",
        ] {
            assert!(text.contains(want), "missing {want}");
        }
        assert!(!text.contains("failed (current)"));
    }

    #[test]
    fn pressing_s_twice_without_enter_changes_nothing() {
        let (_t, mut board, db) =
            board_with(mk_ticket("general/a", TicketStatus::Ready, None, None));
        select_ticket(&mut board, "general/a");
        board.handle_key(key(KeyCode::Char('s'))).unwrap();
        board.handle_key(key(KeyCode::Char('s'))).unwrap();
        assert_eq!(db_status(&db, "general/a"), TicketStatus::Ready);
    }

    #[test]
    fn selection_follows_ticket_after_group_change() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        let db_path = tmp.path().join("orch.db");
        let store = OrchStore::open(&db_path).unwrap();
        let root = fs::canonicalize(&repo)
            .unwrap()
            .to_string_lossy()
            .to_string();
        for (id, st) in [
            ("general/a", TicketStatus::Backlog),
            ("general/b", TicketStatus::Ready),
            ("general/c", TicketStatus::Ready),
        ] {
            let mut t = mk_ticket(id, st, None, None);
            t.repo_root = root.clone();
            store.create_ticket(&t).unwrap();
        }
        let mut board = BoardTuiState::new(repo, db_path.clone());
        let selected_id = |b: &BoardTuiState| match b.selected_item() {
            Some(BoardItem::Ticket(t)) => t.id.clone(),
            _ => String::new(),
        };
        // Ready -> Backlog moves the ticket to another group.
        board.reselect_ticket("general/b");
        board.handle_key(key(KeyCode::Char('s'))).unwrap();
        board.handle_key(key(KeyCode::Up)).unwrap(); // ready -> backlog
        board.handle_key(key(KeyCode::Enter)).unwrap();
        assert_eq!(selected_id(&board), "general/b");
        // Done is collapsed: selection falls on the Done header.
        board.handle_key(key(KeyCode::Char('s'))).unwrap();
        board.handle_key(key(KeyCode::Down)).unwrap();
        board.handle_key(key(KeyCode::Down)).unwrap();
        board.handle_key(key(KeyCode::Down)).unwrap(); // backlog -> done
        board.handle_key(key(KeyCode::Enter)).unwrap();
        assert_eq!(db_status(&db_path, "general/b"), TicketStatus::Done);
        assert!(matches!(
            board.rows.get(board.selected_row),
            Some(BoardRow::GroupHeader {
                collapsible_done: true,
                ..
            })
        ));
    }

    #[test]
    fn frontmatter_error_is_reported_after_db_update() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        let db_path = tmp.path().join("orch.db");
        // Frontmatter-less file: rewrite fails, but the DB must still update.
        let file = repo.join("bad.md");
        fs::write(&file, "no frontmatter here\n").unwrap();
        let mut t = mk_ticket("general/a", TicketStatus::Ready, Some(&file), None);
        t.repo_root = fs::canonicalize(&repo)
            .unwrap()
            .to_string_lossy()
            .to_string();
        OrchStore::open(&db_path)
            .unwrap()
            .create_ticket(&t)
            .unwrap();
        let mut board = BoardTuiState::new(repo, db_path.clone());
        select_ticket(&mut board, "general/a");
        board
            .apply_status_choice("general/a", TicketStatus::Done)
            .unwrap();
        assert_eq!(db_status(&db_path, "general/a"), TicketStatus::Done);
        assert!(board
            .status_message
            .as_deref()
            .unwrap()
            .contains("frontmatter not updated"));
    }

    #[test]
    fn board_new_ticket_persists_to_orch_db() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        let db_path = tmp.path().join("orch.db");

        let mut board = BoardTuiState::new(repo.clone(), db_path.clone());
        board
            .handle_key(KeyEvent::from(KeyCode::Char('n')))
            .unwrap();
        for ch in "Fix auth".chars() {
            board.handle_key(KeyEvent::from(KeyCode::Char(ch))).unwrap();
        }
        board.handle_key(KeyEvent::from(KeyCode::Enter)).unwrap();

        assert_eq!(board.tickets.len(), 1);
        assert_eq!(board.tickets[0].title, "Fix auth");
        assert!(board.tickets[0].source_path.is_some());
        let store = OrchStore::open(&db_path).unwrap();
        let t = store.get_ticket(&board.tickets[0].id).unwrap().unwrap();
        assert_eq!(t.status, TicketStatus::Ready);
    }

    fn line_text(line: &Line<'_>) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    fn header_texts(
        id: &str,
        title: &str,
        workflow: Option<&str>,
        width: usize,
    ) -> Vec<String> {
        let theme = Theme::default();
        ticket_header_lines(id, title, workflow, width, &theme)
            .iter()
            .map(line_text)
            .collect()
    }

    #[test]
    fn ticket_header_wide_shows_title_and_workflow_only() {
        let h = header_texts(
            "testes/01",
            "Verificar se os loops estão funcionando",
            Some("implement-gate-review"),
            80,
        );
        assert_eq!(h.len(), 2);
        assert_eq!(h[0], "testes/01 Verificar se os loops estão funcionando");
        assert_eq!(h[1], "implement-gate-review");
        assert!(!h.join("\n").contains("Status"));
        assert!(!h.join("\n").contains("Workflow:"));
    }

    #[test]
    fn ticket_header_narrow_truncates_with_ellipsis() {
        let h = header_texts(
            "testes/01",
            "Verificar se os loops estão funcionando",
            Some("implement-gate-review"),
            20,
        );
        assert_eq!(h.len(), 2);
        assert!(h[0].chars().count() <= 20);
        assert!(h[1].chars().count() <= 20);
        assert!(h[0].ends_with('…'));
    }

    #[test]
    fn ticket_header_long_workflow_truncated_at_width_10() {
        let h = header_texts("a/1", "T", Some("implement-gate-review"), 10);
        assert_eq!(h.len(), 2);
        assert_eq!(h[1].chars().count(), 10);
        assert!(h[1].ends_with('…'));
    }

    #[test]
    fn ticket_header_zero_width_does_not_panic() {
        let h = header_texts("a/1", "Title", Some("wf"), 0);
        assert_eq!(h, vec![String::new(), String::new()]);
    }

    #[test]
    fn ticket_header_zero_title_budget_omits_title_and_space() {
        let h = header_texts("testes/01", "Title", Some("wf"), 10);
        assert_eq!(h[0], "testes/01");
    }

    #[test]
    fn ticket_header_id_longer_than_width_is_truncated_without_title() {
        let h = header_texts("testes/0123456789", "Title", None, 8);
        assert_eq!(h[0].chars().count(), 8);
        assert!(h[0].ends_with('…'));
        assert!(!h[0].contains("Title"));
    }

    #[test]
    fn ticket_header_missing_workflow_shows_default() {
        let h = header_texts("a/1", "T", None, 40);
        assert_eq!(h[1], "(default)");
    }

    #[test]
    fn ticket_header_counts_chars_not_bytes() {
        let h = header_texts("a/1", "ãéîõü ãéîõü ãéîõü", None, 12);
        assert!(h[0].chars().count() <= 12);
        assert!(h[0].ends_with('…'));
        assert!(h[0].starts_with("a/1 ãéîõü"));
    }

    fn render_rows(board: &mut BoardTuiState, w: u16, h: u16) -> Vec<String> {
        let theme = Theme::default();
        let mut hit_map = HitMap::default();
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|f| board.render(f, f.area(), &theme, &mut hit_map))
            .unwrap();
        let buf = terminal.backend().buffer().clone();
        (0..h)
            .map(|y| (0..w).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect()
    }

    #[test]
    fn detail_header_has_no_status_or_workflow_label_at_two_widths() {
        for width in [120u16, 50u16] {
            let mut t = mk_ticket("general/h", TicketStatus::Ready, None, None);
            t.title = "Hdr".to_string();
            t.workflow = Some("implement-gate-review".to_string());
            let (_t, mut board, _db) = board_with(t);
            select_ticket(&mut board, "general/h");
            let rows = render_rows(&mut board, width, 30);
            let all = rows.join("\n");
            assert!(!all.contains("Status:"), "width {width}");
            assert!(!all.contains("Workflow:"), "width {width}");
            let title_row = rows
                .iter()
                .position(|r| r.contains("general/h Hdr"))
                .unwrap_or_else(|| panic!("title row missing at width {width}"));
            assert!(
                rows[title_row + 1].contains("implement-gate-review")
                    || rows[title_row + 1].contains('…'),
                "workflow must follow title at width {width}: {:?}",
                rows[title_row + 1]
            );
        }
    }
}
