//! Pure UI state machine for the DRAKON TUI.
//!
//! Keeping state transitions here (free of terminal I/O) makes every
//! interaction, event transition, session switch, palette filter, and approval
//! flow directly unit-testable.

use std::{path::PathBuf, time::Instant};

use crate::{
    agent::{AgentEvent, AgentOutcome, TaskStatus, ToolStatus},
    config::ApprovalMode,
    llm::Message,
    security::{ApprovalPrompt, Decision},
};

/// Connection status displayed in the header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionStatus {
    Ready,
    Local,
    Streaming,
    MissingKey,
    Error(String),
}

impl ConnectionStatus {
    pub fn label(&self) -> &str {
        match self {
            ConnectionStatus::Ready => "connected",
            ConnectionStatus::Local => "local",
            ConnectionStatus::Streaming => "streaming",
            ConnectionStatus::MissingKey => "missing key",
            ConnectionStatus::Error(_) => "error",
        }
    }
}

/// Severity of inline system notices in the conversation panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeLevel {
    Info,
    Warning,
    Error,
}

/// A single entry in a session's conversation timeline.
#[derive(Debug, Clone)]
pub enum ChatItem {
    User {
        text: String,
    },
    Assistant {
        text: String,
        streaming: bool,
    },
    ToolCall {
        call_id: String,
        tool: String,
        args_summary: String,
        status: ToolStatus,
        output_preview: Option<String>,
        duration_ms: Option<u64>,
    },
    Notice {
        level: NoticeLevel,
        text: String,
    },
}

/// A conversation session, supporting multi-session navigation.
#[derive(Debug, Clone)]
pub struct Session {
    pub id: String,
    pub title: String,
    pub items: Vec<ChatItem>,
    pub history: Vec<Message>,
    pub steps: usize,
    pub tool_calls: usize,
    pub last_status: Option<TaskStatus>,
    pub scroll_offset: u16,
    pub auto_scroll: bool,
}

impl Session {
    pub fn new(index: usize) -> Self {
        Self {
            id: format!("session-{index}"),
            title: format!("Session {index}"),
            items: Vec::new(),
            history: Vec::new(),
            steps: 0,
            tool_calls: 0,
            last_status: None,
            scroll_offset: 0,
            auto_scroll: true,
        }
    }
}

/// A delegated sub-agent tracked in the Activity panel.
#[derive(Debug, Clone)]
pub struct DelegationEntry {
    pub id: String,
    pub role: String,
    pub task: String,
    pub status: DelegationStatus,
    pub summary: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DelegationStatus {
    Running,
    Completed,
    Failed,
}

/// A tool tracked in the Activity panel.
#[derive(Debug, Clone)]
pub struct ToolActivity {
    pub call_id: String,
    pub tool: String,
    pub status: ToolStatus,
    pub duration_ms: Option<u64>,
}

/// Live activity state shown in the right-hand Activity panel.
#[derive(Debug, Clone, Default)]
pub struct ActivityState {
    pub current_agent: String,
    pub is_running: bool,
    pub cancelling: bool,
    pub started_at: Option<Instant>,
    pub current_step: usize,
    pub delegations: Vec<DelegationEntry>,
    pub recent_tools: Vec<ToolActivity>,
    pub status_line: String,
}

impl ActivityState {
    pub fn new() -> Self {
        Self {
            current_agent: "main".to_string(),
            status_line: "idle".to_string(),
            ..Default::default()
        }
    }
}

/// Multiline text editor with cursor and prompt history.
#[derive(Debug, Clone)]
pub struct InputBuffer {
    pub lines: Vec<String>,
    pub cursor_row: usize,
    pub cursor_col: usize,
    pub history: Vec<String>,
    pub history_index: Option<usize>,
    draft_before_history: String,
}

impl Default for InputBuffer {
    fn default() -> Self {
        Self {
            lines: vec![String::new()],
            cursor_row: 0,
            cursor_col: 0,
            history: Vec::new(),
            history_index: None,
            draft_before_history: String::new(),
        }
    }
}

impl InputBuffer {
    pub fn text(&self) -> String {
        self.lines.join("\n")
    }

    pub fn is_empty(&self) -> bool {
        self.lines.len() == 1 && self.lines[0].is_empty()
    }

    pub fn set_text(&mut self, text: &str) {
        self.lines = if text.is_empty() {
            vec![String::new()]
        } else {
            text.split('\n').map(ToString::to_string).collect()
        };
        self.cursor_row = self.lines.len().saturating_sub(1);
        self.cursor_col = self.lines[self.cursor_row].chars().count();
    }

    pub fn clear(&mut self) {
        self.lines = vec![String::new()];
        self.cursor_row = 0;
        self.cursor_col = 0;
        self.history_index = None;
    }

    pub fn take_submitted(&mut self) -> String {
        let text = self.text();
        let trimmed = text.trim().to_string();
        if !trimmed.is_empty() && self.history.last() != Some(&trimmed) {
            self.history.push(trimmed.clone());
        }
        self.clear();
        trimmed
    }

    pub fn insert_char(&mut self, ch: char) {
        let byte_idx = char_to_byte_idx(&self.lines[self.cursor_row], self.cursor_col);
        self.lines[self.cursor_row].insert(byte_idx, ch);
        self.cursor_col += 1;
        self.history_index = None;
    }

    pub fn insert_newline(&mut self) {
        let byte_idx = char_to_byte_idx(&self.lines[self.cursor_row], self.cursor_col);
        let tail = self.lines[self.cursor_row].split_off(byte_idx);
        self.cursor_row += 1;
        self.lines.insert(self.cursor_row, tail);
        self.cursor_col = 0;
        self.history_index = None;
    }

    pub fn backspace(&mut self) {
        if self.cursor_col > 0 {
            let prev = char_to_byte_idx(&self.lines[self.cursor_row], self.cursor_col - 1);
            let curr = char_to_byte_idx(&self.lines[self.cursor_row], self.cursor_col);
            self.lines[self.cursor_row].replace_range(prev..curr, "");
            self.cursor_col -= 1;
        } else if self.cursor_row > 0 {
            let current_line = self.lines.remove(self.cursor_row);
            self.cursor_row -= 1;
            self.cursor_col = self.lines[self.cursor_row].chars().count();
            self.lines[self.cursor_row].push_str(&current_line);
        }
        self.history_index = None;
    }

    pub fn delete(&mut self) {
        let line_chars = self.lines[self.cursor_row].chars().count();
        if self.cursor_col < line_chars {
            let curr = char_to_byte_idx(&self.lines[self.cursor_row], self.cursor_col);
            let next = char_to_byte_idx(&self.lines[self.cursor_row], self.cursor_col + 1);
            self.lines[self.cursor_row].replace_range(curr..next, "");
        } else if self.cursor_row + 1 < self.lines.len() {
            let next_line = self.lines.remove(self.cursor_row + 1);
            self.lines[self.cursor_row].push_str(&next_line);
        }
    }

    pub fn move_left(&mut self) {
        if self.cursor_col > 0 {
            self.cursor_col -= 1;
        } else if self.cursor_row > 0 {
            self.cursor_row -= 1;
            self.cursor_col = self.lines[self.cursor_row].chars().count();
        }
    }

    pub fn move_right(&mut self) {
        let line_chars = self.lines[self.cursor_row].chars().count();
        if self.cursor_col < line_chars {
            self.cursor_col += 1;
        } else if self.cursor_row + 1 < self.lines.len() {
            self.cursor_row += 1;
            self.cursor_col = 0;
        }
    }

    pub fn move_up_or_history(&mut self) {
        if self.cursor_row > 0 {
            self.cursor_row -= 1;
            self.cursor_col = self
                .cursor_col
                .min(self.lines[self.cursor_row].chars().count());
            return;
        }
        if self.history.is_empty() {
            return;
        }
        match self.history_index {
            None => {
                self.draft_before_history = self.text();
                let idx = self.history.len() - 1;
                self.history_index = Some(idx);
                let text = self.history[idx].clone();
                self.set_text(&text);
            }
            Some(idx) if idx > 0 => {
                let next = idx - 1;
                self.history_index = Some(next);
                let text = self.history[next].clone();
                self.set_text(&text);
            }
            Some(_) => {}
        }
    }

    pub fn move_down_or_history(&mut self) {
        if self.cursor_row + 1 < self.lines.len() {
            self.cursor_row += 1;
            self.cursor_col = self
                .cursor_col
                .min(self.lines[self.cursor_row].chars().count());
            return;
        }
        if let Some(idx) = self.history_index {
            if idx + 1 < self.history.len() {
                let next = idx + 1;
                self.history_index = Some(next);
                let text = self.history[next].clone();
                self.set_text(&text);
            } else {
                self.history_index = None;
                let draft = self.draft_before_history.clone();
                self.set_text(&draft);
            }
        }
    }

    pub fn home(&mut self) {
        self.cursor_col = 0;
    }

    pub fn end(&mut self) {
        self.cursor_col = self.lines[self.cursor_row].chars().count();
    }

    /// Token immediately preceding the cursor (for Tab autocomplete).
    pub fn token_before_cursor(&self) -> (usize, String) {
        let line = &self.lines[self.cursor_row];
        let byte_end = char_to_byte_idx(line, self.cursor_col);
        let prefix = &line[..byte_end];
        let start_byte = prefix
            .rfind(char::is_whitespace)
            .map(|idx| idx + 1)
            .unwrap_or(0);
        let start_char = prefix[..start_byte].chars().count();
        (start_char, prefix[start_byte..].to_string())
    }

    /// Replace the token immediately before the cursor with `replacement`.
    pub fn replace_token_before_cursor(&mut self, replacement: &str) {
        let (start_char, _) = self.token_before_cursor();
        let line = &mut self.lines[self.cursor_row];
        let start_byte = char_to_byte_idx(line, start_char);
        let end_byte = char_to_byte_idx(line, self.cursor_col);
        line.replace_range(start_byte..end_byte, replacement);
        self.cursor_col = start_char + replacement.chars().count();
    }
}

fn char_to_byte_idx(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map(|(b, _)| b)
        .unwrap_or(s.len())
}

/// Built-in slash command definition for the command palette & autocomplete.
#[derive(Debug, Clone, Copy)]
pub struct SlashCommand {
    pub name: &'static str,
    pub description: &'static str,
}

pub const SLASH_COMMANDS: &[SlashCommand] = &[
    SlashCommand {
        name: "/help",
        description: "Show keyboard shortcuts and slash commands",
    },
    SlashCommand {
        name: "/new",
        description: "Start a new conversation session",
    },
    SlashCommand {
        name: "/sessions",
        description: "List sessions or switch with /sessions <n>",
    },
    SlashCommand {
        name: "/clear",
        description: "Clear the current conversation view",
    },
    SlashCommand {
        name: "/activity",
        description: "Toggle the Activity side panel",
    },
    SlashCommand {
        name: "/providers",
        description: "Show configured providers and credentials",
    },
    SlashCommand {
        name: "/model",
        description: "Select a model interactively or /model <provider/model>",
    },
    SlashCommand {
        name: "/memory",
        description: "Inspect recent memory or search: /memory [query]",
    },
    SlashCommand {
        name: "/cancel",
        description: "Cancel the currently running task",
    },
    SlashCommand {
        name: "/quit",
        description: "Exit DRAKON",
    },
];

/// Command palette popup state.
#[derive(Debug, Clone, Default)]
pub struct CommandPalette {
    pub open: bool,
    pub filter: String,
    pub selected: usize,
}

impl CommandPalette {
    pub fn filtered(&self) -> Vec<&'static SlashCommand> {
        let query = self.filter.trim().to_ascii_lowercase();
        SLASH_COMMANDS
            .iter()
            .filter(|cmd| {
                query.is_empty()
                    || cmd.name.contains(&query)
                    || cmd.description.to_ascii_lowercase().contains(&query)
            })
            .collect()
    }

    pub fn move_up(&mut self) {
        let count = self.filtered().len();
        if count == 0 {
            self.selected = 0;
        } else if self.selected == 0 {
            self.selected = count - 1;
        } else {
            self.selected -= 1;
        }
    }

    pub fn move_down(&mut self) {
        let count = self.filtered().len();
        if count == 0 {
            self.selected = 0;
        } else {
            self.selected = (self.selected + 1) % count;
        }
    }

    pub fn selected_command(&self) -> Option<&'static SlashCommand> {
        let items = self.filtered();
        items.get(self.selected).copied()
    }
}

/// Autocomplete popup state.
#[derive(Debug, Clone, Default)]
pub struct AutocompleteState {
    pub open: bool,
    pub candidates: Vec<String>,
    pub selected: usize,
}

impl AutocompleteState {
    pub fn close(&mut self) {
        self.open = false;
        self.candidates.clear();
        self.selected = 0;
    }
}

/// A selectable model entry shown in the `/model` selector modal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelEntry {
    pub provider: String,
    pub model_id: String,
    pub display_name: String,
    pub available: bool,
    pub status_label: String,
}

/// Interactive `/model` selector popup state.
#[derive(Debug, Clone, Default)]
pub struct ModelSelectorState {
    pub open: bool,
    pub entries: Vec<ModelEntry>,
    pub filter: String,
    pub selected: usize,
}

impl ModelSelectorState {
    pub fn open_with(
        &mut self,
        entries: Vec<ModelEntry>,
        active_provider: &str,
        active_model: &str,
    ) {
        self.selected = entries
            .iter()
            .position(|e| e.provider == active_provider && e.model_id == active_model)
            .unwrap_or(0);
        self.entries = entries;
        self.filter.clear();
        self.open = true;
    }

    pub fn close(&mut self) {
        self.open = false;
        self.filter.clear();
        self.selected = 0;
    }

    pub fn filtered(&self) -> Vec<&ModelEntry> {
        let query = self.filter.trim().to_ascii_lowercase();
        self.entries
            .iter()
            .filter(|e| {
                query.is_empty()
                    || e.provider.to_ascii_lowercase().contains(&query)
                    || e.model_id.to_ascii_lowercase().contains(&query)
                    || e.display_name.to_ascii_lowercase().contains(&query)
                    || e.status_label.to_ascii_lowercase().contains(&query)
            })
            .collect()
    }

    pub fn move_up(&mut self) {
        let count = self.filtered().len();
        if count == 0 {
            self.selected = 0;
        } else if self.selected == 0 {
            self.selected = count - 1;
        } else {
            self.selected -= 1;
        }
    }

    pub fn move_down(&mut self) {
        let count = self.filtered().len();
        if count == 0 {
            self.selected = 0;
        } else {
            self.selected = (self.selected + 1) % count;
        }
    }

    pub fn selected_entry(&self) -> Option<&ModelEntry> {
        self.filtered().get(self.selected).copied()
    }
}

/// Complete application state for the TUI.
pub struct AppState {
    pub provider: String,
    pub model: String,
    pub connection: ConnectionStatus,
    pub workspace: PathBuf,
    pub approval_mode: ApprovalMode,
    pub show_timestamps: bool,
    pub tool_output_lines: usize,

    pub sessions: Vec<Session>,
    pub active_session: usize,
    pub running_session: Option<usize>,
    pub next_session_num: usize,

    pub activity: ActivityState,
    pub show_activity: bool,

    pub input: InputBuffer,
    pub palette: CommandPalette,
    pub autocomplete: AutocompleteState,
    pub model_selector: ModelSelectorState,

    pub scroll_offset: u16,
    pub auto_scroll: bool,

    pub pending_approval: Option<ApprovalPrompt>,
    pub should_quit: bool,
}

impl AppState {
    pub fn new(
        provider: impl Into<String>,
        model: impl Into<String>,
        connection: ConnectionStatus,
        workspace: PathBuf,
        approval_mode: ApprovalMode,
    ) -> Self {
        Self {
            provider: provider.into(),
            model: model.into(),
            connection,
            workspace,
            approval_mode,
            show_timestamps: true,
            tool_output_lines: 12,
            sessions: vec![Session::new(1)],
            active_session: 0,
            running_session: None,
            next_session_num: 2,
            activity: ActivityState::new(),
            show_activity: true,
            input: InputBuffer::default(),
            palette: CommandPalette::default(),
            autocomplete: AutocompleteState::default(),
            model_selector: ModelSelectorState::default(),
            scroll_offset: 0,
            auto_scroll: true,
            pending_approval: None,
            should_quit: false,
        }
    }

    pub fn session(&self) -> &Session {
        &self.sessions[self.active_session]
    }

    pub fn session_mut(&mut self) -> &mut Session {
        &mut self.sessions[self.active_session]
    }

    fn save_active_scroll(&mut self) {
        let offset = self.scroll_offset;
        let auto = self.auto_scroll;
        let s = &mut self.sessions[self.active_session];
        s.scroll_offset = offset;
        s.auto_scroll = auto;
    }

    fn restore_active_scroll(&mut self) {
        let s = &self.sessions[self.active_session];
        self.scroll_offset = s.scroll_offset;
        self.auto_scroll = s.auto_scroll;
    }

    pub fn new_session(&mut self) -> usize {
        self.save_active_scroll();
        let num = self.next_session_num;
        self.next_session_num += 1;
        self.sessions.push(Session::new(num));
        self.active_session = self.sessions.len() - 1;
        self.restore_active_scroll();
        self.active_session
    }

    pub fn switch_session(&mut self, one_based: usize) -> bool {
        if one_based == 0 || one_based > self.sessions.len() {
            return false;
        }
        self.save_active_scroll();
        self.active_session = one_based - 1;
        self.restore_active_scroll();
        true
    }

    pub fn next_session(&mut self) {
        if self.sessions.len() > 1 {
            self.save_active_scroll();
            self.active_session = (self.active_session + 1) % self.sessions.len();
            self.restore_active_scroll();
        }
    }

    pub fn prev_session(&mut self) {
        if self.sessions.len() > 1 {
            self.save_active_scroll();
            self.active_session = if self.active_session == 0 {
                self.sessions.len() - 1
            } else {
                self.active_session - 1
            };
            self.restore_active_scroll();
        }
    }

    pub fn push_user_message(&mut self, text: impl Into<String>) {
        let text = text.into();
        let session = self.session_mut();
        if session.items.is_empty() && session.title.starts_with("Session ") {
            let short: String = text.chars().take(28).collect();
            session.title = if text.chars().count() > 28 {
                format!("{short}...")
            } else {
                short
            };
        }
        session.items.push(ChatItem::User { text });
        // Do NOT clear running_session here; it is set by start_task() and
        // must persist so apply_agent_event routes streaming output to the
        // correct session. It is cleared only when the outcome arrives or
        // a new prompt is submitted while idle.
    }

    pub fn push_notice(&mut self, level: NoticeLevel, text: impl Into<String>) {
        self.session_mut().items.push(ChatItem::Notice {
            level,
            text: text.into(),
        });
        if self.running_session == Some(self.active_session) {
            self.auto_scroll = true;
        }
        // Do NOT clear running_session here: command notices and agent-event
        // notices can arrive while a task is running in another session, and
        // clearing would reroute later streaming output to the wrong session.
        // running_session is cleared only when the task outcome arrives.
    }

    fn target_session_mut(&mut self) -> &mut Session {
        let idx = self
            .running_session
            .filter(|&i| i < self.sessions.len())
            .unwrap_or(self.active_session);
        &mut self.sessions[idx]
    }

    pub fn start_task(&mut self) {
        self.running_session = Some(self.active_session);
        self.activity.is_running = true;
        self.activity.cancelling = false;
        self.activity.current_agent = "main".to_string();
        self.activity.started_at = Some(Instant::now());
        self.activity.current_step = 0;
        self.activity.delegations.clear();
        self.activity.recent_tools.clear();
        self.activity.status_line = "thinking...".to_string();
        self.connection = ConnectionStatus::Streaming;
    }

    /// Apply a live [`AgentEvent`] to the UI state.
    pub fn apply_agent_event(&mut self, event: AgentEvent) {
        match event {
            AgentEvent::TaskStarted { .. } => {
                self.activity.is_running = true;
                self.activity.status_line = "running".to_string();
            }
            AgentEvent::AssistantText { delta } => {
                self.activity.status_line = "streaming response".to_string();
                let session = self.target_session_mut();
                match session.items.last_mut() {
                    Some(ChatItem::Assistant { text, streaming }) if *streaming => {
                        text.push_str(&delta);
                    }
                    _ => {
                        session.items.push(ChatItem::Assistant {
                            text: delta,
                            streaming: true,
                        });
                    }
                }
                if self.running_session == Some(self.active_session) {
                    self.auto_scroll = true;
                }
            }
            AgentEvent::TurnCompleted { step, .. } => {
                self.activity.current_step = step;
                let session = self.target_session_mut();
                session.steps = step;
                if let Some(ChatItem::Assistant { streaming, .. }) = session.items.last_mut() {
                    *streaming = false;
                }
            }
            AgentEvent::ToolStarted {
                call_id,
                tool,
                arguments,
                status,
            } => {
                let args_summary = summarize_args(&arguments);
                self.activity.status_line = format!("running {tool}");
                self.activity.recent_tools.push(ToolActivity {
                    call_id: call_id.clone(),
                    tool: tool.clone(),
                    status,
                    duration_ms: None,
                });
                if self.activity.recent_tools.len() > 16 {
                    self.activity.recent_tools.remove(0);
                }
                let session = self.target_session_mut();
                if let Some(ChatItem::Assistant { streaming, .. }) = session.items.last_mut() {
                    *streaming = false;
                }
                session.items.push(ChatItem::ToolCall {
                    call_id,
                    tool,
                    args_summary,
                    status,
                    output_preview: None,
                    duration_ms: None,
                });
                if self.running_session == Some(self.active_session) {
                    self.auto_scroll = true;
                }
            }
            AgentEvent::ToolCompleted {
                call_id,
                tool,
                status,
                output,
                duration_ms,
            } => {
                self.target_session_mut().tool_calls += 1;
                if let Some(entry) = self
                    .activity
                    .recent_tools
                    .iter_mut()
                    .rev()
                    .find(|t| t.call_id == call_id)
                {
                    entry.status = status;
                    entry.duration_ms = Some(duration_ms);
                }
                let preview = preview_output(&output.content, self.tool_output_lines);
                for item in self.target_session_mut().items.iter_mut().rev() {
                    if let ChatItem::ToolCall {
                        call_id: id,
                        status: st,
                        output_preview,
                        duration_ms: dur,
                        ..
                    } = item
                        && *id == call_id
                    {
                        *st = status;
                        *output_preview = preview;
                        *dur = Some(duration_ms);
                        break;
                    }
                }
                self.activity.status_line = format!("{tool} {}", status.as_str());
                self.auto_scroll = true;
            }
            AgentEvent::LoopDetected { description } => {
                self.push_notice(
                    NoticeLevel::Warning,
                    format!("Loop detected: {description}"),
                );
            }
            AgentEvent::ContextCompacted {
                before_tokens,
                after_tokens,
                ..
            } => {
                self.push_notice(
                    NoticeLevel::Info,
                    format!("Context compacted (~{before_tokens} -> ~{after_tokens} tokens)"),
                );
            }
            AgentEvent::SubAgentStarted { id, role, task } => {
                self.activity.current_agent = role.clone();
                self.activity.status_line = format!("delegated to {role}");
                self.activity.delegations.push(DelegationEntry {
                    id,
                    role,
                    task,
                    status: DelegationStatus::Running,
                    summary: None,
                });
            }
            AgentEvent::SubAgentCompleted {
                id,
                role,
                summary,
                ok,
            } => {
                self.activity.current_agent = "main".to_string();
                self.activity.status_line = format!("{role} finished");
                if let Some(entry) = self
                    .activity
                    .delegations
                    .iter_mut()
                    .rev()
                    .find(|d| d.id == id)
                {
                    entry.status = if ok {
                        DelegationStatus::Completed
                    } else {
                        DelegationStatus::Failed
                    };
                    entry.summary = Some(summary);
                }
            }
            AgentEvent::TaskFinished { reason } => {
                self.activity.is_running = false;
                self.activity.cancelling = false;
                self.activity.current_agent = "main".to_string();
                self.activity.status_line = reason;
            }
            AgentEvent::Error { message } => {
                self.connection = ConnectionStatus::Error(message.clone());
                self.push_notice(NoticeLevel::Error, message);
            }
            AgentEvent::ApprovalRequested { action, detail } => {
                self.activity.status_line = format!("awaiting approval: {action}");
                self.push_notice(NoticeLevel::Info, format!("Approval requested: {detail}"));
            }
            AgentEvent::Heartbeat { .. } => {}
        }
    }

    /// Finalize UI state when an `AgentOutcome` arrives.
    pub fn apply_outcome(
        &mut self,
        objective: &str,
        outcome: &AgentOutcome,
        idle_conn: ConnectionStatus,
    ) {
        self.activity.is_running = false;
        self.activity.cancelling = false;
        self.activity.current_agent = "main".to_string();
        self.activity.status_line = outcome.status.as_str().to_string();
        if !matches!(self.connection, ConnectionStatus::Error(_))
            || outcome.status == TaskStatus::Completed
        {
            self.connection = idle_conn;
        }

        let session = self.target_session_mut();
        if let Some(ChatItem::Assistant { streaming, .. }) = session.items.last_mut() {
            *streaming = false;
        }
        session.last_status = Some(outcome.status);
        session.steps = outcome.steps;

        if outcome.status == TaskStatus::Completed {
            if let Some(answer) = &outcome.answer {
                session.history.push(Message::user(objective));
                session.history.push(Message::assistant(answer));
            }
        } else {
            if let Some(answer) = &outcome.answer {
                let already_shown = session.items.iter().rev().any(|item| match item {
                    ChatItem::Assistant { text, .. } => text.contains(answer),
                    ChatItem::Notice { text, .. } => text.contains(answer),
                    _ => false,
                });
                if !already_shown {
                    let level = if outcome.status == TaskStatus::Cancelled {
                        NoticeLevel::Warning
                    } else {
                        NoticeLevel::Error
                    };
                    session.items.push(ChatItem::Notice {
                        level,
                        text: answer.clone(),
                    });
                }
            }
            if !matches!(self.connection, ConnectionStatus::Error(_))
                && outcome.status == TaskStatus::Failed
            {
                self.connection = ConnectionStatus::Error("task failed".to_string());
            }
        }
        if self.running_session == Some(self.active_session) {
            self.auto_scroll = true;
        }
        self.running_session = None;
    }

    /// Resolve a pending approval dialog with allow/deny.
    pub fn resolve_approval(&mut self, allow: bool) -> bool {
        let Some(prompt) = self.pending_approval.take() else {
            return false;
        };
        let decision = if allow {
            Decision::Allow
        } else {
            Decision::deny(format!("`{}` denied by user", prompt.request.action))
        };
        let _ = prompt.reply.send(decision);
        self.activity.status_line = if allow {
            "approved".to_string()
        } else {
            "denied".to_string()
        };
        true
    }

    pub fn scroll_up(&mut self, lines: u16) {
        self.auto_scroll = false;
        self.scroll_offset = self.scroll_offset.saturating_sub(lines);
    }

    pub fn scroll_down(&mut self, lines: u16, max_scroll: u16) {
        self.scroll_offset = self.scroll_offset.saturating_add(lines).min(max_scroll);
        if self.scroll_offset >= max_scroll {
            self.auto_scroll = true;
        }
    }
}

fn summarize_args(args: &serde_json::Value) -> String {
    match args {
        serde_json::Value::Object(map) => {
            let parts: Vec<String> = map
                .iter()
                .take(3)
                .map(|(k, v)| {
                    let val = match v {
                        serde_json::Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    let short: String = val.chars().take(36).collect();
                    if val.chars().count() > 36 {
                        format!("{k}={short}...")
                    } else {
                        format!("{k}={short}")
                    }
                })
                .collect();
            parts.join(", ")
        }
        other => other.to_string(),
    }
}

fn preview_output(content: &str, max_lines: usize) -> Option<String> {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return None;
    }
    let limit = max_lines.max(1);
    let lines: Vec<&str> = trimmed.lines().collect();
    if lines.len() <= limit {
        Some(trimmed.to_string())
    } else {
        let mut out = lines[..limit].join("\n");
        out.push_str(&format!("\n... ({} more lines)", lines.len() - limit));
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::output::ToolOutput;

    #[test]
    fn input_buffer_multiline_and_history() {
        let mut buf = InputBuffer::default();
        buf.insert_char('h');
        buf.insert_char('i');
        buf.insert_newline();
        buf.insert_char('!');
        assert_eq!(buf.text(), "hi\n!");
        assert_eq!(buf.lines.len(), 2);

        let submitted = buf.take_submitted();
        assert_eq!(submitted, "hi\n!");
        assert!(buf.is_empty());

        buf.move_up_or_history();
        assert_eq!(buf.text(), "hi\n!");
    }

    #[test]
    fn agent_events_update_stream_tools_and_delegations() {
        let mut state = AppState::new(
            "ollama",
            "qwen2.5-coder:7b",
            ConnectionStatus::Local,
            PathBuf::from("/tmp/ws"),
            ApprovalMode::OnRequest,
        );
        state.push_user_message("Inspect main.rs");
        state.start_task();

        state.apply_agent_event(AgentEvent::AssistantText {
            delta: "Let me ".into(),
        });
        state.apply_agent_event(AgentEvent::AssistantText {
            delta: "check.".into(),
        });
        state.apply_agent_event(AgentEvent::SubAgentStarted {
            id: "sub-1".into(),
            role: "explorer".into(),
            task: "Find main".into(),
        });
        assert_eq!(state.activity.current_agent, "explorer");
        assert_eq!(state.activity.delegations.len(), 1);
        assert_eq!(
            state.activity.delegations[0].status,
            DelegationStatus::Running
        );

        state.apply_agent_event(AgentEvent::ToolStarted {
            call_id: "c1".into(),
            tool: "read_file".into(),
            arguments: serde_json::json!({"path": "src/main.rs"}),
            status: ToolStatus::Running,
        });
        state.apply_agent_event(AgentEvent::ToolCompleted {
            call_id: "c1".into(),
            tool: "read_file".into(),
            status: ToolStatus::Completed,
            output: ToolOutput::text("fn main() {}"),
            duration_ms: 12,
        });
        state.apply_agent_event(AgentEvent::SubAgentCompleted {
            id: "sub-1".into(),
            role: "explorer".into(),
            summary: "found".into(),
            ok: true,
        });

        assert_eq!(state.activity.current_agent, "main");
        assert_eq!(
            state.activity.delegations[0].status,
            DelegationStatus::Completed
        );
        assert_eq!(state.session().tool_calls, 1);
    }

    #[test]
    fn session_navigation_creates_and_switches_sessions() {
        let mut state = AppState::new(
            "openai",
            "gpt-4o",
            ConnectionStatus::Ready,
            PathBuf::from("/tmp/ws"),
            ApprovalMode::OnRequest,
        );
        assert_eq!(state.sessions.len(), 1);
        state.new_session();
        assert_eq!(state.sessions.len(), 2);
        assert_eq!(state.active_session, 1);
        state.prev_session();
        assert_eq!(state.active_session, 0);
        assert!(state.switch_session(2));
        assert_eq!(state.active_session, 1);
        assert!(!state.switch_session(99));
    }

    #[test]
    fn command_palette_filters_and_selects() {
        let mut palette = CommandPalette {
            open: true,
            filter: "mod".to_string(),
            selected: 0,
        };
        let filtered = palette.filtered();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].name, "/model");

        palette.filter.clear();
        palette.move_up();
        assert_eq!(palette.selected, SLASH_COMMANDS.len() - 1);
    }

    #[tokio::test]
    async fn approval_dialog_sends_decision_over_oneshot() {
        let mut state = AppState::new(
            "openai",
            "gpt-4o",
            ConnectionStatus::Ready,
            PathBuf::from("/tmp/ws"),
            ApprovalMode::OnRequest,
        );
        let (tx, rx) = tokio::sync::oneshot::channel();
        state.pending_approval = Some(ApprovalPrompt {
            request: crate::security::ApprovalRequest::new(
                crate::security::Capability::Shell,
                crate::security::RiskLevel::High,
                "run shell command",
                "cargo test",
            ),
            reply: tx,
        });

        assert!(state.resolve_approval(true));
        assert!(state.pending_approval.is_none());
        assert_eq!(rx.await.expect("decision"), Decision::Allow);
    }
}
