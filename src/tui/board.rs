use crate::loops::pipeline::load_pipeline_state;
use crate::loops::state::{load_state, Execution, RunState, RunStatus};
use crate::loops::verdict::Verdict;
use crate::loops::workflow::parse_workflow_unresolved;
use crate::orch::store::{LoopRunRecord, OrchStore};
use crate::tickets::markdown::{
    local_dependency_id, materialize_ticket_file, patch_ticket_file, sha256_hex, sync_repo_tickets,
    update_ticket_frontmatter_file, TicketFilePatch,
};
use crate::tickets::{
    detect_ticket_cycles, unmet_dependencies, TicketBoardColumn, TicketPatch, TicketRecord,
    TicketStatus,
};
use crate::tui::keys::{KeyContext, KeyEntry, KeySection};
use crate::tui::launch::{run_ticket_args, ProcessSpawner, Spawner};
use crate::tui::markdown::render_markdown;
use crate::tui::mouse::{ActionId, HitMap, HitTarget};
use crate::tui::projects::{
    canonical_or_normalized, discover_projects, group_by_project, project_of_run,
    project_of_ticket, Project, ProjectKey,
};
use crate::tui::theme::Theme;
use crate::tui::ticket_form::{FormOutcome, TicketDraft, TicketForm};
use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};
use ratatui::Frame;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone)]
pub enum BoardItem {
    Ticket(Box<TicketRecord>),
    StandaloneRun(Box<LoopRunRecord>),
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

/// Actions that can be triggered by mouse (`HitTarget::Action`) or by key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoardAction {
    Sync,
    New,
    SetStatus,
    Editor,
    Loop,
    Stop,
    Log,
    Done,
    Summarize,
    Delete,
}

impl BoardAction {
    pub fn key(self) -> char {
        match self {
            Self::Sync => 'r',
            Self::New => 'n',
            Self::SetStatus => 's',
            Self::Editor => 'e',
            Self::Loop => 'l',
            Self::Stop => 'x',
            Self::Log => 'o',
            Self::Done => 'd',
            Self::Summarize => 'a',
            Self::Delete => 'D',
        }
    }

    fn label(self, item: &BoardItem) -> &'static str {
        match (self, item) {
            (Self::SetStatus, _) => "Status",
            (Self::Editor, _) => "Edit",
            (Self::Loop, _) => "Launch Loop",
            (Self::Stop, BoardItem::Ticket(_)) => "Stop Loop",
            (Self::Stop, _) => "Stop",
            (Self::Log, BoardItem::Ticket(_)) => "Logs",
            (Self::Log, _) => "Raw Logs",
            (Self::Summarize, _) => "Assistant Summary",
            (Self::Delete, _) => "Delete",
            (Self::Sync, _) => "Sync",
            (Self::New, _) => "New",
            (Self::Done, _) => "Done",
        }
    }
}

/// What `board_actions` needs to know besides the item itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActionCtx {
    /// The item belongs to the repository the TUI runs in.
    pub in_current_repo: bool,
    /// A `RUNNING` loop run is linked to the item (see `docs/DECISIONS.md`).
    pub loop_active: bool,
}

/// Actions valid for `item`, in display order (`Delete` last, rendered apart).
pub fn board_actions(item: &BoardItem, ctx: &ActionCtx) -> Vec<ActionId> {
    let mut out = Vec::new();
    match item {
        BoardItem::Ticket(t) => {
            if !ctx.loop_active {
                out.push(BoardAction::SetStatus);
            }
            out.push(BoardAction::Editor);
            if ctx.in_current_repo {
                out.push(if ctx.loop_active {
                    BoardAction::Stop
                } else {
                    BoardAction::Loop
                });
            }
            if t.active_loop_run_id.is_some() {
                out.push(BoardAction::Log);
            }
            out.push(BoardAction::Summarize);
            out.push(BoardAction::Delete);
        }
        BoardItem::StandaloneRun(r) => {
            out.push(BoardAction::Log);
            if ctx.in_current_repo && r.status == "RUNNING" {
                out.push(BoardAction::Stop);
            }
        }
    }
    out.into_iter().map(ActionId::Board).collect()
}

const RUNNING_EDIT_MSG: &str = "ticket is running; stop the loop first";

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum BoardInputMode {
    #[default]
    Normal,
    NewTicket(Box<TicketForm>),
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
    ConfirmDelete {
        ticket_id: String,
        dependents: usize,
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
    /// Loop run ids that are steps of workflow runs (kept out of General).
    workflow_linked_runs: BTreeSet<String>,
    pub projects: Vec<Project>,
    pub active_project: usize,
    /// Tickets plus standalone runs per project, parallel to `projects`.
    pub project_counts: Vec<usize>,
    configured_projects: Vec<PathBuf>,
    pub items: Vec<BoardItem>,
    pub rows: Vec<BoardRow>,
    pub selected_row: usize,
    pub done_collapsed: bool,
    pub detail_scroll: u16,
    pub input_mode: BoardInputMode,
    pub pending_editor: Option<PathBuf>,
    pub status_message: Option<String>,
    pub spawner: Arc<dyn Spawner>,
}

fn unix_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

impl BoardTuiState {
    pub fn new(repo_root: PathBuf, db_path: PathBuf) -> Self {
        Self::with_projects(repo_root, db_path, Vec::new())
    }

    /// `configured_projects` are the `[[projects]]` paths from `config.toml`.
    pub fn with_projects(
        repo_root: PathBuf,
        db_path: PathBuf,
        configured_projects: Vec<PathBuf>,
    ) -> Self {
        let mut state = Self {
            repo_root,
            db_path,
            tickets: Vec::new(),
            loop_runs: Vec::new(),
            run_states: BTreeMap::new(),
            workflow_linked_runs: BTreeSet::new(),
            projects: Vec::new(),
            active_project: 0,
            project_counts: Vec::new(),
            configured_projects,
            items: Vec::new(),
            rows: Vec::new(),
            selected_row: 0,
            done_collapsed: true,
            detail_scroll: 0,
            input_mode: BoardInputMode::Normal,
            pending_editor: None,
            status_message: None,
            spawner: Arc::new(ProcessSpawner::default()),
        };
        let _ = state.refresh(false);
        state
    }

    pub fn is_normal_mode(&self) -> bool {
        matches!(self.input_mode, BoardInputMode::Normal)
    }

    /// Drains asynchronous spawn failures reported by `self.spawner` into `status_message`.
    pub fn poll_spawn_failures(&mut self) {
        if let Some(last) = self.spawner.drain_failures().into_iter().last() {
            self.status_message = Some(format!("Loop launch failed: {last}"));
        }
    }

    /// Keybindings for the current mode; also the source of the footer hint line.
    pub fn keybindings(&self) -> KeyContext {
        let (screen, sections) = match &self.input_mode {
            BoardInputMode::Normal => {
                let read_only = self.active_key() != self.current_key();
                const RO: &str = "read-only outside the current repository";
                let loop_active = matches!(
                    self.selected_item(),
                    Some(BoardItem::Ticket(t)) if self.ticket_loop_active(t)
                );
                (
                    "Board & Runs".to_string(),
                    vec![KeySection::new(
                        "Board",
                        vec![
                            KeyEntry::new("j/k ↑/↓", "Move selection"),
                            KeyEntry::new("J/K PgDn/PgUp", "Scroll details"),
                            KeyEntry::new("Tab/Shift+Tab ←/→", "Switch project tab"),
                            KeyEntry::new("Enter", "Fold/unfold the Done group (on its header)"),
                            KeyEntry::new("r", "Sync tickets").hint("Sync"),
                            KeyEntry::new("n", "New ticket").hint("New"),
                            KeyEntry::new("s", "Set ticket status")
                                .hint("Set status")
                                .unavailable_if(
                                    loop_active,
                                    "loop running: stop it with [x] first",
                                ),
                            KeyEntry::new("e", "Edit the ticket").hint("Edit"),
                            KeyEntry::new("Ctrl+G", "Open the ticket file in $EDITOR"),
                            KeyEntry::new("l", "Launch loop for the ticket")
                                .hint("Loop")
                                .unavailable_if(read_only, RO),
                            KeyEntry::new("x", "Stop the active loop")
                                .hint("Stop")
                                .unavailable_if(read_only, RO),
                            KeyEntry::new("o", "Open the run log").hint("Log"),
                            KeyEntry::new("d", "Fold/unfold the Done group").hint("Done"),
                            KeyEntry::new("a", "Ask the Assistant to summarize the ticket"),
                            KeyEntry::new("D", "Delete the ticket (asks to confirm)")
                                .unavailable_if(
                                    loop_active,
                                    "loop running: stop it with [x] first",
                                ),
                        ],
                    )],
                )
            }
            BoardInputMode::NewTicket(_) => (
                "Board & Runs — New ticket".to_string(),
                vec![KeySection::new(
                    "New ticket",
                    vec![
                        KeyEntry::new("Tab / Shift+Tab", "Next / previous field"),
                        KeyEntry::new("Ctrl+S", "Save the ticket").hint("Save"),
                        KeyEntry::new("Ctrl+G", "Edit the Briefing in $EDITOR"),
                        KeyEntry::new("←/→", "Pick the loop (Loop field)"),
                        KeyEntry::new("Esc", "Cancel").hint("Cancel"),
                    ],
                )],
            ),
            BoardInputMode::LogModal { .. } => (
                "Board & Runs — Run log".to_string(),
                vec![KeySection::new(
                    "Run log",
                    vec![
                        KeyEntry::new("j/k ↑/↓", "Scroll").hint("Scroll"),
                        KeyEntry::new("PgUp/PgDn", "Scroll by page"),
                        KeyEntry::new("Esc/o/q", "Close").hint("Close"),
                    ],
                )],
            ),
            BoardInputMode::ConfirmDelete { .. } => (
                "Board & Runs — Delete ticket".to_string(),
                vec![KeySection::new(
                    "Delete ticket",
                    vec![
                        KeyEntry::new("y", "Delete the ticket").hint("Delete"),
                        KeyEntry::new("N/Esc", "Cancel").hint("Cancel"),
                    ],
                )],
            ),
            BoardInputMode::StatusPicker { .. } => (
                "Board & Runs — Set status".to_string(),
                vec![KeySection::new(
                    "Set status",
                    vec![
                        KeyEntry::new("j/k ↑/↓", "Choose status").hint("Choose"),
                        KeyEntry::new("Enter", "Apply").hint("Apply"),
                        KeyEntry::new("Esc/q", "Cancel").hint("Cancel"),
                    ],
                )],
            ),
        };
        KeyContext {
            screen,
            tab_sections: sections,
        }
    }

    fn ticket_loop_active(&self, t: &TicketRecord) -> bool {
        t.active_loop_run_id.as_ref().is_some_and(|rid| {
            self.loop_runs
                .iter()
                .any(|r| &r.run_id == rid && r.status == "RUNNING")
        })
    }

    fn action_ctx(&self, item: &BoardItem) -> ActionCtx {
        let current = self.current_key();
        match item {
            BoardItem::Ticket(t) => ActionCtx {
                in_current_repo: project_of_ticket(&t.repo_root) == current,
                loop_active: self.ticket_loop_active(t),
            },
            BoardItem::StandaloneRun(r) => ActionCtx {
                in_current_repo: project_of_run(&r.dir) == current,
                loop_active: r.status == "RUNNING",
            },
        }
    }

    /// Actions available for the selected item (empty on headers).
    pub fn selected_actions(&self) -> Vec<ActionId> {
        self.selected_item()
            .map(|item| board_actions(item, &self.action_ctx(item)))
            .unwrap_or_default()
    }

    /// Single entry point for an action, whether it came from a click or a key.
    pub fn handle_action(&mut self, action: BoardAction) -> anyhow::Result<()> {
        self.handle_key(KeyEvent::from(KeyCode::Char(action.key())))
    }

    /// Key of the active tab; the current repo when no tab list exists yet.
    pub fn active_key(&self) -> ProjectKey {
        self.projects
            .get(self.active_project)
            .map(|p| p.key.clone())
            .unwrap_or_else(|| self.current_key())
    }

    fn current_key(&self) -> ProjectKey {
        ProjectKey::Repo(canonical_or_normalized(&self.repo_root))
    }

    pub fn select_project(&mut self, idx: usize) {
        if idx >= self.projects.len() {
            return;
        }
        self.active_project = idx;
        self.selected_row = 0;
        self.detail_scroll = 0;
        self.rebuild_rows();
    }

    fn cycle_project(&mut self, forward: bool) {
        let n = self.projects.len();
        if n == 0 {
            return;
        }
        let next = if forward {
            (self.active_project + 1) % n
        } else {
            (self.active_project + n - 1) % n
        };
        self.select_project(next);
    }

    /// Loops can only be launched or stopped in the repository the TUI runs in.
    fn guard_current_repo(&mut self, key: &ProjectKey) -> bool {
        if *key == self.current_key() {
            return true;
        }
        self.status_message = Some("read-only outside the current repository".to_string());
        false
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
            // [r] syncs the repository of the active tab; General has no repo
            // and only reloads from the database.
            let sync_root = match self.active_key() {
                ProjectKey::Repo(p) if p.is_dir() => Some(p),
                ProjectKey::Repo(_) => None,
                ProjectKey::General => None,
            };
            match sync_root {
                None => {
                    self.status_message = Some(
                        match self.active_key() {
                            ProjectKey::General => "Reloaded from orch.db (General has no files)",
                            ProjectKey::Repo(_) => {
                                "Repository not found on disk; reloaded from orch.db"
                            }
                        }
                        .to_string(),
                    );
                }
                Some(root) => match sync_repo_tickets(&store, &root, now_ms) {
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
                },
            }
        }

        self.tickets = store.list_tickets(None, None, None)?;
        self.loop_runs = store.list_loops()?;
        let previous_key = self.active_key();
        let ticket_roots: Vec<String> = self.tickets.iter().map(|t| t.repo_root.clone()).collect();
        let run_dirs: Vec<String> = self.loop_runs.iter().map(|r| r.dir.clone()).collect();
        self.projects = discover_projects(
            &self.repo_root,
            &ticket_roots,
            &run_dirs,
            &self.configured_projects,
        );
        self.active_project = self
            .projects
            .iter()
            .position(|p| p.key == previous_key)
            .unwrap_or(0);
        self.run_states.clear();
        for rec in &self.loop_runs {
            let dir = Path::new(&rec.dir);
            if dir.is_dir() {
                if let Ok(st) = load_state(dir) {
                    self.run_states.insert(rec.run_id.clone(), st);
                }
            }
        }

        self.workflow_linked_runs = collect_workflow_linked_runs(&self.projects);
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

        let mut groups =
            group_by_project(&self.tickets, &self.loop_runs, &self.workflow_linked_runs);
        // Runs without ticket live only in General, merged across all repos.
        let mut all_runs: Vec<LoopRunRecord> = groups
            .values_mut()
            .flat_map(|g| std::mem::take(&mut g.standalone_runs))
            .collect();
        all_runs.sort_by_key(|r| r.created_at_ms);
        let recent_runs: Vec<LoopRunRecord> = all_runs.into_iter().rev().take(10).collect();
        self.project_counts = self
            .projects
            .iter()
            .map(|p| {
                let tickets = groups.get(&p.key).map_or(0, |g| g.tickets.len());
                if p.key == ProjectKey::General {
                    tickets + recent_runs.len()
                } else {
                    tickets
                }
            })
            .collect();
        let active_key = self.active_key();
        let active = groups.remove(&active_key).unwrap_or_default();

        for t in active.tickets {
            match t.status.board_column() {
                TicketBoardColumn::InProgress => in_progress.push(t),
                TicketBoardColumn::ReadyOrBlocked => ready_blocked.push(t),
                TicketBoardColumn::Backlog => backlog.push(t),
                TicketBoardColumn::Done => done.push(t),
            }
        }

        self.push_ticket_group("In Progress", in_progress, false, false);
        self.push_ticket_group("Ready / Blocked", ready_blocked, false, false);
        self.push_ticket_group("Backlog", backlog, false, false);
        self.push_ticket_group("Done", done, true, self.done_collapsed);

        let standalone = if active_key == ProjectKey::General {
            recent_runs
        } else {
            Vec::new()
        };
        if !standalone.is_empty() {
            self.rows.push(BoardRow::GroupHeader {
                label: "Runs without ticket".to_string(),
                count: standalone.len(),
                collapsible_done: false,
            });
            for run in standalone {
                let idx = self.items.len();
                self.items.push(BoardItem::StandaloneRun(Box::new(run)));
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
            self.items.push(BoardItem::Ticket(Box::new(t)));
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
        if let BoardInputMode::NewTicket(form) = &mut self.input_mode {
            if form.editor_path.is_some() {
                if let Err(msg) = form.finish_editor(res.is_ok()) {
                    form.error = Some(msg);
                }
                return;
            }
        }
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
            BoardInputMode::NewTicket(form) => {
                let outcome = form.handle_key(key);
                if let Some(path) = form.editor_request.take() {
                    self.pending_editor = Some(path);
                }
                match outcome {
                    FormOutcome::Continue => {}
                    FormOutcome::Cancel => {
                        if let Some(p) = form.editor_path.take() {
                            let _ = fs::remove_file(p);
                        }
                        self.input_mode = BoardInputMode::Normal;
                    }
                    FormOutcome::Submit => {
                        if let Some(draft) = form.validate() {
                            let editing = form.editing_id().map(str::to_string);
                            if let Some(p) = form.editor_path.take() {
                                let _ = fs::remove_file(p);
                            }
                            self.input_mode = BoardInputMode::Normal;
                            match editing {
                                Some(id) => self.apply_ticket_edit(&id, draft)?,
                                None => self.create_ticket(draft)?,
                            }
                        }
                    }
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
            BoardInputMode::ConfirmDelete { ticket_id, .. } => {
                match key.code {
                    KeyCode::Char('y') | KeyCode::Char('Y') => {
                        let id = ticket_id.clone();
                        self.input_mode = BoardInputMode::Normal;
                        self.delete_ticket(&id)?;
                    }
                    KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => {
                        self.input_mode = BoardInputMode::Normal;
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
            KeyCode::Tab if !key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.cycle_project(true);
            }
            KeyCode::Tab | KeyCode::BackTab => {
                self.cycle_project(false);
            }
            KeyCode::Right => {
                self.cycle_project(true);
            }
            KeyCode::Left => {
                self.cycle_project(false);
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
                self.open_new_ticket_form();
            }
            KeyCode::Char('s') => {
                self.open_status_picker();
            }
            KeyCode::Char('e') => {
                self.open_edit_form();
            }
            KeyCode::Char('g') if key.modifiers.contains(KeyModifiers::CONTROL) => {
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
            KeyCode::Char('D') => {
                self.open_delete_confirm();
            }
            _ => {}
        }
        Ok(())
    }

    fn open_delete_confirm(&mut self) {
        let Some(BoardItem::Ticket(ticket)) = self.selected_item().cloned() else {
            self.status_message = Some("Select a ticket to delete".to_string());
            return;
        };
        if self.ticket_loop_active(&ticket) {
            self.status_message =
                Some("Loop running: stop it with [x] before deleting".to_string());
            return;
        }
        let dependents = self
            .tickets
            .iter()
            .filter(|t| t.id != ticket.id && t.blocked_by.contains(&ticket.id))
            .count();
        self.input_mode = BoardInputMode::ConfirmDelete {
            ticket_id: ticket.id,
            dependents,
        };
    }

    fn delete_ticket(&mut self, ticket_id: &str) -> Result<()> {
        let store = OrchStore::open(&self.db_path)?;
        let Some(ticket) = store.get_ticket(ticket_id)? else {
            self.status_message = Some(format!("Ticket not found: {ticket_id}"));
            return Ok(());
        };
        if self.ticket_loop_active(&ticket) {
            self.status_message =
                Some("Loop running: stop it with [x] before deleting".to_string());
            return Ok(());
        }
        store.delete_ticket(ticket_id)?;
        let mut message = format!("Ticket deleted: {ticket_id}");
        if let Some(src) = ticket.source_path.as_deref() {
            let tickets_dir = Path::new(&ticket.repo_root).join(".loops/tickets");
            let inside = match (fs::canonicalize(src), fs::canonicalize(&tickets_dir)) {
                (Ok(f), Ok(d)) => f.starts_with(d),
                _ => false,
            };
            if inside {
                if let Err(e) = fs::remove_file(src) {
                    message = format!("{message} (file not removed: {e})");
                }
            }
        }
        self.refresh(false)?;
        self.selected_row = self.selected_row.min(self.rows.len().saturating_sub(1));
        self.detail_scroll = 0;
        self.status_message = Some(message);
        Ok(())
    }

    fn open_new_ticket_form(&mut self) {
        let repo = match self.active_key() {
            ProjectKey::Repo(p) => p,
            ProjectKey::General => self.repo_root.clone(),
        };
        let ids = self.tickets.iter().map(|t| t.id.clone()).collect();
        self.input_mode =
            BoardInputMode::NewTicket(Box::new(TicketForm::new(list_loop_names(&repo), ids)));
    }

    fn open_edit_form(&mut self) {
        let Some(BoardItem::Ticket(ticket)) = self.selected_item().cloned() else {
            self.status_message = Some("Select a ticket to edit".to_string());
            return;
        };
        if self.ticket_loop_active(&ticket) {
            self.status_message = Some(RUNNING_EDIT_MSG.to_string());
            return;
        }
        let repo = match project_of_ticket(&ticket.repo_root) {
            ProjectKey::Repo(p) => p,
            ProjectKey::General => self.repo_root.clone(),
        };
        let ids = self
            .tickets
            .iter()
            .filter(|t| t.id != ticket.id)
            .map(|t| t.id.clone())
            .collect();
        self.input_mode = BoardInputMode::NewTicket(Box::new(TicketForm::for_edit(
            &ticket,
            list_loop_names(&repo),
            ids,
        )));
    }

    /// Persists an edit to the DB and patches the ticket file key by key, so
    /// unknown frontmatter keys, comments and formatting survive.
    fn apply_ticket_edit(&mut self, ticket_id: &str, draft: TicketDraft) -> Result<()> {
        let store = OrchStore::open(&self.db_path)?;
        let Some(current) = store.get_ticket(ticket_id)? else {
            self.status_message = Some(format!("Ticket not found: {ticket_id}"));
            return Ok(());
        };
        if self.ticket_loop_active(&current) {
            self.status_message = Some(RUNNING_EDIT_MSG.to_string());
            return Ok(());
        }
        let briefing_changed = draft.briefing.trim_end() != current.briefing_md.trim_end();
        let briefing = format!("{}\n", draft.briefing.trim_end());
        let mut patch = TicketPatch::default();
        let mut file_patch = TicketFilePatch::default();
        if draft.title != current.title {
            patch.title = Some(draft.title.clone());
            file_patch.title = Some(draft.title.clone());
        }
        if draft.workflow != current.workflow {
            patch.workflow = Some(draft.workflow.clone());
            file_patch.workflow = Some(draft.workflow.clone());
        }
        if draft.priority != current.priority {
            patch.priority = Some(draft.priority.clone());
            file_patch.priority = Some(draft.priority.clone());
        }
        if draft.blocked_by != current.blocked_by {
            patch.blocked_by = Some(draft.blocked_by.clone());
            file_patch.blocked_by = Some(
                draft
                    .blocked_by
                    .iter()
                    .map(|d| local_dependency_id(&current.feature, d))
                    .collect(),
            );
        }
        if draft.files != current.files {
            patch.files = Some(draft.files.clone());
            file_patch.files = Some(draft.files.clone());
        }
        if draft.gate_cmds != current.gate_cmds {
            patch.gate_cmds = Some(draft.gate_cmds.clone());
            file_patch.gate_cmds = Some(draft.gate_cmds.clone());
        }
        if briefing_changed {
            patch.briefing_md = Some(briefing.clone());
            file_patch.body = Some(briefing);
        }

        let mut warning = None;
        if let Some(src) = current.source_path.as_deref() {
            let p = Path::new(src);
            if p.is_file() {
                match patch_ticket_file(p, &file_patch) {
                    Ok(()) => {
                        let raw = fs::read_to_string(p).unwrap_or_default();
                        patch.content_hash = Some(Some(sha256_hex(&raw)));
                    }
                    Err(e) => warning = Some(format!("file not updated: {e}")),
                }
            }
        }
        store.update_ticket(ticket_id, &patch, unix_now_ms())?;
        self.refresh(false)?;
        self.reselect_ticket(ticket_id);
        self.status_message = Some(match warning {
            Some(w) => format!("Ticket updated: {ticket_id} ({w})"),
            None => format!("Ticket updated: {ticket_id}"),
        });
        Ok(())
    }

    fn create_ticket(&mut self, draft: TicketDraft) -> Result<()> {
        let title = draft.title.as_str();
        let store = OrchStore::open(&self.db_path)?;
        let now_ms = unix_now_ms();
        // The ticket belongs to the repository of the active tab; General has
        // no repository, so its tickets live only in the database.
        let target_root = match self.active_key() {
            ProjectKey::Repo(p) if p.is_dir() => Some(p),
            ProjectKey::Repo(p) => {
                self.status_message = Some(format!("Repository not found: {}", p.display()));
                return Ok(());
            }
            ProjectKey::General => None,
        };
        let local_id = format!("t-{}", now_ms % 1_000_000);
        let id = format!("{}/{local_id}", draft.feature);
        let mut record = TicketRecord {
            id,
            repo_root: target_root
                .as_ref()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default(),
            feature: draft.feature.clone(),
            title: title.to_string(),
            status: TicketStatus::Ready,
            blocked_by: draft.blocked_by.clone(),
            files: draft.files.clone(),
            workflow: Some(
                draft
                    .workflow
                    .clone()
                    .unwrap_or_else(|| "worker-reviewer".to_string()),
            ),
            gate_cmds: draft.gate_cmds.clone(),
            domain: Vec::new(),
            priority: draft.priority.clone(),
            source_path: None,
            content_hash: None,
            briefing_md: if draft.briefing.trim().is_empty() {
                format!("## Goal\n{title}\n")
            } else {
                format!("{}\n", draft.briefing)
            },
            active_loop_run_id: None,
            last_cycle: None,
            last_stage: None,
            last_verdict: None,
            summary_md: None,
            worktree_path: None,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
        };
        if let Some(root) = &target_root {
            let path = materialize_ticket_file(root, &record)?;
            let raw = fs::read_to_string(&path)?;
            record.source_path = Some(path.to_string_lossy().to_string());
            record.content_hash = Some(sha256_hex(&raw));
        }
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
        // Always the ticket's own repository, never the repo the TUI runs in:
        // materializing elsewhere would move the ticket to another tab on sync.
        let existing = ticket
            .source_path
            .as_deref()
            .map(PathBuf::from)
            .filter(|p| p.is_file());
        if let Some(p) = existing {
            self.pending_editor = Some(p);
            return Ok(());
        }
        if matches!(project_of_ticket(&ticket.repo_root), ProjectKey::General) {
            self.status_message = Some("no file for General tickets".to_string());
            return Ok(());
        }
        let ticket_root = PathBuf::from(&ticket.repo_root);
        if !ticket_root.is_dir() {
            self.status_message = Some(format!("Repository not found: {}", ticket_root.display()));
            return Ok(());
        }
        let p = materialize_ticket_file(&ticket_root, &ticket)?;
        if ticket.source_path.is_none() {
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
        }
        self.pending_editor = Some(p);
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
        if !self.guard_current_repo(&project_of_ticket(&ticket.repo_root)) {
            return Ok(());
        }
        let workflow = ticket
            .workflow
            .clone()
            .filter(|w| !w.trim().is_empty())
            .unwrap_or_else(|| "worker-reviewer".to_string());
        let args = run_ticket_args(&workflow, &ticket.id);
        match self.spawner.spawn(&self.repo_root, &args) {
            Ok(()) => {
                self.status_message = Some(format!("Loop '{workflow}' launched for {}", ticket.id));
            }
            Err(e) => {
                self.status_message = Some(format!("Failed to launch loop: {e}"));
            }
        }
        Ok(())
    }

    fn stop_selected_loop(&mut self) -> Result<()> {
        let Some((run_id, run_dir)) = self.selected_run_id_and_dir() else {
            self.status_message = Some("No active loop selected".to_string());
            return Ok(());
        };
        let owner = match self.selected_item() {
            Some(BoardItem::Ticket(t)) => project_of_ticket(&t.repo_root),
            _ => run_dir.as_deref().map_or(ProjectKey::General, |d| {
                project_of_run(&d.to_string_lossy())
            }),
        };
        if !self.guard_current_repo(&owner) {
            return Ok(());
        }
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
        self.render_right_pane(frame, panes[1], theme, hit_map);

        match &self.input_mode {
            BoardInputMode::LogModal {
                title,
                lines,
                scroll,
            } => {
                render_log_modal(frame, area, title, lines, *scroll, theme);
            }
            BoardInputMode::NewTicket(form) => {
                render_new_ticket_modal(frame, area, form, theme);
            }
            BoardInputMode::StatusPicker {
                current, selected, ..
            } => {
                render_status_picker_modal(frame, area, *current, *selected, theme);
            }
            BoardInputMode::ConfirmDelete {
                ticket_id,
                dependents,
            } => {
                render_delete_modal(frame, area, ticket_id, *dependents, theme);
            }
            BoardInputMode::Normal => {}
        }
    }

    fn render_left_pane(&self, frame: &mut Frame, area: Rect, theme: &Theme, hit_map: &mut HitMap) {
        let block = Block::default()
            .title(" Tickets & DAG ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(theme.border_focus));
        let full_inner = block.inner(area);
        frame.render_widget(block, area);
        self.render_left_title_actions(frame, area, theme, hit_map);
        if full_inner.height == 0 {
            return;
        }
        let tabs_rect = Rect::new(full_inner.x, full_inner.y, full_inner.width, 1);
        self.render_project_tabs(frame, tabs_rect, theme, hit_map);
        let mut inner = Rect::new(
            full_inner.x,
            full_inner.y + 1,
            full_inner.width,
            full_inner.height - 1,
        );

        if let Some(text) = self.cycle_banner() {
            if inner.height > 0 {
                let banner = Rect::new(inner.x, inner.y, inner.width, 1);
                frame.render_widget(
                    Paragraph::new(Span::styled(
                        truncate_chars(&text, inner.width as usize),
                        Style::default()
                            .fg(theme.warning)
                            .add_modifier(Modifier::BOLD),
                    )),
                    banner,
                );
                inner = Rect::new(inner.x, inner.y + 1, inner.width, inner.height - 1);
            }
        }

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
                    let text = format!("{chevron}{label} ({count})");
                    let mut spans = vec![Span::styled(text.clone(), style)];
                    if *collapsible_done {
                        let used = text.chars().count();
                        let hint = "[d]";
                        let w = inner.width as usize;
                        if w > used + hint.len() {
                            let hint_style = if selected {
                                style
                            } else {
                                Style::default().fg(theme.muted)
                            };
                            spans.push(Span::styled(
                                format!("{}{hint}", " ".repeat(w - used - hint.len())),
                                hint_style,
                            ));
                        }
                    }
                    let line = Line::from(spans);
                    lines.push(if selected {
                        line.style(Style::default().bg(theme.selection_bg))
                    } else {
                        line
                    });
                }
                BoardRow::Item(item_idx) => {
                    let line = match &self.items[*item_idx] {
                        BoardItem::Ticket(t) => {
                            let (icon, icon_color) = status_icon_and_color(t.status, theme);
                            let unmet = unmet_dependencies(t, &by_id);
                            let fg = if selected {
                                theme.selection_fg
                            } else {
                                theme.text
                            };
                            let badge = self.ticket_badge(t, &unmet, theme);
                            let id_w = t.id.chars().count();
                            let width = inner.width as usize;
                            // "▶ " + icon + " " + id + " " = prefix before the title.
                            let prefix_w = 2 + 2 + id_w + 1;
                            let badge_w = badge.as_ref().map_or(0, |(b, _)| b.chars().count());
                            // Badge needs a gap and at least one title char; otherwise it drops.
                            let badge = badge.filter(|_| width > prefix_w + 2 + badge_w);
                            let badge_w = badge.as_ref().map_or(0, |(b, _)| b.chars().count() + 1);
                            let title_budget = width.saturating_sub(prefix_w + badge_w);
                            let title = truncate_chars(&t.title, title_budget);
                            let used = prefix_w + title.chars().count();
                            let mut spans = vec![
                                Span::styled(
                                    if selected { "▶ " } else { "  " },
                                    Style::default().fg(theme.accent),
                                ),
                                Span::styled(format!("{icon} "), Style::default().fg(icon_color)),
                                Span::styled(
                                    format!("{} ", t.id),
                                    Style::default().fg(fg).add_modifier(Modifier::BOLD),
                                ),
                                Span::styled(title, Style::default().fg(fg)),
                            ];
                            if let Some((text, color)) = badge {
                                let pad = width.saturating_sub(used + text.chars().count());
                                spans.push(Span::raw(" ".repeat(pad)));
                                spans.push(Span::styled(text, Style::default().fg(color)));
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

    /// `[n] New [r] Sync` on the right of the left pane title, clickable.
    fn render_left_title_actions(
        &self,
        frame: &mut Frame,
        area: Rect,
        theme: &Theme,
        hit_map: &mut HitMap,
    ) {
        const NEW: &str = "[n] New";
        const SYNC: &str = "[r] Sync";
        let total = NEW.len() + 1 + SYNC.len();
        // Border corners (2) + left title (" Tickets & DAG " = 15) + padding.
        if (area.width as usize) < total + 2 + 15 + 2 {
            return;
        }
        let x0 = area.x + area.width - 1 - 1 - total as u16;
        let y = area.y;
        let style = Style::default().fg(theme.info);
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(NEW, style),
                Span::raw(" "),
                Span::styled(SYNC, style),
            ])),
            Rect::new(x0, y, total as u16, 1),
        );
        hit_map.push(
            Rect::new(x0, y, NEW.len() as u16, 1),
            HitTarget::Action(ActionId::Board(BoardAction::New)),
        );
        hit_map.push(
            Rect::new(x0 + NEW.len() as u16 + 1, y, SYNC.len() as u16, 1),
            HitTarget::Action(ActionId::Board(BoardAction::Sync)),
        );
    }

    /// Cycle warning for the active tab's tickets, e.g. `▲ DAG cycle detected: A → B → A`.
    fn cycle_banner(&self) -> Option<String> {
        let key = self.active_key();
        let active: Vec<TicketRecord> =
            group_by_project(&self.tickets, &self.loop_runs, &self.workflow_linked_runs)
                .remove(&key)
                .map(|g| g.tickets)
                .unwrap_or_default();
        let cycles = detect_ticket_cycles(&active);
        let first = cycles.first()?;
        let mut text = format!("▲ DAG cycle detected: {}", first.join(" → "));
        if cycles.len() > 1 {
            text.push_str(&format!(" (+{} more)", cycles.len() - 1));
        }
        Some(text)
    }

    /// Right-aligned badge: waiting > active loop cycle > last verdict.
    fn ticket_badge(
        &self,
        t: &TicketRecord,
        unmet: &[String],
        theme: &Theme,
    ) -> Option<(String, ratatui::style::Color)> {
        if !unmet.is_empty() {
            return Some((format!("[waiting: {}]", unmet.join(",")), theme.warning));
        }
        if let Some(rid) = &t.active_loop_run_id {
            if let Some(st) = self.run_states.get(rid) {
                let stage = st
                    .active_stage
                    .as_ref()
                    .map(|a| a.stage_id.as_str())
                    .or_else(|| st.executions.last().map(|e| e.stage_id.as_str()))
                    .unwrap_or(st.status.as_str());
                return Some((
                    format!("(c{}/{} • {})", st.current_cycle, st.max_cycles, stage),
                    theme.info,
                ));
            }
            if let (Some(c), Some(stage)) = (t.last_cycle, t.last_stage.as_deref()) {
                return Some((format!("(c{c} • {stage})"), theme.muted));
            }
        }
        let v = t.last_verdict.as_deref().filter(|v| !v.is_empty())?;
        let color = match v.to_ascii_uppercase().as_str() {
            "PASS" => theme.success,
            "ESCALATE" | "NEEDS_DECISION" => theme.warning,
            "FAIL" | "FAILED" | "REJECT" => theme.danger,
            _ => theme.muted,
        };
        Some((format!("[{v}]"), color))
    }

    /// Selected ticket's `source_path` relative to its repo, truncated on the left with `…`.
    fn source_path_title(&self, pane_width: u16) -> String {
        let Some(BoardItem::Ticket(t)) = self.selected_item() else {
            return String::new();
        };
        let Some(sp) = t.source_path.as_deref() else {
            return String::new();
        };
        let root = if t.repo_root.is_empty() {
            self.repo_root.as_path()
        } else {
            Path::new(&t.repo_root)
        };
        let rel = Path::new(sp)
            .strip_prefix(root)
            .or_else(|_| Path::new(sp).strip_prefix(&self.repo_root))
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|_| sp.to_string());
        // Leave room for corners, the left title (" Details & Progress " = 20) and padding.
        let budget = (pane_width as usize).saturating_sub(2 + 20 + 3);
        if budget < 2 {
            return String::new();
        }
        let chars: Vec<char> = rel.chars().collect();
        let body = if chars.len() <= budget {
            rel
        } else {
            let tail: String = chars[chars.len() - (budget - 1)..].iter().collect();
            format!("…{tail}")
        };
        format!(" {body} ")
    }

    /// One tab per project; when they do not fit, the leading tabs scroll out
    /// so the active one stays visible.
    fn render_project_tabs(
        &self,
        frame: &mut Frame,
        area: Rect,
        theme: &Theme,
        hit_map: &mut HitMap,
    ) {
        let width = area.width as usize;
        let labels: Vec<String> = self
            .projects
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let count = self.project_counts.get(i).copied().unwrap_or(0);
                format!(" {} ({count}) ", p.label)
            })
            .collect();
        let widths: Vec<usize> = labels.iter().map(|l| l.chars().count() + 1).collect();
        let mut start = 0;
        while start < self.active_project
            && widths[start..=self.active_project].iter().sum::<usize>() > width
        {
            start += 1;
        }
        let mut spans: Vec<Span<'static>> = Vec::new();
        let mut x = 0usize;
        for (i, label) in labels.iter().enumerate().skip(start) {
            if x >= width {
                break;
            }
            let text = truncate_chars(label, width - x);
            let w = text.chars().count();
            let style = if i == self.active_project {
                Style::default()
                    .fg(theme.selection_fg)
                    .bg(theme.selection_bg)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme.muted)
            };
            hit_map.push(
                Rect::new(area.x + x as u16, area.y, w as u16, 1),
                HitTarget::ProjectTab(i),
            );
            spans.push(Span::styled(text, style));
            spans.push(Span::raw(" "));
            x += w + 1;
        }
        frame.render_widget(Paragraph::new(Line::from(spans)), area);
    }

    fn run_dir(&self, run_id: &str) -> PathBuf {
        self.loop_runs
            .iter()
            .find(|r| r.run_id == run_id)
            .map(|r| PathBuf::from(&r.dir))
            .unwrap_or_else(|| self.repo_root.join(".loops/runs").join(run_id))
    }

    fn progress_box(
        &self,
        run_id: &str,
        st: &RunState,
        width: usize,
        theme: &Theme,
    ) -> Vec<Line<'static>> {
        let mut logs = Vec::new();
        collect_log_files(&self.run_dir(run_id), &mut logs);
        let defined = load_stage_ids(&self.repo_root, &st.workflow);
        progress_box_lines(
            st,
            &progress_stage_ids(st, defined),
            logs.len(),
            width,
            theme,
        )
    }

    /// Detail of a run: header, progress box, one card per stage execution and report.
    fn run_detail_lines(
        &self,
        r: &LoopRunRecord,
        width: usize,
        theme: &Theme,
    ) -> Vec<Line<'static>> {
        let muted = Style::default().fg(theme.muted);
        let dir = PathBuf::from(&r.dir);
        let mut lines = vec![Line::from(vec![
            Span::styled(
                format!("⟳ {} ", r.run_id),
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!("({})", r.workflow), Style::default().fg(theme.text)),
        ])];
        let first = fs::read_to_string(dir.join("input.md"))
            .ok()
            .and_then(|t| t.lines().find(|l| !l.trim().is_empty()).map(str::to_string));
        if let Some(first) = first {
            lines.push(Line::from(Span::styled(
                truncate_chars(first.trim(), width),
                muted,
            )));
        }
        let Some(st) = self.run_states.get(&r.run_id) else {
            lines.push(Line::from(Span::styled(
                format!("Status: {} | Dir: {}", r.status, r.dir),
                muted,
            )));
            return lines;
        };
        lines.push(Line::from(""));
        lines.extend(self.progress_box(&r.run_id, st, width, theme));
        if !st.executions.is_empty() {
            lines.push(Line::from(""));
            lines.extend(section_header("STAGE EXECUTIONS", width, theme));
            for e in &st.executions {
                lines.extend(execution_card_lines(e, width, theme));
            }
        }
        lines.push(Line::from(""));
        match fs::read_to_string(dir.join("report.md")) {
            Ok(report) if !report.trim().is_empty() => {
                lines.extend(section_header(
                    &format!("Loop Report: {}", r.run_id),
                    width,
                    theme,
                ));
                lines.extend(render_markdown(&report, width, theme));
            }
            _ => {
                let chip = |label: &str, value: String, color| {
                    vec![
                        Span::styled(format!("{label}: "), muted),
                        Span::styled(value, Style::default().fg(color)),
                    ]
                };
                lines.extend(section_header("REPORT", width, theme));
                lines.push(Line::from(chip("Loop", st.workflow.clone(), theme.text)));
                lines.push(Line::from(chip(
                    &format!("Status (cycle {}/{})", st.current_cycle, st.max_cycles),
                    st.status.as_str().to_string(),
                    verdict_color(st.status, theme),
                )));
                lines.push(Line::from(chip(
                    "Branch",
                    st.branch.clone().unwrap_or_else(|| "-".to_string()),
                    theme.info,
                )));
            }
        }
        lines
    }

    fn render_right_pane(
        &self,
        frame: &mut Frame,
        area: Rect,
        theme: &Theme,
        hit_map: &mut HitMap,
    ) {
        let block = Block::default()
            .title(" Details & Progress ")
            .title_top(
                Line::from(Span::styled(
                    self.source_path_title(area.width),
                    Style::default().fg(theme.muted),
                ))
                .right_aligned(),
            )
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
                    &t.priority,
                    content_width,
                    theme,
                ));
                if !t.blocked_by.is_empty() {
                    let mut spans = vec![Span::styled(
                        "Depends on: ",
                        Style::default().fg(theme.muted),
                    )];
                    for (i, dep) in t.blocked_by.iter().enumerate() {
                        if i > 0 {
                            spans.push(Span::raw(" "));
                        }
                        let done = self
                            .tickets
                            .iter()
                            .any(|d| d.id == *dep && d.status.is_complete());
                        let (sym, color) = if done {
                            ("✓", theme.success)
                        } else {
                            ("◌", theme.warning)
                        };
                        spans.push(Span::styled(
                            format!("{sym} {dep}"),
                            Style::default().fg(color),
                        ));
                    }
                    lines.push(Line::from(spans));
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
                        lines.push(Line::from(""));
                        lines.extend(self.progress_box(rid, st, content_width, theme));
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
                        lines.extend(section_header("SUMMARY", content_width, theme));
                        lines.extend(render_markdown(summary, content_width, theme));
                    }
                }

                if !t.briefing_md.trim().is_empty() {
                    lines.push(Line::from(""));
                    lines.extend(section_header("BRIEFING", content_width, theme));
                    lines.extend(render_markdown(&t.briefing_md, content_width, theme));
                }
            }
            Some(BoardItem::StandaloneRun(r)) => {
                lines.extend(self.run_detail_lines(r, content_width, theme));
            }
        }

        frame.render_widget(
            Paragraph::new(lines)
                .scroll((self.detail_scroll, 0))
                .wrap(Wrap { trim: false }),
            chunks[0],
        );

        let actions = if self.is_normal_mode() {
            self.selected_actions()
        } else {
            Vec::new()
        };
        match self.selected_item() {
            Some(item) if !actions.is_empty() => {
                self.render_action_bar(frame, chunks[1], item, &actions, theme, hit_map)
            }
            _ => {
                let hint = crate::tui::keys::hint_line(&self.keybindings().tab_sections);
                frame.render_widget(
                    Paragraph::new(Span::styled(hint, Style::default().fg(theme.muted))),
                    chunks[1],
                );
            }
        }
    }

    /// Clickable footer: `[k] Label` per action; `Delete` sits at the right in danger.
    fn render_action_bar(
        &self,
        frame: &mut Frame,
        area: Rect,
        item: &BoardItem,
        actions: &[ActionId],
        theme: &Theme,
        hit_map: &mut HitMap,
    ) {
        let mut x = area.x;
        let end = area.x + area.width;
        for id in actions {
            let ActionId::Board(action) = *id else {
                continue;
            };
            let text = format!("[{}] {}", action.key(), action.label(item));
            let w = text.chars().count() as u16;
            let (rect_x, style) = if action == BoardAction::Delete {
                let dx = end.saturating_sub(w).max(x);
                (dx, Style::default().fg(theme.danger))
            } else {
                (x, Style::default().fg(theme.muted))
            };
            if rect_x + w > end {
                break;
            }
            let rect = Rect::new(rect_x, area.y, w, 1);
            frame.render_widget(Paragraph::new(Span::styled(text, style)), rect);
            hit_map.push(rect, HitTarget::Action(*id));
            if action != BoardAction::Delete {
                x = rect_x + w + 2;
            }
        }
    }
}

pub(crate) fn status_icon_and_color(
    status: TicketStatus,
    theme: &Theme,
) -> (&'static str, ratatui::style::Color) {
    match status {
        TicketStatus::Running => ("●", theme.info),
        TicketStatus::Ready => ("○", theme.accent),
        TicketStatus::NeedsDecision => ("!", theme.warning),
        TicketStatus::Failed => ("✗", theme.danger),
        TicketStatus::Backlog => ("◌", theme.muted),
        TicketStatus::Merged | TicketStatus::Done => ("✓", theme.success),
        TicketStatus::Cancelled => ("–", theme.muted),
    }
}

/// Section title in muted bold followed by a full-width rule.
fn section_header(title: &str, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    vec![
        Line::from(Span::styled(
            title.to_string(),
            Style::default()
                .fg(theme.muted)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::styled(
            "─".repeat(width),
            Style::default().fg(theme.border),
        )),
    ]
}

/// Stage ids of the loop definition (`.loops/loops/<name>.toml` under `repo`).
/// Loop run ids cited by `.loops/workflow-runs/*/state.json` of each known
/// repo. Unreadable or invalid state files are skipped.
fn collect_workflow_linked_runs(projects: &[Project]) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for p in projects {
        let ProjectKey::Repo(repo) = &p.key else {
            continue;
        };
        let Ok(entries) = fs::read_dir(repo.join(".loops/workflow-runs")) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(st) = load_pipeline_state(&entry.path()) else {
                continue;
            };
            out.extend(st.steps.into_iter().filter_map(|s| s.loop_run_id));
            out.extend(st.active_loop_run_id);
        }
    }
    out
}

fn load_stage_ids(repo: &Path, workflow: &str) -> Option<Vec<String>> {
    if workflow.is_empty()
        || !workflow
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        return None;
    }
    let raw =
        fs::read_to_string(repo.join(".loops/loops").join(format!("{workflow}.toml"))).ok()?;
    let wf = parse_workflow_unresolved(&raw).ok()?;
    Some(wf.stages.into_iter().map(|s| s.id).collect())
}

/// Stages to show: the definition's stages (plus any executed extras), or only the
/// executed/active ones when the definition is unavailable.
fn progress_stage_ids(st: &RunState, defined: Option<Vec<String>>) -> Vec<String> {
    let mut ids = defined.unwrap_or_default();
    let executed = st
        .executions
        .iter()
        .map(|e| &e.stage_id)
        .chain(st.active_stage.iter().map(|a| &a.stage_id));
    for id in executed {
        if !ids.contains(id) {
            ids.push(id.clone());
        }
    }
    ids
}

/// `1.2s` / `3m05s` style duration.
fn format_duration_ms(ms: u64) -> String {
    if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        format!("{}m{:02}s", ms / 60_000, (ms % 60_000) / 1000)
    }
}

/// Two-line card: `[stage] cycle n` + right-aligned `VERDICT (dur)`, then error/summary.
fn execution_card_lines(e: &Execution, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let (label, color) = match (&e.verdict, e.error.is_some()) {
        (Some(v), _) => (
            v.as_str().to_string(),
            if matches!(v, Verdict::Pass) {
                theme.success
            } else {
                theme.warning
            },
        ),
        (None, true) => (e.outcome.to_uppercase(), theme.danger),
        (None, false) => (e.outcome.to_uppercase(), theme.muted),
    };
    let left = format!("[{}] cycle {}", e.stage_id, e.cycle);
    let right = format!("{label} ({})", format_duration_ms(e.duration_ms));
    let right_w = right.chars().count();
    let left = truncate_chars(&left, width.saturating_sub(right_w + 1));
    let pad = width.saturating_sub(left.chars().count() + right_w).max(1);
    let mut lines = vec![Line::from(vec![
        Span::styled(left, Style::default().fg(theme.text)),
        Span::raw(" ".repeat(pad)),
        Span::styled(right, Style::default().fg(color)),
    ])];
    let detail = e
        .error
        .as_deref()
        .and_then(|t| t.lines().find(|l| !l.trim().is_empty()));
    if let Some(d) = detail {
        lines.push(Line::from(Span::styled(
            truncate_chars(d.trim(), width),
            Style::default().fg(theme.danger),
        )));
    }
    lines
}

fn verdict_color(status: RunStatus, theme: &Theme) -> ratatui::style::Color {
    match status {
        RunStatus::Pass => theme.success,
        RunStatus::Running => theme.info,
        RunStatus::Escalate => theme.warning,
        RunStatus::Error | RunStatus::Cancelled | RunStatus::Paused => theme.danger,
    }
}

/// Bordered progress box: header (`[VERDICT] run cycle X/Y` + raw logs button) and
/// the stage chips, wrapped to the available width.
fn progress_box_lines(
    st: &RunState,
    stage_ids: &[String],
    log_count: usize,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let inner = width.saturating_sub(4).max(1);
    let border = Style::default().fg(theme.border);
    let pad_line = |mut spans: Vec<Span<'static>>, used: usize| {
        spans.insert(0, Span::styled("│ ", border));
        spans.push(Span::raw(" ".repeat(inner.saturating_sub(used))));
        spans.push(Span::styled(" │", border));
        Line::from(spans)
    };

    let verdict = format!("[{}]", st.status.as_str().to_uppercase());
    let left = format!(
        " {} cycle {}/{}",
        st.run_id, st.current_cycle, st.max_cycles
    );
    let button = format!("[o] Raw logs ({log_count})");
    let left_len = verdict.chars().count() + left.chars().count();
    let gap = inner
        .saturating_sub(left_len + button.chars().count())
        .max(1);
    let head = pad_line(
        vec![
            Span::styled(
                verdict.clone(),
                Style::default()
                    .fg(verdict_color(st.status, theme))
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(left.clone(), Style::default().fg(theme.muted)),
            Span::raw(" ".repeat(gap)),
            Span::styled(button.clone(), Style::default().fg(theme.accent)),
        ],
        left_len + gap + button.chars().count(),
    );

    let mut out = vec![
        Line::from(Span::styled(
            format!("┌{}┐", "─".repeat(width.saturating_sub(2))),
            border,
        )),
        head,
    ];

    let mut cur: Vec<Span<'static>> = Vec::new();
    let mut cur_len = 0usize;
    for id in stage_ids {
        let active = st.active_stage.as_ref().is_some_and(|a| a.stage_id == *id);
        let ran = st.executions.iter().any(|e| e.stage_id == *id);
        let (sym, color) = if active {
            ("●", theme.info)
        } else if ran {
            ("✓", theme.success)
        } else {
            ("○", theme.muted)
        };
        let chip = format!("[{sym} {id}]");
        let chip_len = chip.chars().count();
        let sep = " ─▶ ";
        let sep_len = sep.chars().count();
        if cur_len > 0 && cur_len + sep_len + chip_len > inner {
            out.push(pad_line(std::mem::take(&mut cur), cur_len));
            cur_len = 0;
        }
        if cur_len > 0 {
            cur.push(Span::styled(sep, Style::default().fg(theme.muted)));
            cur_len += sep_len;
        }
        cur_len += chip_len;
        cur.push(Span::styled(chip, Style::default().fg(color)));
    }
    if !cur.is_empty() {
        out.push(pad_line(cur, cur_len));
    }
    out.push(Line::from(Span::styled(
        format!("└{}┘", "─".repeat(width.saturating_sub(2))),
        border,
    )));
    out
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

fn render_new_ticket_modal(frame: &mut Frame, area: Rect, form: &TicketForm, theme: &Theme) {
    let popup = centered_rect(70, 80, area);
    frame.render_widget(Clear, popup);
    let block = Block::default()
        .title(if form.editing_id().is_some() {
            " Edit Ticket [Tab next | Ctrl+S save | Esc cancel] "
        } else {
            " New Ticket [Tab next | Ctrl+S create | Esc cancel] "
        })
        .borders(Borders::ALL)
        .border_style(Style::default().fg(theme.border_focus));
    let inner_width = popup.width.saturating_sub(2) as usize;
    let mut form = form.clone();
    let text = form.render_lines(inner_width, theme);
    frame.render_widget(Paragraph::new(text).block(block), popup);
}

/// Names of the loops defined in `<repo>/.loops/loops/*.toml`, sorted.
fn list_loop_names(repo: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(repo.join(".loops/loops"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            (p.extension().is_some_and(|x| x == "toml"))
                .then(|| p.file_stem().map(|s| s.to_string_lossy().to_string()))
                .flatten()
        })
        .collect();
    names.sort();
    names
}

fn render_delete_modal(
    frame: &mut Frame,
    area: Rect,
    ticket_id: &str,
    dependents: usize,
    theme: &Theme,
) {
    let popup = centered_rect(50, 25, area);
    frame.render_widget(Clear, popup);
    let block = Block::default()
        .title(" Delete ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(theme.danger));
    let mut lines = vec![Line::from(Span::styled(
        format!("Delete ticket {ticket_id}? [y/N]"),
        Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
    ))];
    if dependents > 0 {
        lines.push(Line::from(Span::styled(
            format!("{dependents} tickets depend on it"),
            Style::default().fg(theme.warning),
        )));
    }
    frame.render_widget(Paragraph::new(lines).block(block), popup);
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

/// Ticket header: exactly 2 lines (`id title` / `Loop: <name>` [+ `Priority: <p>`]),
/// each at most `width` chars.
fn ticket_header_lines(
    id: &str,
    title: &str,
    workflow: Option<&str>,
    priority: &str,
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
    let mut second_text = format!("Loop: {}", workflow.unwrap_or("(default)"));
    if !priority.is_empty() && priority != "normal" {
        second_text.push_str(&format!("  Priority: {priority}"));
    }
    let second = Span::styled(
        truncate_chars(&second_text, width),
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
                domain: vec![],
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
            domain: vec![],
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
        assert!(render_text(&mut board).contains("[s] Status"));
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

    fn ctrl_s() -> KeyEvent {
        KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL)
    }

    fn type_text(board: &mut BoardTuiState, text: &str) {
        for ch in text.chars() {
            board.handle_key(key(KeyCode::Char(ch))).unwrap();
        }
    }

    #[test]
    fn new_ticket_unknown_blocked_by_shows_error_and_does_not_create() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        let mut board = BoardTuiState::new(repo, tmp.path().join("orch.db"));
        board.handle_key(key(KeyCode::Char('n'))).unwrap();
        type_text(&mut board, "Title");
        board.handle_key(key(KeyCode::Tab)).unwrap(); // Feature
        board.handle_key(key(KeyCode::Tab)).unwrap(); // Loop
        board.handle_key(key(KeyCode::Tab)).unwrap(); // Blocked by
        type_text(&mut board, "nope");
        board.handle_key(ctrl_s()).unwrap();
        assert!(board.tickets.is_empty());
        let BoardInputMode::NewTicket(form) = &board.input_mode else {
            panic!("form should stay open");
        };
        assert!(form.error.as_deref().unwrap().contains("nope"));
    }

    #[test]
    fn new_ticket_persists_feature_loop_and_briefing_to_db_and_file() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(repo.join(".loops/loops")).unwrap();
        fs::write(repo.join(".loops/loops/fast.toml"), "").unwrap();
        let mut board = BoardTuiState::new(repo.clone(), tmp.path().join("orch.db"));
        board.handle_key(key(KeyCode::Char('n'))).unwrap();
        type_text(&mut board, "Build it");
        board.handle_key(key(KeyCode::Tab)).unwrap();
        for _ in 0.."general".len() {
            board.handle_key(key(KeyCode::Backspace)).unwrap();
        }
        type_text(&mut board, "auth");
        board.handle_key(key(KeyCode::Tab)).unwrap();
        board.handle_key(key(KeyCode::Right)).unwrap(); // fast
        board.handle_key(key(KeyCode::Tab)).unwrap();
        board.handle_key(key(KeyCode::Tab)).unwrap(); // Briefing
        type_text(&mut board, "## Goal\nDo the thing");
        board.handle_key(ctrl_s()).unwrap();

        assert!(board.is_normal_mode());
        let t = board
            .tickets
            .iter()
            .find(|t| t.title == "Build it")
            .unwrap();
        assert_eq!(t.feature, "auth");
        assert!(t.id.starts_with("auth/"));
        assert_eq!(t.workflow.as_deref(), Some("fast"));
        assert!(t.briefing_md.contains("Do the thing"));
        let raw = fs::read_to_string(t.source_path.as_ref().unwrap()).unwrap();
        assert!(raw.contains("loop: fast"));
        assert!(raw.contains("Do the thing"));
        assert!(repo.join(".loops/tickets/auth").is_dir());
    }

    #[test]
    fn ctrl_g_in_briefing_requests_editor() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        let mut board = BoardTuiState::new(repo, tmp.path().join("orch.db"));
        board.handle_key(key(KeyCode::Char('n'))).unwrap();
        board.handle_key(key(KeyCode::BackTab)).unwrap(); // Briefing
        type_text(&mut board, "draft");
        board
            .handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL))
            .unwrap();
        let path = board.pending_editor.take().expect("editor requested");
        fs::write(&path, "from editor\n").unwrap();
        board.complete_editor(Ok(()));
        let BoardInputMode::NewTicket(form) = &board.input_mode else {
            panic!("form should stay open");
        };
        assert_eq!(form.briefing(), "from editor");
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
        board.handle_key(ctrl_s()).unwrap();

        assert_eq!(board.tickets.len(), 1);
        assert_eq!(board.tickets[0].title, "Fix auth");
        assert!(board.tickets[0].source_path.is_some());
        let store = OrchStore::open(&db_path).unwrap();
        let t = store.get_ticket(&board.tickets[0].id).unwrap().unwrap();
        assert_eq!(t.status, TicketStatus::Ready);
    }

    struct TwoRepos {
        _tmp: tempfile::TempDir,
        current: PathBuf,
        other: PathBuf,
        db: PathBuf,
    }

    /// Current repo `cur` and another repo `oth`, both known to the db, plus a
    /// legacy ticket (empty repo_root) and runs of each repo.
    fn two_repos() -> TwoRepos {
        let tmp = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(tmp.path()).unwrap();
        let current = base.join("cur");
        let other = base.join("oth");
        fs::create_dir_all(&current).unwrap();
        fs::create_dir_all(&other).unwrap();
        let db = base.join("orch.db");
        let store = OrchStore::open(&db).unwrap();
        let s = |p: &Path| p.to_string_lossy().to_string();
        for (id, root) in [
            ("general/cur1", s(&current)),
            ("general/oth1", s(&other)),
            ("general/legacy", String::new()),
        ] {
            let mut t = mk_ticket(id, TicketStatus::Ready, None, None);
            t.repo_root = root;
            store.create_ticket(&t).unwrap();
        }
        for (id, repo) in [("r-cur", &current), ("r-oth", &other)] {
            let mut rec = mk_loop(id, "PASS");
            rec.dir = s(&repo.join(".loops/runs").join(id));
            store.register_loop(&rec).unwrap();
        }
        let mut odd = mk_loop("r-odd", "PASS");
        odd.dir = "/nowhere/r-odd".to_string();
        store.register_loop(&odd).unwrap();
        TwoRepos {
            _tmp: tmp,
            current,
            other,
            db,
        }
    }

    fn tab_of(board: &BoardTuiState, label: &str) -> usize {
        board
            .projects
            .iter()
            .position(|p| p.label == label)
            .unwrap_or_else(|| panic!("no tab {label}"))
    }

    fn visible_ids(board: &BoardTuiState) -> Vec<String> {
        board
            .items
            .iter()
            .map(|i| match i {
                BoardItem::Ticket(t) => t.id.clone(),
                BoardItem::StandaloneRun(r) => r.run_id.clone(),
            })
            .collect()
    }

    #[test]
    fn each_project_tab_shows_only_its_tickets_and_runs_without_ticket_only_in_general() {
        let w = two_repos();
        let mut board = BoardTuiState::new(w.current.clone(), w.db.clone());
        let labels: Vec<&str> = board.projects.iter().map(|p| p.label.as_str()).collect();
        assert_eq!(labels, vec!["cur", "oth", "General"]);
        assert_eq!(visible_ids(&board), vec!["general/cur1"]);
        let text = render_text(&mut board);
        assert!(!text.contains("Runs without ticket"));

        board.select_project(tab_of(&board, "oth"));
        assert_eq!(visible_ids(&board), vec!["general/oth1"]);
        board.select_project(tab_of(&board, "General"));
        let mut ids = visible_ids(&board);
        assert_eq!(ids.remove(0), "general/legacy");
        ids.sort();
        assert_eq!(ids, vec!["r-cur", "r-odd", "r-oth"]);
        let text = render_text(&mut board);
        assert!(text.contains("Runs without ticket (3)"));
        assert_eq!(board.project_counts, vec![1, 1, 4]);
        // Header counters stay global.
        assert_eq!(board.header_counts().2, 3);
    }

    fn write_wf_state(repo: &Path, name: &str, body: &str) {
        let dir = repo.join(".loops/workflow-runs").join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("state.json"), body).unwrap();
    }

    #[test]
    fn workflow_step_runs_are_excluded_from_runs_without_ticket() {
        let w = two_repos();
        let body = serde_json::json!({
            "schema_version": 1, "pipeline_run_id": "p1", "workflow_name": "wf",
            "status": "RUNNING", "branch": "b", "base_commit": "a",
            "current_head_commit": "a", "current_step_index": 1, "started_at_ms": 1,
            "finished_at_ms": null,
            "steps": [{"step_index": 0, "step_id": "s0", "loop_name": "l",
                "loop_run_id": "r-cur", "status": "PASS", "committed_sha": null,
                "prompt_override": null, "reason": null}],
            "active_loop_run_id": "r-oth", "runner_pid": null
        });
        write_wf_state(&w.current, "p1", &body.to_string());
        let mut board = BoardTuiState::new(w.current.clone(), w.db.clone());
        board.select_project(tab_of(&board, "General"));
        let mut ids = visible_ids(&board);
        ids.remove(0);
        assert_eq!(ids, vec!["r-odd"]);
    }

    #[test]
    fn corrupted_workflow_state_does_not_break_refresh() {
        let w = two_repos();
        write_wf_state(&w.current, "bad", "{not json");
        let mut board = BoardTuiState::new(w.current.clone(), w.db.clone());
        board.refresh(false).unwrap();
        board.select_project(tab_of(&board, "General"));
        let mut ids = visible_ids(&board);
        ids.remove(0);
        ids.sort();
        assert_eq!(ids, vec!["r-cur", "r-odd", "r-oth"]);
    }

    #[test]
    fn tab_and_backtab_cycle_projects_and_reset_selection() {
        let w = two_repos();
        let mut board = BoardTuiState::new(w.current.clone(), w.db.clone());
        board.handle_key(key(KeyCode::Down)).unwrap();
        assert!(board.selected_row > 0);
        board.handle_key(key(KeyCode::Tab)).unwrap();
        assert_eq!(board.active_project, 1);
        assert_eq!(board.selected_row, 1); // first item, below the group header
        board.handle_key(key(KeyCode::Right)).unwrap();
        assert_eq!(board.projects[board.active_project].label, "General");
        board.handle_key(key(KeyCode::Tab)).unwrap();
        assert_eq!(board.active_project, 0);
        board.handle_key(key(KeyCode::BackTab)).unwrap();
        assert_eq!(board.projects[board.active_project].label, "General");
        board.handle_key(key(KeyCode::Left)).unwrap();
        assert_eq!(board.active_project, 1);
        let mut shift_tab = KeyEvent::from(KeyCode::Tab);
        shift_tab.modifiers = KeyModifiers::SHIFT;
        board.handle_key(shift_tab).unwrap();
        assert_eq!(board.active_project, 0);
    }

    #[test]
    fn active_project_is_preserved_by_key_across_refresh() {
        let w = two_repos();
        let mut board = BoardTuiState::new(w.current.clone(), w.db.clone());
        board.select_project(tab_of(&board, "oth"));
        // A new repo sorting before `oth` shifts the indices.
        let fresh = w.current.parent().unwrap().join("aaa");
        fs::create_dir_all(&fresh).unwrap();
        let mut t = mk_ticket("general/aaa1", TicketStatus::Ready, None, None);
        t.repo_root = fresh.to_string_lossy().to_string();
        OrchStore::open(&w.db).unwrap().create_ticket(&t).unwrap();
        board.refresh(false).unwrap();
        assert_eq!(board.projects[board.active_project].label, "oth");
        assert_eq!(visible_ids(&board), vec!["general/oth1"]);
    }

    #[test]
    fn standalone_runs_are_capped_at_ten_in_total_in_general() {
        let w = two_repos();
        let store = OrchStore::open(&w.db).unwrap();
        for i in 0..12 {
            let repo = if i % 2 == 0 { &w.other } else { &w.current };
            let mut rec = mk_loop(&format!("x-{i:02}"), "PASS");
            rec.dir = repo
                .join(format!(".loops/runs/x-{i:02}"))
                .to_string_lossy()
                .to_string();
            rec.created_at_ms = 1_000_000 + i;
            store.register_loop(&rec).unwrap();
        }
        let mut board = BoardTuiState::new(w.current.clone(), w.db.clone());
        board.select_project(tab_of(&board, "oth"));
        assert!(visible_ids(&board)
            .iter()
            .all(|id| id.starts_with("general/")));
        board.select_project(tab_of(&board, "General"));
        let runs: Vec<String> = visible_ids(&board)
            .into_iter()
            .filter(|id| !id.starts_with("general/"))
            .collect();
        assert_eq!(runs.len(), 10);
        // Newest first, mixing both repos.
        assert_eq!(runs[0], "x-11");
        assert!(runs.contains(&"x-10".to_string()));
        assert!(!runs.contains(&"x-01".to_string()));
    }

    #[test]
    fn run_linked_to_ticket_of_another_project_is_not_standalone() {
        let w = two_repos();
        let store = OrchStore::open(&w.db).unwrap();
        store
            .update_ticket(
                "general/cur1",
                &TicketPatch {
                    active_loop_run_id: Some(Some("r-oth".to_string())),
                    ..Default::default()
                },
                5,
            )
            .unwrap();
        let mut board = BoardTuiState::new(w.current.clone(), w.db.clone());
        board.select_project(tab_of(&board, "oth"));
        assert_eq!(visible_ids(&board), vec!["general/oth1"]);
        board.select_project(tab_of(&board, "General"));
        assert!(!visible_ids(&board).contains(&"r-oth".to_string()));
    }

    #[test]
    fn n_in_general_creates_db_only_and_in_repo_tab_writes_file_there() {
        let w = two_repos();
        let mut board = BoardTuiState::new(w.current.clone(), w.db.clone());
        let create = |board: &mut BoardTuiState, title: &str| {
            board.handle_key(key(KeyCode::Char('n'))).unwrap();
            for ch in title.chars() {
                board.handle_key(key(KeyCode::Char(ch))).unwrap();
            }
            board.handle_key(ctrl_s()).unwrap();
        };
        board.select_project(tab_of(&board, "General"));
        create(&mut board, "Orphan");
        let orphan = board.tickets.iter().find(|t| t.title == "Orphan").unwrap();
        assert_eq!(orphan.repo_root, "");
        assert!(orphan.source_path.is_none());
        assert!(visible_ids(&board).contains(&orphan.id));

        board.select_project(tab_of(&board, "oth"));
        create(&mut board, "Elsewhere");
        let t = board
            .tickets
            .iter()
            .find(|t| t.title == "Elsewhere")
            .unwrap();
        assert_eq!(t.repo_root, w.other.to_string_lossy());
        let src = PathBuf::from(t.source_path.as_ref().unwrap());
        assert!(src.starts_with(&w.other) && src.is_file());
        assert!(!w.current.join(".loops").exists());
    }

    #[test]
    fn ctrl_g_uses_ticket_repo_and_refuses_general_without_file() {
        let w = two_repos();
        let mut board = BoardTuiState::new(w.current.clone(), w.db.clone());
        board.select_project(tab_of(&board, "General"));
        board.reselect_ticket("general/legacy");
        board.handle_key(ctrl_g()).unwrap();
        assert_eq!(
            board.status_message.as_deref(),
            Some("no file for General tickets")
        );
        assert!(board.pending_editor.is_none());

        board.select_project(tab_of(&board, "oth"));
        board.reselect_ticket("general/oth1");
        board.handle_key(ctrl_g()).unwrap();
        let path = board.pending_editor.take().unwrap();
        assert!(path.starts_with(&w.other), "{path:?}");
        assert!(!w.current.join(".loops").exists());
    }

    fn ctrl_g() -> KeyEvent {
        KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL)
    }

    #[test]
    fn e_edit_modal_patches_db_and_file_preserving_unknown_keys_and_body() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let dir = repo.join(".loops/tickets/feat");
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("01-x.md");
        fs::write(
            &file,
            "---\nid: \"01\"\ntitle: Old\nstatus: ready\nblocked_by: []\nfiles: []\nowner: bob  # keep\nworkflow: fast\ngate_cmds: []\nrun_id:\n---\n## Goal\nold body\n\n## Extra\nkeep\n",
        )
        .unwrap();
        let db = tmp.path().join("orch.db");
        let mut board = BoardTuiState::new(repo.clone(), db.clone());
        board.handle_key(key(KeyCode::Char('r'))).unwrap();
        board.reselect_ticket("feat/01");
        board.handle_key(key(KeyCode::Char('e'))).unwrap();
        let BoardInputMode::NewTicket(form) = &board.input_mode else {
            panic!("edit form expected");
        };
        assert_eq!(form.editing_id(), Some("feat/01"));
        for _ in 0.."Old".len() {
            board.handle_key(key(KeyCode::Backspace)).unwrap();
        }
        type_text(&mut board, "New title");
        board.handle_key(key(KeyCode::Tab)).unwrap(); // Loop
        board.handle_key(key(KeyCode::Tab)).unwrap(); // Priority
        for _ in 0.."normal".len() {
            board.handle_key(key(KeyCode::Backspace)).unwrap();
        }
        type_text(&mut board, "high");
        board.handle_key(key(KeyCode::Tab)).unwrap(); // Blocked by
        board.handle_key(key(KeyCode::Tab)).unwrap(); // Files
        type_text(&mut board, "src/a.rs");
        board.handle_key(key(KeyCode::Tab)).unwrap(); // Gate cmds
        type_text(&mut board, "cargo test");
        board.handle_key(key(KeyCode::Tab)).unwrap(); // Briefing
        board.handle_key(ctrl_s()).unwrap();

        assert!(board.is_normal_mode());
        let t = OrchStore::open(&db)
            .unwrap()
            .get_ticket("feat/01")
            .unwrap()
            .unwrap();
        assert_eq!(t.title, "New title");
        assert_eq!(t.priority, "high");
        assert_eq!(t.files, vec!["src/a.rs"]);
        assert_eq!(t.gate_cmds, vec!["cargo test"]);
        let raw = fs::read_to_string(&file).unwrap();
        assert!(raw.contains("title: New title\n"), "{raw}");
        assert!(raw.contains("owner: bob  # keep\n"), "{raw}");
        assert!(raw.contains("files: [src/a.rs]\n"), "{raw}");
        assert!(raw.contains("gate_cmds: [cargo test]\n"), "{raw}");
        assert!(raw.contains("priority: high\n"), "{raw}");
        assert!(
            raw.ends_with("## Goal\nold body\n\n## Extra\nkeep\n"),
            "{raw}"
        );
        assert_eq!(t.id, "feat/01");
        assert!(file.is_file());
    }

    #[test]
    fn e_is_refused_while_the_ticket_loop_is_running() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        let mut board = BoardTuiState::new(repo, tmp.path().join("orch.db"));
        board.handle_key(key(KeyCode::Char('n'))).unwrap();
        type_text(&mut board, "Busy");
        board.handle_key(ctrl_s()).unwrap();
        let mut t = board.tickets[0].clone();
        t.active_loop_run_id = Some("run-1".to_string());
        board.tickets[0] = t.clone();
        board.items = vec![BoardItem::Ticket(Box::new(t))];
        board.loop_runs = vec![LoopRunRecord {
            run_id: "run-1".to_string(),
            dir: String::new(),
            workflow: "fast".to_string(),
            status: "RUNNING".to_string(),
            caller_terminal: None,
            caller_created_ms: None,
            engine_pid: None,
            engine_start_ticks: None,
            orch_run_id: None,
            notify_state: String::new(),
            created_at_ms: 0,
            updated_at_ms: 0,
        }];
        board.rebuild_rows();
        board.selected_row = board
            .rows
            .iter()
            .position(|r| matches!(r, BoardRow::Item(_)))
            .unwrap();
        board.handle_key(key(KeyCode::Char('e'))).unwrap();
        assert!(board.is_normal_mode());
        assert_eq!(
            board.status_message.as_deref(),
            Some("ticket is running; stop the loop first")
        );
    }

    #[test]
    fn l_and_x_are_read_only_outside_current_repo_but_s_works() {
        let w = two_repos();
        let mut board = BoardTuiState::new(w.current.clone(), w.db.clone());
        let msg = "read-only outside the current repository";
        for tab in ["oth", "General"] {
            board.select_project(tab_of(&board, tab));
            let id = if tab == "oth" {
                "general/oth1"
            } else {
                "general/legacy"
            };
            board.reselect_ticket(id);
            board.status_message = None;
            board.handle_key(key(KeyCode::Char('l'))).unwrap();
            assert_eq!(board.status_message.as_deref(), Some(msg), "l in {tab}");
        }
        // [x] on a standalone run of another repo (shown in General).
        board.select_project(tab_of(&board, "General"));
        let pos = board
            .rows
            .iter()
            .position(|r| matches!(r, BoardRow::Item(i) if matches!(&board.items[*i], BoardItem::StandaloneRun(r) if r.run_id == "r-oth")))
            .unwrap();
        board.selected_row = pos;
        board.status_message = None;
        board.handle_key(key(KeyCode::Char('x'))).unwrap();
        assert_eq!(board.status_message.as_deref(), Some(msg));

        // [s] works in another repo's tab.
        board.select_project(tab_of(&board, "oth"));
        board.reselect_ticket("general/oth1");
        board.handle_key(key(KeyCode::Char('s'))).unwrap();
        assert!(!board.is_normal_mode());
        board.handle_key(key(KeyCode::Up)).unwrap();
        board.handle_key(key(KeyCode::Enter)).unwrap();
        assert_eq!(db_status(&w.db, "general/oth1"), TicketStatus::Backlog);
    }

    #[test]
    fn r_syncs_the_repo_of_the_active_tab() {
        let w = two_repos();
        let dir = w.other.join(".loops/tickets/feat");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("01-x.md"),
            "---\nid: \"01\"\ntitle: Synced\nstatus: ready\nblocked_by: []\nfiles: []\n---\n## Goal\nx\n",
        )
        .unwrap();
        let mut board = BoardTuiState::new(w.current.clone(), w.db.clone());
        board.handle_key(key(KeyCode::Char('r'))).unwrap();
        assert!(!board.tickets.iter().any(|t| t.title == "Synced"));
        board.select_project(tab_of(&board, "oth"));
        board.handle_key(key(KeyCode::Char('r'))).unwrap();
        assert!(board.tickets.iter().any(|t| t.title == "Synced"));
    }

    #[test]
    fn tab_bar_renders_labels_counts_and_registers_hits() {
        let w = two_repos();
        let mut board = BoardTuiState::new(w.current.clone(), w.db.clone());
        let theme = Theme::default();
        let mut hit_map = HitMap::default();
        let mut terminal = Terminal::new(TestBackend::new(140, 20)).unwrap();
        terminal
            .draw(|f| board.render(f, f.area(), &theme, &mut hit_map))
            .unwrap();
        let buf = terminal.backend().buffer().clone();
        let row1: String = (0..140).map(|x| buf[(x, 1)].symbol()).collect();
        assert!(row1.contains("cur (1)"), "{row1}");
        assert!(row1.contains("oth (1)"));
        assert!(row1.contains("General (4)"));
        let x = row1.find("oth").unwrap() as u16;
        assert_eq!(hit_map.hit_test(x, 1), Some(&HitTarget::ProjectTab(1)));
    }

    fn line_text(line: &Line<'_>) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    fn header_texts(id: &str, title: &str, workflow: Option<&str>, width: usize) -> Vec<String> {
        let theme = Theme::default();
        ticket_header_lines(id, title, workflow, "normal", width, &theme)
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
        assert_eq!(h[1], "Loop: implement-gate-review");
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
        assert_eq!(h[1], "Loop: (default)");
    }

    #[test]
    fn ticket_header_counts_chars_not_bytes() {
        let h = header_texts("a/1", "ãéîõü ãéîõü ãéîõü", None, 12);
        assert!(h[0].chars().count() <= 12);
        assert!(h[0].ends_with('…'));
        assert!(h[0].starts_with("a/1 ãéîõü"));
    }

    #[test]
    fn ticket_header_line2_shows_priority_only_when_not_normal() {
        let theme = Theme::default();
        let l = |p: &str| line_text(&ticket_header_lines("a/1", "T", Some("wf"), p, 60, &theme)[1]);
        assert_eq!(l("normal"), "Loop: wf");
        assert_eq!(l("high"), "Loop: wf  Priority: high");
    }

    fn mk_state(status: &str, executed: &[&str], active: Option<&str>) -> RunState {
        let exec: Vec<serde_json::Value> = executed
            .iter()
            .map(|id| {
                serde_json::json!({"cycle":1,"stage_id":id,"role":"r","model":null,
                "started_at_ms":0,"finished_at_ms":1,"duration_ms":1,
                "usage":{},"verdict":null,"outcome":"ok"})
            })
            .collect();
        let v = serde_json::json!({"schema_version":1,"run_id":"r1","workflow":"wf",
            "status":status,"sandbox":"none","current_cycle":1,"max_cycles":3,
            "heartbeat_at_ms":0,"last_activity_at_ms":0,"started_at_ms":0,
            "executions":exec,
            "active_stage":active.map(|a| serde_json::json!({"stage_id":a,"role":"r","started_at_ms":0}))});
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn progress_box_shows_header_button_and_pending_stages_as_circles() {
        let theme = Theme::default();
        let st = mk_state("RUNNING", &["plan"], Some("implement"));
        let ids = progress_stage_ids(
            &st,
            Some(vec!["plan".into(), "implement".into(), "gate".into()]),
        );
        let text: Vec<String> = progress_box_lines(&st, &ids, 4, 60, &theme)
            .iter()
            .map(line_text)
            .collect();
        assert!(text[1].contains("[RUNNING] r1 cycle 1/3"), "{text:?}");
        assert!(text[1].contains("[o] Raw logs (4)"));
        assert!(
            text[2].contains("[✓ plan] ─▶ [● implement] ─▶ [○ gate]"),
            "{text:?}"
        );
        assert!(text.iter().all(|l| l.chars().count() == 60));
    }

    #[test]
    fn progress_box_wraps_stages_and_falls_back_to_executed_only() {
        let theme = Theme::default();
        let st = mk_state("PASS", &["plan", "implement"], None);
        assert_eq!(progress_stage_ids(&st, None), vec!["plan", "implement"]);
        let ids = progress_stage_ids(
            &st,
            Some(vec!["plan".into(), "implement".into(), "gate".into()]),
        );
        let text: Vec<String> = progress_box_lines(&st, &ids, 0, 24, &theme)
            .iter()
            .map(line_text)
            .collect();
        assert!(text.len() >= 5, "{text:?}");
    }

    #[test]
    fn dependency_chips_and_raw_logs_count_in_detail() {
        let mut dep_done = mk_ticket("ux/01", TicketStatus::Done, None, None);
        dep_done.title = "d".into();
        let dep_open = mk_ticket("ux/02", TicketStatus::Ready, None, None);
        let mut t = mk_ticket("ux/03", TicketStatus::Ready, None, Some("r1"));
        t.blocked_by = vec!["ux/01".into(), "ux/02".into()];
        let (tmp, mut board, _db) = board_with(t);
        let run_dir = tmp.path().join("runs/r1");
        fs::create_dir_all(run_dir.join("c1")).unwrap();
        fs::write(run_dir.join("a.log"), "x").unwrap();
        fs::write(run_dir.join("c1/review.md"), "x").unwrap();
        fs::write(run_dir.join("c1/other.txt"), "x").unwrap();
        with_extra(&mut board, vec![dep_done, dep_open]);
        board.loop_runs.push(LoopRunRecord {
            dir: run_dir.to_string_lossy().to_string(),
            ..mk_loop("r1", "running")
        });
        board
            .run_states
            .insert("r1".into(), mk_state("RUNNING", &["plan"], None));
        select_ticket(&mut board, "ux/03");
        let all = render_rows(&mut board, 100, 30).join("\n");
        assert!(all.contains("✓ ux/01"), "{all}");
        assert!(all.contains("◌ ux/02"), "{all}");
        assert!(all.contains("[o] Raw logs (2)"), "{all}");
        assert!(all.contains("cycle 1/3"));
    }

    fn run_text(board: &BoardTuiState, r: &LoopRunRecord) -> Vec<String> {
        board
            .run_detail_lines(r, 60, &Theme::default())
            .iter()
            .map(line_text)
            .collect()
    }

    #[test]
    fn run_detail_has_one_card_per_execution_with_formatted_duration() {
        let tmp = tempfile::tempdir().unwrap();
        let (_t, mut board, _db) = board_with(mk_ticket("A", TicketStatus::Ready, None, None));
        let mut r = mk_loop("r1", "RUNNING");
        r.dir = tmp.path().to_string_lossy().to_string();
        fs::write(tmp.path().join("input.md"), "\n# Goal here\nmore").unwrap();
        let mut st = mk_state("RUNNING", &["plan", "implement"], None);
        st.executions[0].duration_ms = 3100;
        st.executions[0].verdict = Some(Verdict::Pass);
        st.executions[1].duration_ms = 125_000;
        st.executions[1].error = Some("boom".into());
        board.run_states.insert("r1".into(), st);
        let text = run_text(&board, &r);
        assert!(text[0].starts_with("⟳ r1"), "{text:#?}");
        assert_eq!(text[1], "# Goal here");
        assert!(text.iter().any(|l| l == "STAGE EXECUTIONS"));
        let c1 = text
            .iter()
            .find(|l| l.starts_with("[plan] cycle 1"))
            .unwrap();
        assert!(c1.ends_with("PASS (3.1s)"), "{c1}");
        let c2 = text
            .iter()
            .position(|l| l.starts_with("[implement] cycle 1"))
            .unwrap();
        assert!(text[c2].ends_with("OK (2m05s)"), "{}", text[c2]);
        assert_eq!(text[c2 + 1], "boom");
    }

    #[test]
    fn run_detail_shows_report_md_or_chips() {
        let tmp = tempfile::tempdir().unwrap();
        let (_t, mut board, _db) = board_with(mk_ticket("A", TicketStatus::Ready, None, None));
        let mut r = mk_loop("r1", "PASS");
        r.dir = tmp.path().to_string_lossy().to_string();
        board
            .run_states
            .insert("r1".into(), mk_state("PASS", &["plan"], None));
        let text = run_text(&board, &r);
        assert!(text.iter().any(|l| l.starts_with("Loop: ")), "{text:#?}");
        assert!(text.iter().any(|l| l.starts_with("Status (cycle 1/3): ")));
        assert!(text.iter().any(|l| l.starts_with("Branch: ")));
        fs::write(tmp.path().join("report.md"), "hello report body").unwrap();
        let text = run_text(&board, &r);
        assert!(text.iter().any(|l| l == "Loop Report: r1"), "{text:#?}");
        assert!(text.iter().any(|l| l.contains("hello report body")));
        assert!(!text.iter().any(|l| l.starts_with("Branch: ")));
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

    #[test]
    fn status_icons_follow_the_proposal_table() {
        let th = Theme::default();
        let icons: Vec<(&str, _)> = [
            (TicketStatus::Running, "●", th.info),
            (TicketStatus::Ready, "○", th.accent),
            (TicketStatus::NeedsDecision, "!", th.warning),
            (TicketStatus::Failed, "✗", th.danger),
            (TicketStatus::Backlog, "◌", th.muted),
            (TicketStatus::Done, "✓", th.success),
            (TicketStatus::Merged, "✓", th.success),
            (TicketStatus::Cancelled, "–", th.muted),
        ]
        .iter()
        .map(|(s, i, c)| {
            assert_eq!(status_icon_and_color(*s, &th), (*i, *c), "{s:?}");
            (*i, *c)
        })
        .collect();
        assert_eq!(icons.len(), 8);
    }

    fn with_extra(board: &mut BoardTuiState, extra: Vec<TicketRecord>) {
        let root = board.tickets[0].repo_root.clone();
        for mut t in extra {
            t.repo_root = root.clone();
            board.tickets.push(t);
        }
        board.rebuild_rows();
    }

    #[test]
    fn badge_priority_and_right_alignment_at_120_cols() {
        let (_tmp, mut board, _db) = board_with(mk_ticket("01", TicketStatus::Done, None, None));
        let mut waiting = mk_ticket("02", TicketStatus::Ready, None, None);
        waiting.blocked_by = vec!["09".into()];
        waiting.last_verdict = Some("PASS".into());
        let mut verdict = mk_ticket("03", TicketStatus::Ready, None, None);
        verdict.last_verdict = Some("PASS".into());
        let dep_done = mk_ticket("04", TicketStatus::Ready, None, None);
        with_extra(&mut board, vec![waiting, verdict, dep_done]);
        let rows = render_rows(&mut board, 120, 24);
        let left_w = (0..120)
            .find(|x| rows[0].chars().nth(*x) == Some('┐'))
            .unwrap()
            + 1;
        let find = |id: &str| {
            rows.iter()
                .map(|r| r.chars().take(left_w).collect::<String>())
                .find(|r| r.contains(&format!(" {id} ")))
                .unwrap_or_else(|| panic!("{id} missing: {rows:#?}"))
        };
        let w = find("02");
        assert!(w.contains("[waiting: 09]"), "{w}");
        assert!(!w.contains("[PASS]"));
        let v = find("03");
        assert!(v.contains("[PASS]"));
        // Badge is flush against the right border of the pane.
        assert!(v.trim_end().ends_with("[PASS]│"), "{v}");
        assert!(find("04").contains("○"));
    }

    #[test]
    fn badge_drops_before_title_when_no_room() {
        let (_tmp, mut board, _db) = board_with(mk_ticket("01", TicketStatus::Ready, None, None));
        board.tickets[0].last_verdict = Some("ESCALATE".into());
        board.tickets[0].title = "A very long title that needs the whole row".into();
        board.rebuild_rows();
        let rows = render_rows(&mut board, 40, 12);
        let row = rows.iter().find(|r| r.contains(" 01 ")).unwrap();
        assert!(row.contains("[ESCALATE]") || row.contains('…') || row.contains("title"));
        let narrow = render_rows(&mut board, 20, 12);
        let row = narrow.iter().find(|r| r.contains("01")).unwrap();
        assert!(!row.contains("[ESCALATE]"), "{row}");
    }

    #[test]
    fn cycle_banner_shows_with_cycle_and_is_not_selectable() {
        let (_tmp, mut board, _db) = board_with(mk_ticket("A", TicketStatus::Ready, None, None));
        board.tickets[0].blocked_by = vec!["B".into()];
        let mut b = mk_ticket("B", TicketStatus::Ready, None, None);
        b.blocked_by = vec!["A".into()];
        with_extra(&mut board, vec![b]);
        let rows = render_rows(&mut board, 140, 24);
        assert!(
            rows.iter()
                .any(|r| r.contains("▲ DAG cycle detected: A → B → A")),
            "{rows:#?}"
        );
        assert!(board
            .rows
            .iter()
            .all(|r| !matches!(r, BoardRow::GroupHeader { label, .. } if label.contains("cycle"))));
        assert!(matches!(board.selected_item(), Some(BoardItem::Ticket(_))));

        board.tickets[0].blocked_by.clear();
        board.rebuild_rows();
        let rows = render_rows(&mut board, 140, 24);
        assert!(!rows.iter().any(|r| r.contains("DAG cycle")));
    }

    #[test]
    fn titles_have_clickable_actions_and_left_truncated_path() {
        let tmp0 = tempfile::tempdir().unwrap();
        let src = tmp0.path().join("x.md");
        let (_tmp, mut board, _db) =
            board_with(mk_ticket("01", TicketStatus::Ready, Some(&src), None));
        let root = board.tickets[0].repo_root.clone();
        board.tickets[0].source_path = Some(format!(
            "{root}/.loops/tickets/some/deeply/nested/dir/01-ticket.md"
        ));
        board.rebuild_rows();
        let theme = Theme::default();
        let mut hit_map = HitMap::default();
        let mut terminal = Terminal::new(TestBackend::new(100, 20)).unwrap();
        terminal
            .draw(|f| board.render(f, f.area(), &theme, &mut hit_map))
            .unwrap();
        let buf = terminal.backend().buffer().clone();
        let row0: String = (0..100).map(|x| buf[(x, 0)].symbol()).collect();
        assert!(row0.contains("[n] New [r] Sync"), "{row0}");
        let x = row0
            .chars()
            .collect::<Vec<_>>()
            .windows(8)
            .position(|w| w.iter().collect::<String>() == "[r] Sync")
            .unwrap() as u16;
        assert_eq!(
            hit_map.hit_test(x, 0),
            Some(&HitTarget::Action(ActionId::Board(BoardAction::Sync)))
        );
        assert!(row0.contains("01-ticket.md"), "{row0}");
        let narrow = board.source_path_title(50);
        assert!(narrow.trim().starts_with('…'), "{narrow}");
        assert!(narrow.trim().ends_with("01-ticket.md"));
    }

    #[test]
    fn renders_80x24_without_panic() {
        let (_tmp, mut board, _db) = board_with(mk_ticket("01", TicketStatus::Ready, None, None));
        board.tickets[0].blocked_by = vec!["01".into()];
        board.rebuild_rows();
        for (w, h) in [(80, 24), (20, 6), (10, 3), (1, 1)] {
            let _ = render_rows(&mut board, w, h);
        }
    }

    fn ids(actions: Vec<ActionId>) -> Vec<char> {
        actions
            .into_iter()
            .filter_map(|id| match id {
                ActionId::Board(a) => Some(a.key()),
                ActionId::Loops(_) | ActionId::Assistant(_) => None,
            })
            .collect()
    }

    #[test]
    fn board_actions_matrix() {
        let t = |run: Option<&str>| {
            BoardItem::Ticket(Box::new(mk_ticket("a/1", TicketStatus::Ready, None, run)))
        };
        let ctx = |cur, act| ActionCtx {
            in_current_repo: cur,
            loop_active: act,
        };
        assert_eq!(
            ids(board_actions(&t(None), &ctx(true, false))),
            ['s', 'e', 'l', 'a', 'D']
        );
        assert_eq!(
            ids(board_actions(&t(Some("r-1")), &ctx(true, true))),
            ['e', 'x', 'o', 'a', 'D']
        );
        assert_eq!(
            ids(board_actions(&t(Some("r-1")), &ctx(true, false))),
            ['s', 'e', 'l', 'o', 'a', 'D']
        );
        assert_eq!(
            ids(board_actions(&t(None), &ctx(false, false))),
            ['s', 'e', 'a', 'D']
        );
        let run = |st: &str| BoardItem::StandaloneRun(Box::new(mk_loop("r-9", st)));
        assert_eq!(
            ids(board_actions(&run("RUNNING"), &ctx(true, true))),
            ['o', 'x']
        );
        assert_eq!(ids(board_actions(&run("PASS"), &ctx(true, false))), ['o']);
        assert_eq!(
            ids(board_actions(&run("RUNNING"), &ctx(false, true))),
            ['o']
        );
    }

    fn delete_setup() -> (tempfile::TempDir, BoardTuiState, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let tdir = repo.join(".loops/tickets");
        fs::create_dir_all(&tdir).unwrap();
        let file = mk_file(&tdir, "d1.md", "ready");
        let outside = mk_file(tmp.path(), "keep.md", "ready");
        let db = tmp.path().join("orch.db");
        let store = OrchStore::open(&db).unwrap();
        let root = fs::canonicalize(&repo)
            .unwrap()
            .to_string_lossy()
            .to_string();
        let mut a = mk_ticket("f/d1", TicketStatus::Ready, Some(&file), None);
        a.repo_root = root.clone();
        let mut b = mk_ticket("f/d2", TicketStatus::Ready, Some(&outside), None);
        b.repo_root = root;
        b.blocked_by = vec!["f/d1".to_string()];
        store.create_ticket(&a).unwrap();
        store.create_ticket(&b).unwrap();
        let board = BoardTuiState::new(repo, db);
        (tmp, board, file, outside)
    }

    #[test]
    fn delete_confirm_removes_row_and_file_and_cancel_changes_nothing() {
        let (_t, mut board, file, _o) = delete_setup();
        let db = board.db_path.clone();
        select_ticket(&mut board, "f/d1");
        board.handle_key(key(KeyCode::Char('D'))).unwrap();
        assert_eq!(
            board.input_mode,
            BoardInputMode::ConfirmDelete {
                ticket_id: "f/d1".to_string(),
                dependents: 1
            }
        );
        assert!(render_text(&mut board).contains("1 tickets depend on it"));
        for k in [KeyCode::Esc, KeyCode::Char('N')] {
            board.handle_key(key(KeyCode::Char('D'))).unwrap();
            board.handle_key(key(k)).unwrap();
            assert!(board.is_normal_mode());
            assert!(file.exists());
            assert!(OrchStore::open(&db)
                .unwrap()
                .get_ticket("f/d1")
                .unwrap()
                .is_some());
        }
        board.handle_key(key(KeyCode::Char('D'))).unwrap();
        board.handle_key(key(KeyCode::Char('y'))).unwrap();
        assert!(!file.exists());
        assert!(OrchStore::open(&db)
            .unwrap()
            .get_ticket("f/d1")
            .unwrap()
            .is_none());
        assert!(OrchStore::open(&db)
            .unwrap()
            .get_ticket("f/d2")
            .unwrap()
            .is_some());
    }

    #[test]
    fn delete_keeps_file_outside_tickets_dir_and_is_refused_with_active_loop() {
        let (_t, mut board, _f, outside) = delete_setup();
        let db = board.db_path.clone();
        select_ticket(&mut board, "f/d2");
        board.handle_key(key(KeyCode::Char('D'))).unwrap();
        board.handle_key(key(KeyCode::Char('y'))).unwrap();
        assert!(outside.exists());
        assert!(OrchStore::open(&db)
            .unwrap()
            .get_ticket("f/d2")
            .unwrap()
            .is_none());

        let (_t2, mut b2, file, _o) = delete_setup();
        b2.loop_runs.push(mk_loop("r-1", "RUNNING"));
        let store = OrchStore::open(&b2.db_path).unwrap();
        store.link_ticket_loop("f/d1", "r-1", None, 5).unwrap();
        b2.tickets[0].active_loop_run_id = None;
        b2.refresh(false).unwrap();
        select_ticket(&mut b2, "f/d1");
        b2.loop_runs.push(mk_loop("r-1", "RUNNING"));
        b2.tickets.iter_mut().for_each(|t| {
            if t.id == "f/d1" {
                t.active_loop_run_id = Some("r-1".to_string());
            }
        });
        b2.rebuild_rows();
        b2.handle_key(key(KeyCode::Char('D'))).unwrap();
        assert!(b2.is_normal_mode());
        assert!(b2
            .status_message
            .as_deref()
            .unwrap()
            .contains("Loop running"));
        assert!(file.exists());
    }

    #[test]
    fn clicking_an_action_equals_its_key_and_bar_registers_hits() {
        let (_t, mut board, _f, _o) = delete_setup();
        select_ticket(&mut board, "f/d1");
        let theme = Theme::default();
        let mut hit_map = HitMap::default();
        let mut terminal = Terminal::new(TestBackend::new(140, 40)).unwrap();
        terminal
            .draw(|f| board.render(f, f.area(), &theme, &mut hit_map))
            .unwrap();
        let row = 40 - 2;
        let mut seen = Vec::new();
        for col in 0..140 {
            if let Some(HitTarget::Action(ActionId::Board(a))) = hit_map.hit_test(col, row) {
                if !seen.contains(a) {
                    seen.push(*a);
                }
            }
        }
        let keys: Vec<char> = seen.iter().map(|a| a.key()).collect();
        assert_eq!(keys, ['s', 'e', 'l', 'a', 'D']);
        // Same handler as the key.
        board.handle_action(BoardAction::Delete).unwrap();
        assert!(matches!(
            board.input_mode,
            BoardInputMode::ConfirmDelete { .. }
        ));
    }

    #[derive(Debug, Default)]
    struct RecordingSpawner {
        calls: std::sync::Mutex<Vec<(PathBuf, Vec<String>)>>,
        failures: std::sync::Mutex<Vec<String>>,
    }

    impl Spawner for RecordingSpawner {
        fn spawn(&self, cwd: &Path, args: &[String]) -> Result<()> {
            self.calls
                .lock()
                .unwrap()
                .push((cwd.to_path_buf(), args.to_vec()));
            Ok(())
        }

        fn drain_failures(&self) -> Vec<String> {
            std::mem::take(&mut *self.failures.lock().unwrap())
        }
    }

    #[test]
    fn launch_key_uses_worker_reviewer_default_and_surfaces_spawn_failures() {
        let (_t, mut board, _f, _o) = delete_setup();
        // Clear ticket workflow so [l] must fall back to "worker-reviewer".
        let store = OrchStore::open(&board.db_path).unwrap();
        store
            .update_ticket(
                "f/d1",
                &TicketPatch {
                    workflow: Some(None),
                    ..Default::default()
                },
                0,
            )
            .unwrap();
        board.refresh(false).unwrap();
        select_ticket(&mut board, "f/d1");

        let spawner = Arc::new(RecordingSpawner::default());
        board.spawner = spawner.clone();

        board
            .handle_key(KeyEvent::from(KeyCode::Char('l')))
            .unwrap();
        let calls = spawner.calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, board.repo_root);
        assert_eq!(
            calls[0].1,
            vec!["loop", "run", "worker-reviewer", "--ticket", "f/d1"]
        );
        assert_eq!(
            board.status_message.as_deref(),
            Some("Loop 'worker-reviewer' launched for f/d1")
        );

        // Simulated asynchronous child failure surfaces on poll_spawn_failures().
        spawner
            .failures
            .lock()
            .unwrap()
            .push("dirty tree detected".to_string());
        board.poll_spawn_failures();
        assert_eq!(
            board.status_message.as_deref(),
            Some("Loop launch failed: dirty tree detected")
        );
    }
}
