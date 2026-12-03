//! Cross-CLI Agent Team domain model, faithfully ported from DeepSeek Harness
//! `@deepseek-ai/dsh-agent-team` (MIT; github.com/deepseek-ai/deepseek-harness):
//! - Shared task board with DAG dependency validation (`blockedBy`)
//! - Compare-and-set (`expectedRevision`) optimistic concurrency control
//! - Explicit Lead / Owner authorization for `claim`, `release`, `edit`,
//!   `set_dependencies`, `complete`, `reopen`, `reassign`, and `delete`
//! - Advisory workspace-relative `writeScopes` with overlap warnings across
//!   concurrent `in_progress` tasks
//! - Native projection of DeepSeek Harness `team/task` JSONL session events
//! - Cross-CLI inter-member message board (`messages`)
//!
//! Stored per root session in `<data_dir>/teams/<root_id>.json`.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::Paths;

/// Default maximum non-deleted tasks retained by one Team (matching `dsh-agent-team`).
pub const DEFAULT_MAX_TASKS: usize = 256;

/// Model-facing collaboration policy (ported from `@deepseek-ai/dsh-tool-agent-team`
/// and adapted for Crew's cross-CLI `crew subagent` + `crew team` commands).
pub const TEAM_POLICY: &str = "\
Agent Teams is available in this session.

The Team Lead and all teammates share the same working directory and filesystem. \
Edits are immediately visible to every member. Split write work into disjoint scopes, \
record expected write scopes on shared tasks, and use task dependencies when work must be ordered. \
Write-scope overlap is advisory, not a lock.

Use `crew subagent` to spawn cross-CLI teammates (claude, codex, agy, or custom models), \
`crew list` / `crew result` / `crew wait` to inspect and wait for teammates, and `crew team` \
to manage the shared task board and peer messages:
- `crew team create --subject <title> --description <details> [--blocked-by id1,id2] [--write-scopes path1,path2]`
- `crew team list [--status pending|in_progress|completed] [--owner <name>] [--unowned] [--ready]`
- `crew team get <task-id>`
- `crew team update <task-id> --revision <rev> --action <claim|release|edit|set_dependencies|complete|reopen|reassign|delete> [...]`
- `crew team msg --to <member|all> <message>` / `crew team inbox`

The Lead can reassign tasks to itself or any member; other agents claim ready tasks themselves. \
Shared-task workflow is list, get, claim with the current revision, perform the work, then complete. \
Task readiness never starts an owner. The Lead must wait for required teammates before giving the final answer.";

/// Typed error matching `@deepseek-ai/dsh-agent-team`'s `TeamError`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TeamError {
    pub code: &'static str,
    pub message: String,
}

impl TeamError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self { code, message: message.into() }
    }
}

impl fmt::Display for TeamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for TeamError {}

/// Durable task lifecycle (matching `dsh-agent-team` `TeamTaskStatus`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TeamTaskStatus {
    #[default]
    #[serde(alias = "todo")]
    Pending,
    InProgress,
    #[serde(alias = "done")]
    Completed,
    Deleted,
}

impl TeamTaskStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::InProgress => "in_progress",
            Self::Completed => "completed",
            Self::Deleted => "deleted",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "pending" | "todo" => Some(Self::Pending),
            "in_progress" | "in-progress" | "running" => Some(Self::InProgress),
            "completed" | "done" => Some(Self::Completed),
            "deleted" => Some(Self::Deleted),
            _ => None,
        }
    }
}

/// Whole durable task snapshot; every mutation increments `revision`.
/// Uses the exact camelCase JSON layout of `@deepseek-ai/dsh-agent-team`'s `TeamTaskSnapshot`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TeamTaskSnapshot {
    pub id: String,
    #[serde(default = "default_revision")]
    pub revision: u64,
    #[serde(alias = "title")]
    pub subject: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub status: TeamTaskStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "owner")]
    pub owner_name: Option<String>,
    #[serde(default)]
    pub blocked_by: Vec<String>,
    #[serde(default)]
    pub write_scopes: Vec<String>,
}

fn default_revision() -> u64 {
    1
}

fn default_next_task_number() -> u64 {
    1
}

/// Runtime-enriched task view returned to tools and UI (matching `dsh-agent-team` `TeamTaskView`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TeamTaskView {
    pub id: String,
    pub revision: u64,
    pub subject: String,
    pub description: String,
    pub status: TeamTaskStatus,
    pub blocked_by: Vec<String>,
    pub write_scopes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_name: Option<String>,
    pub ready: bool,
    pub write_scope_warnings: Vec<String>,
}

impl TeamTaskView {
    /// Human-readable owner label (`ownerName` falling back to `ownerId`).
    pub fn owner_display(&self) -> Option<&str> {
        self.owner_name
            .as_deref()
            .filter(|s| !s.is_empty())
            .or_else(|| self.owner_id.as_deref().filter(|s| !s.is_empty()))
    }
}

/// Supported compare-and-set task mutation actions (matching `dsh-agent-team` `TeamTaskAction`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TeamTaskAction {
    Claim,
    Release,
    Edit,
    SetDependencies,
    Complete,
    Reopen,
    Reassign,
    Delete,
}

impl TeamTaskAction {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "claim" => Some(Self::Claim),
            "release" => Some(Self::Release),
            "edit" => Some(Self::Edit),
            "set_dependencies" | "set-dependencies" | "deps" => Some(Self::SetDependencies),
            "complete" | "done" => Some(Self::Complete),
            "reopen" => Some(Self::Reopen),
            "reassign" | "assign" => Some(Self::Reassign),
            "delete" | "remove" => Some(Self::Delete),
            _ => None,
        }
    }
}

/// Identity and role of the Team member issuing a task command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TeamCaller {
    pub id: String,
    pub name: String,
    pub is_lead: bool,
}

impl TeamCaller {
    pub fn lead(root_id: impl Into<String>) -> Self {
        Self { id: root_id.into(), name: "lead".into(), is_lead: true }
    }

    pub fn member(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self { id: id.into(), name: name.into(), is_lead: false }
    }
}

/// Input for creating one shared task (`CreateTeamTaskRequest`).
#[derive(Clone, Debug, Default)]
pub struct CreateTaskRequest {
    pub subject: String,
    pub description: String,
    pub blocked_by: Vec<String>,
    pub write_scopes: Vec<String>,
}

/// Compare-and-set mutation of one shared task (`UpdateTeamTaskRequest`).
#[derive(Clone, Debug)]
pub struct UpdateTaskRequest {
    pub task_id: String,
    pub expected_revision: u64,
    pub action: TeamTaskAction,
    pub subject: Option<String>,
    pub description: Option<String>,
    pub blocked_by: Option<Vec<String>>,
    pub write_scopes: Option<Vec<String>>,
    pub owner_id: Option<String>,
    pub owner_name: Option<String>,
}

/// Optional filters for listing shared tasks (matching `dsh-tool-agent-team` `team_task_list`).
#[derive(Clone, Debug, Default)]
pub struct TaskListFilter {
    pub status: Option<TeamTaskStatus>,
    pub owner: Option<String>,
    pub unowned: Option<bool>,
    pub ready: Option<bool>,
}

/// One peer message on the cross-CLI team message board.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TeamMessage {
    pub id: String,
    pub from: String,
    pub to: String,
    pub body: String,
    pub time: i64,
}

/// One persisted cross-CLI team member so the roster survives Crew restarts
/// and members can be cold-resumed with their saved CLI conversation ID.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TeamMember {
    pub id: String,
    pub name: String,
    pub cli: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub effort: String,
    #[serde(default)]
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default)]
    pub created_at: i64,
}

/// Persisted Team state per root session (`<data_dir>/teams/<root_id>.json`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TeamState {
    #[serde(default)]
    pub members: Vec<TeamMember>,
    #[serde(default)]
    pub tasks: Vec<TeamTaskSnapshot>,
    #[serde(default = "default_next_task_number")]
    pub next_task_number: u64,
    #[serde(default)]
    pub messages: Vec<TeamMessage>,
}

impl Default for TeamState {
    fn default() -> Self {
        Self { members: Vec::new(), tasks: Vec::new(), next_task_number: 1, messages: Vec::new() }
    }
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

fn safe_id(root_id: &str) -> String {
    root_id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect()
}

pub fn team_file(paths: &Paths, root_id: &str) -> PathBuf {
    paths.data_dir.join("teams").join(format!("{}.json", safe_id(root_id)))
}

// ---------- validation (ported from dsh-agent-team/src/validation.ts) ----------

/// Normalize one required human-authored string.
pub fn required_text(value: &str, field: &str, max_len: usize) -> Result<String, TeamError> {
    let text = value.trim();
    if text.is_empty() {
        return Err(TeamError::new("TEAM_INVALID_ARGUMENT", format!("{field} must be non-empty")));
    }
    if text.chars().count() > max_len {
        return Err(TeamError::new(
            "TEAM_INVALID_ARGUMENT",
            format!("{field} exceeds {max_len} characters"),
        ));
    }
    Ok(text.to_string())
}

/// Normalize one workspace-relative path prefix without treating it as a lock.
pub fn normalize_write_scope(value: &str) -> Result<String, TeamError> {
    let mut normalized = value.replace('\\', "/");
    if let Some(rest) = normalized.strip_prefix("./") {
        normalized = rest.to_string();
    }
    while normalized.ends_with('/') {
        normalized.pop();
    }
    let has_drive = normalized.len() >= 2
        && normalized.as_bytes()[0].is_ascii_alphabetic()
        && normalized.as_bytes()[1] == b':';
    if normalized.is_empty()
        || normalized.starts_with('/')
        || has_drive
        || normalized
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return Err(TeamError::new(
            "TEAM_INVALID_WRITE_SCOPE",
            format!("invalid workspace-relative write scope {value:?}"),
        ));
    }
    Ok(normalized)
}

fn normalize_write_scopes(values: &[String]) -> Result<Vec<String>, TeamError> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for v in values {
        let norm = normalize_write_scope(v)?;
        if seen.insert(norm.clone()) {
            out.push(norm);
        }
    }
    Ok(out)
}

// ---------- task graph (ported from dsh-agent-team/src/task-graph.ts) ----------

/// Validate the complete active task graph after replacing one candidate snapshot.
pub fn assert_task_graph_candidate(
    current: &[TeamTaskSnapshot],
    candidate: &TeamTaskSnapshot,
) -> Result<(), TeamError> {
    let mut tasks: HashMap<&str, &TeamTaskSnapshot> =
        current.iter().map(|t| (t.id.as_str(), t)).collect();
    tasks.insert(candidate.id.as_str(), candidate);

    for task in tasks.values() {
        if task.status == TeamTaskStatus::Deleted {
            continue;
        }
        let mut seen = HashSet::new();
        for blocker_id in &task.blocked_by {
            if blocker_id == &task.id {
                return Err(TeamError::new(
                    "TEAM_TASK_DEPENDENCY_CYCLE",
                    format!("team task {:?} cannot block itself", task.id),
                ));
            }
            if !seen.insert(blocker_id.as_str()) {
                return Err(TeamError::new(
                    "TEAM_INVALID_ARGUMENT",
                    format!("team task {:?} repeats blocker {:?}", task.id, blocker_id),
                ));
            }
            match tasks.get(blocker_id.as_str()) {
                Some(b) if b.status != TeamTaskStatus::Deleted => {}
                _ => {
                    return Err(TeamError::new(
                        "TEAM_TASK_NOT_FOUND",
                        format!("blocker task {:?} for {:?} is missing or deleted", blocker_id, task.id),
                    ));
                }
            }
        }
    }

    let mut visiting = HashSet::new();
    let mut visited = HashSet::new();
    fn visit<'a>(
        id: &'a str,
        tasks: &HashMap<&'a str, &'a TeamTaskSnapshot>,
        visiting: &mut HashSet<&'a str>,
        visited: &mut HashSet<&'a str>,
    ) -> Result<(), TeamError> {
        if visiting.contains(id) {
            return Err(TeamError::new(
                "TEAM_TASK_DEPENDENCY_CYCLE",
                format!("task dependency cycle includes {id:?}"),
            ));
        }
        if visited.contains(id) {
            return Ok(());
        }
        let Some(task) = tasks.get(id) else { return Ok(()) };
        if task.status == TeamTaskStatus::Deleted {
            return Ok(());
        }
        visiting.insert(id);
        for blocker_id in &task.blocked_by {
            visit(blocker_id.as_str(), tasks, visiting, visited)?;
        }
        visiting.remove(id);
        visited.insert(id);
        Ok(())
    }

    for id in tasks.keys() {
        visit(id, &tasks, &mut visiting, &mut visited)?;
    }
    Ok(())
}

// ---------- task view (ported from dsh-agent-team/src/task-view.ts) ----------

/// Whether two normalized file or directory prefixes overlap on path components.
pub fn scopes_overlap(left: &str, right: &str) -> bool {
    left == right
        || left.strip_prefix(right).is_some_and(|r| r.starts_with('/'))
        || right.strip_prefix(left).is_some_and(|r| r.starts_with('/'))
}

/// Whether every current blocker of one task completed.
pub fn task_ready(tasks: &[TeamTaskSnapshot], task: &TeamTaskSnapshot) -> bool {
    task.blocked_by.iter().all(|id| {
        tasks
            .iter()
            .find(|c| c.id == *id)
            .is_some_and(|c| c.status == TeamTaskStatus::Completed)
    })
}

/// Derive one task view with saved owner identity, readiness, and advisory write overlaps.
pub fn project_task_view(tasks: &[TeamTaskSnapshot], task: &TeamTaskSnapshot) -> TeamTaskView {
    let mut warnings = Vec::new();
    let mut seen_warn = HashSet::new();
    for other in tasks {
        if other.id == task.id || other.status != TeamTaskStatus::InProgress {
            continue;
        }
        let overlaps = task
            .write_scopes
            .iter()
            .any(|l| other.write_scopes.iter().any(|r| scopes_overlap(l, r)));
        if overlaps {
            let msg = format!("write scopes overlap with {}", other.id);
            if seen_warn.insert(msg.clone()) {
                warnings.push(msg);
            }
        }
    }
    TeamTaskView {
        id: task.id.clone(),
        revision: task.revision,
        subject: task.subject.clone(),
        description: task.description.clone(),
        status: task.status,
        blocked_by: task.blocked_by.clone(),
        write_scopes: task.write_scopes.clone(),
        owner_id: task.owner_id.clone(),
        owner_name: task.owner_name.clone(),
        ready: task.status == TeamTaskStatus::Pending && task_ready(tasks, task),
        write_scope_warnings: warnings,
    }
}

// ---------- persistence ----------

fn bump_next_number(state: &mut TeamState) {
    let mut max_n = state.next_task_number.saturating_sub(1);
    for t in &state.tasks {
        if let Some(n) = t
            .id
            .strip_prefix("task-")
            .or_else(|| t.id.strip_prefix('T'))
            .and_then(|s| s.parse::<u64>().ok())
        {
            max_n = max_n.max(n);
        }
    }
    state.next_task_number = max_n.saturating_add(1).max(1);
}

pub fn load(paths: &Paths, root_id: &str) -> TeamState {
    if root_id.is_empty() {
        return TeamState::default();
    }
    let Ok(text) = std::fs::read_to_string(team_file(paths, root_id)) else {
        return TeamState::default();
    };
    let mut state: TeamState =
        serde_json::from_str(text.trim_start_matches('\u{feff}')).unwrap_or_default();
    bump_next_number(&mut state);
    state
}

pub fn save(paths: &Paths, root_id: &str, state: &TeamState) -> Result<(), TeamError> {
    if root_id.is_empty() {
        return Ok(());
    }
    let dir = paths.data_dir.join("teams");
    std::fs::create_dir_all(&dir)
        .map_err(|e| TeamError::new("TEAM_IO_ERROR", e.to_string()))?;
    let path = team_file(paths, root_id);
    let tmp = path.with_extension("json.tmp");
    let json = serde_json::to_string_pretty(state)
        .map_err(|e| TeamError::new("TEAM_IO_ERROR", e.to_string()))?;
    std::fs::write(&tmp, json).map_err(|e| TeamError::new("TEAM_IO_ERROR", e.to_string()))?;
    std::fs::rename(&tmp, &path).map_err(|e| TeamError::new("TEAM_IO_ERROR", e.to_string()))?;
    Ok(())
}

// ---------- task board commands (ported from dsh-agent-team/src/task-board.ts) ----------

fn validate_dependencies(
    values: &[String],
    tasks: &[TeamTaskSnapshot],
    self_id: Option<&str>,
) -> Result<Vec<String>, TeamError> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for id in values {
        let id = id.trim();
        if id.is_empty() {
            continue;
        }
        if self_id == Some(id) {
            return Err(TeamError::new(
                "TEAM_TASK_DEPENDENCY_CYCLE",
                "a team task cannot block itself",
            ));
        }
        if !seen.insert(id.to_string()) {
            return Err(TeamError::new(
                "TEAM_INVALID_ARGUMENT",
                format!("duplicate blocker {id:?}"),
            ));
        }
        match tasks.iter().find(|c| c.id == id) {
            Some(t) if t.status != TeamTaskStatus::Deleted => {}
            _ => {
                return Err(TeamError::new(
                    "TEAM_TASK_NOT_FOUND",
                    format!("blocker task {id:?} not found"),
                ));
            }
        }
        out.push(id.to_string());
    }
    Ok(out)
}

/// Create one unowned pending task on the shared task board.
pub fn create_task(
    paths: &Paths,
    root_id: &str,
    req: CreateTaskRequest,
) -> Result<TeamTaskView, TeamError> {
    let mut state = load(paths, root_id);
    let active = state
        .tasks
        .iter()
        .filter(|t| t.status != TeamTaskStatus::Deleted)
        .count();
    if active >= DEFAULT_MAX_TASKS {
        return Err(TeamError::new(
            "TEAM_TASK_LIMIT",
            format!("Team task limit {DEFAULT_MAX_TASKS} reached"),
        ));
    }
    let id = format!("task-{}", state.next_task_number);
    if state.tasks.iter().any(|t| t.id == id) {
        return Err(TeamError::new("TEAM_TASK_LIMIT", "Team task id space exhausted"));
    }
    let subject = required_text(&req.subject, "subject", 200)?;
    let desc_raw = if req.description.trim().is_empty() {
        subject.as_str()
    } else {
        req.description.as_str()
    };
    let description = required_text(desc_raw, "description", 16_384)?;
    let blocked_by = validate_dependencies(&req.blocked_by, &state.tasks, None)?;
    let write_scopes = normalize_write_scopes(&req.write_scopes)?;
    let task = TeamTaskSnapshot {
        id,
        revision: 1,
        subject,
        description,
        status: TeamTaskStatus::Pending,
        owner_id: None,
        owner_name: None,
        blocked_by,
        write_scopes,
    };
    assert_task_graph_candidate(&state.tasks, &task)?;
    let view = project_task_view(&state.tasks, &task);
    state.tasks.push(task);
    state.next_task_number += 1;
    save(paths, root_id, &state)?;
    Ok(view)
}

/// Read one task (including deleted tombstone).
pub fn get_task(paths: &Paths, root_id: &str, task_id: &str) -> Result<TeamTaskView, TeamError> {
    let state = load(paths, root_id);
    let task = state
        .tasks
        .iter()
        .find(|t| t.id.eq_ignore_ascii_case(task_id))
        .ok_or_else(|| {
            TeamError::new("TEAM_TASK_NOT_FOUND", format!("team task {task_id:?} not found"))
        })?;
    Ok(project_task_view(&state.tasks, task))
}

/// List non-deleted tasks in creation order, applying optional filters.
pub fn list_tasks(paths: &Paths, root_id: &str, filter: &TaskListFilter) -> Result<Vec<TeamTaskView>, TeamError> {
    if filter.owner.is_some() && filter.unowned.is_some() {
        return Err(TeamError::new(
            "TEAM_INVALID_ARGUMENT",
            "owner and unowned filters cannot be combined",
        ));
    }
    let state = load(paths, root_id);
    Ok(state
        .tasks
        .iter()
        .filter(|t| t.status != TeamTaskStatus::Deleted)
        .map(|t| project_task_view(&state.tasks, t))
        .filter(|v| {
            filter.status.is_none_or(|st| v.status == st)
                && filter.owner.as_deref().is_none_or(|ow| {
                    v.owner_name.as_deref() == Some(ow) || v.owner_id.as_deref() == Some(ow)
                })
                && filter.unowned.is_none_or(|u| v.owner_id.is_none() == u)
                && filter.ready.is_none_or(|r| v.ready == r)
        })
        .collect())
}

/// Compare-and-set one authorized task transition (1:1 port of `TeamTaskBoard.update`).
pub fn update_task(
    paths: &Paths,
    root_id: &str,
    caller: &TeamCaller,
    req: UpdateTaskRequest,
) -> Result<TeamTaskView, TeamError> {
    let mut state = load(paths, root_id);
    let idx = state
        .tasks
        .iter()
        .position(|t| t.id.eq_ignore_ascii_case(&req.task_id))
        .ok_or_else(|| {
            TeamError::new(
                "TEAM_TASK_NOT_FOUND",
                format!("team task {:?} not found", req.task_id),
            )
        })?;
    let current = state.tasks[idx].clone();
    if current.revision != req.expected_revision {
        return Err(TeamError::new(
            "TEAM_TASK_STALE_REVISION",
            format!(
                "stale team task {:?} revision {}; current revision is {}",
                current.id, req.expected_revision, current.revision
            ),
        ));
    }
    if current.status == TeamTaskStatus::Deleted {
        return Err(TeamError::new(
            "TEAM_TASK_DELETED",
            format!("team task {:?} is deleted", current.id),
        ));
    }

    let is_lead = caller.is_lead;
    let is_owner = current.owner_id.as_deref() == Some(caller.id.as_str())
        || current.owner_name.as_deref() == Some(caller.name.as_str());
    let authorize_owner = || {
        if !is_lead && !is_owner {
            Err(TeamError::new(
                "TEAM_TASK_UNAUTHORIZED",
                "task mutation requires its owner or Team Lead",
            ))
        } else {
            Ok(())
        }
    };

    let mut next = current.clone();
    match req.action {
        TeamTaskAction::Claim => {
            if let Some(ref existing) = current.owner_id {
                if existing != &caller.id {
                    return Err(TeamError::new(
                        "TEAM_TASK_ALREADY_CLAIMED",
                        format!("team task {:?} is owned by another member", current.id),
                    ));
                }
            }
            if current.status != TeamTaskStatus::Pending || !task_ready(&state.tasks, &current) {
                return Err(TeamError::new(
                    "TEAM_TASK_BLOCKED",
                    format!("team task {:?} is not ready to claim", current.id),
                ));
            }
            next.status = TeamTaskStatus::InProgress;
            next.owner_id = Some(caller.id.clone());
            next.owner_name = if caller.name.is_empty() || caller.name == caller.id {
                None
            } else {
                Some(caller.name.clone())
            };
        }
        TeamTaskAction::Release => {
            authorize_owner()?;
            if current.status != TeamTaskStatus::InProgress {
                return Err(TeamError::new(
                    "TEAM_TASK_INVALID_TRANSITION",
                    "only an in-progress task can be released",
                ));
            }
            next.status = TeamTaskStatus::Pending;
            next.owner_id = None;
            next.owner_name = None;
        }
        TeamTaskAction::Edit => {
            authorize_owner()?;
            if req.subject.is_none() && req.description.is_none() && req.write_scopes.is_none() {
                return Err(TeamError::new(
                    "TEAM_INVALID_ARGUMENT",
                    "task edit requires subject, description, or write_scopes",
                ));
            }
            if let Some(ref s) = req.subject {
                next.subject = required_text(s, "subject", 200)?;
            }
            if let Some(ref d) = req.description {
                next.description = required_text(d, "description", 16_384)?;
            }
            if let Some(ref scopes) = req.write_scopes {
                next.write_scopes = normalize_write_scopes(scopes)?;
            }
        }
        TeamTaskAction::SetDependencies => {
            authorize_owner()?;
            let Some(ref deps) = req.blocked_by else {
                return Err(TeamError::new(
                    "TEAM_INVALID_ARGUMENT",
                    "set_dependencies requires blocked_by",
                ));
            };
            next.blocked_by = validate_dependencies(deps, &state.tasks, Some(&current.id))?;
        }
        TeamTaskAction::Complete => {
            authorize_owner()?;
            if current.status != TeamTaskStatus::InProgress {
                return Err(TeamError::new(
                    "TEAM_TASK_INVALID_TRANSITION",
                    "only an in-progress task can complete",
                ));
            }
            next.status = TeamTaskStatus::Completed;
        }
        TeamTaskAction::Reopen => {
            authorize_owner()?;
            if current.status != TeamTaskStatus::Completed {
                return Err(TeamError::new(
                    "TEAM_TASK_INVALID_TRANSITION",
                    "only a completed task can reopen",
                ));
            }
            next.status = TeamTaskStatus::Pending;
            next.owner_id = None;
            next.owner_name = None;
        }
        TeamTaskAction::Reassign => {
            if !is_lead {
                return Err(TeamError::new(
                    "TEAM_LEAD_REQUIRED",
                    "only the Team Lead can reassign tasks",
                ));
            }
            if current.status != TeamTaskStatus::Pending
                && current.status != TeamTaskStatus::InProgress
            {
                return Err(TeamError::new(
                    "TEAM_TASK_INVALID_TRANSITION",
                    "only a pending or in-progress task can be reassigned",
                ));
            }
            match req.owner_id.filter(|s| !s.trim().is_empty()) {
                None => {
                    next.status = TeamTaskStatus::Pending;
                    next.owner_id = None;
                    next.owner_name = None;
                }
                Some(target_id) => {
                    if !task_ready(&state.tasks, &current) {
                        return Err(TeamError::new(
                            "TEAM_TASK_BLOCKED",
                            format!("team task {:?} is blocked", current.id),
                        ));
                    }
                    next.status = TeamTaskStatus::InProgress;
                    next.owner_id = Some(target_id.clone());
                    next.owner_name = req
                        .owner_name
                        .filter(|s| !s.trim().is_empty() && s != &target_id);
                }
            }
        }
        TeamTaskAction::Delete => {
            authorize_owner()?;
            if let Some(dep) = state.tasks.iter().find(|t| {
                t.status != TeamTaskStatus::Deleted
                    && t.id != current.id
                    && t.blocked_by.iter().any(|b| b == &current.id)
            }) {
                return Err(TeamError::new(
                    "TEAM_TASK_HAS_DEPENDENTS",
                    format!("team task {:?} still blocks {:?}", current.id, dep.id),
                ));
            }
            next.status = TeamTaskStatus::Deleted;
        }
    }

    next.revision = current.revision + 1;
    assert_task_graph_candidate(&state.tasks, &next)?;
    let view = project_task_view(&state.tasks, &next);
    state.tasks[idx] = next;
    save(paths, root_id, &state)?;
    Ok(view)
}

// ---------- persisted team member roster ----------

/// Inserts or updates a persisted team member (matched by `name` or `id`).
pub fn upsert_member(paths: &Paths, root_id: &str, member: TeamMember) -> Result<(), TeamError> {
    if root_id.is_empty() || member.name.trim().is_empty() {
        return Ok(());
    }
    let mut state = load(paths, root_id);
    if let Some(existing) = state
        .members
        .iter_mut()
        .find(|m| m.name.eq_ignore_ascii_case(&member.name) || m.id == member.id)
    {
        existing.id = member.id;
        existing.cli = member.cli;
        if !member.model.is_empty() {
            existing.model = member.model;
        }
        if !member.effort.is_empty() {
            existing.effort = member.effort;
        }
        if !member.cwd.is_empty() {
            existing.cwd = member.cwd;
        }
        if member.session_id.is_some() {
            existing.session_id = member.session_id;
        }
    } else {
        state.members.push(member);
    }
    save(paths, root_id, &state)
}

/// Records the real CLI conversation ID for a persisted member so it can be cold-resumed later.
pub fn update_member_session(
    paths: &Paths,
    root_id: &str,
    run_id_or_name: &str,
    session_id: &str,
) -> Result<(), TeamError> {
    if root_id.is_empty() || session_id.trim().is_empty() {
        return Ok(());
    }
    let mut state = load(paths, root_id);
    if let Some(m) = state
        .members
        .iter_mut()
        .find(|m| m.id == run_id_or_name || m.name.eq_ignore_ascii_case(run_id_or_name))
    {
        if m.session_id.as_deref() != Some(session_id) {
            m.session_id = Some(session_id.to_string());
            save(paths, root_id, &state)?;
        }
    }
    Ok(())
}

/// Removes a persisted team member by run id or name.
pub fn remove_member(paths: &Paths, root_id: &str, id_or_name: &str) -> Result<(), TeamError> {
    if root_id.is_empty() || id_or_name.trim().is_empty() {
        return Ok(());
    }
    let mut state = load(paths, root_id);
    let before = state.members.len();
    state
        .members
        .retain(|m| m.id != id_or_name && !m.name.eq_ignore_ascii_case(id_or_name));
    if state.members.len() != before {
        save(paths, root_id, &state)?;
    }
    Ok(())
}

// ---------- peer messages ----------

/// Anti-loop burst cap: maximum peer messages allowed in a rolling 60-second window per team.
pub const TEAM_MSG_MAX_PER_MIN: usize = 6;

/// Anti-loop total cap: maximum peer messages allowed per team session.
pub const TEAM_MSG_MAX_PER_TEAM: usize = 30;

pub fn post_message(
    paths: &Paths,
    root_id: &str,
    from: &str,
    to: &str,
    body: &str,
) -> Result<TeamMessage, TeamError> {
    let mut state = load(paths, root_id);
    let now = now_ms();
    if state.messages.len() >= TEAM_MSG_MAX_PER_TEAM {
        return Err(TeamError::new(
            "TEAM_MESSAGE_RATE_LIMIT",
            format!(
                "Team message limit ({TEAM_MSG_MAX_PER_TEAM}) reached for this session to prevent runaway agent loops"
            ),
        ));
    }
    let recent = state
        .messages
        .iter()
        .filter(|m| now.saturating_sub(m.time) <= 60_000)
        .count();
    if recent >= TEAM_MSG_MAX_PER_MIN {
        return Err(TeamError::new(
            "TEAM_MESSAGE_RATE_LIMIT",
            format!(
                "Team message rate limit ({TEAM_MSG_MAX_PER_MIN}/min) reached to prevent runaway agent loops; wait a moment or ask the user"
            ),
        ));
    }
    let msg = TeamMessage {
        id: format!("M{}", state.messages.len() + 1),
        from: from.trim().to_string(),
        to: to.trim().to_string(),
        body: required_text(body, "message", 16_384)?,
        time: now,
    };
    state.messages.push(msg.clone());
    save(paths, root_id, &state)?;
    Ok(msg)
}

// ---------- DeepSeek Harness native `team/task` JSONL projection ----------

/// Replays native `@deepseek-ai/dsh-agent-team` `team/task` events from a Harness
/// session's plain JSONL log (`sessions-plain/<slug>/<root_id>/session*.jsonl` or
/// `sessions-plain/<root_id>/session*.jsonl`).
pub fn project_harness_tasks(paths: &Paths, root_id: &str) -> Vec<TeamTaskView> {
    if root_id.is_empty() {
        return Vec::new();
    }
    let root_dir = crate::harness::home(paths).join("sessions-plain");
    let direct = root_dir.join(root_id);
    let dir = if direct.is_dir() {
        direct
    } else {
        let Ok(workspaces) = std::fs::read_dir(&root_dir) else {
            return Vec::new();
        };
        let found = workspaces
            .flatten()
            .map(|e| e.path().join(root_id))
            .find(|p| p.is_dir());
        let Some(p) = found else { return Vec::new() };
        p
    };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut best: Option<(u32, PathBuf)> = None;
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        let Some(stem) = name.strip_suffix(".jsonl") else { continue };
        let version = if stem == "session" {
            0
        } else {
            stem.strip_prefix("session.v")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0)
        };
        if best.as_ref().is_none_or(|(v, _)| version >= *v) {
            best = Some((version, e.path()));
        }
    }
    let Some((_, file)) = best else { return Vec::new() };
    let Ok(text) = std::fs::read_to_string(&file) else {
        return Vec::new();
    };
    let mut tasks: Vec<TeamTaskSnapshot> = Vec::new();
    for line in text.lines() {
        if !line.contains("\"team/task\"") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        if v.get("type").and_then(Value::as_str) != Some("team/task") {
            continue;
        }
        let Some(data) = v.get("data") else { continue };
        if data.get("version").and_then(Value::as_u64) != Some(2) {
            continue;
        }
        if data.get("teamId").and_then(Value::as_str) != Some(root_id) {
            continue;
        }
        let Some(task_val) = data.get("task") else { continue };
        let Ok(snap) = serde_json::from_value::<TeamTaskSnapshot>(task_val.clone()) else {
            continue;
        };
        if let Some(pos) = tasks.iter().position(|t| t.id == snap.id) {
            tasks[pos] = snap;
        } else {
            tasks.push(snap);
        }
    }
    tasks
        .iter()
        .filter(|t| t.status != TeamTaskStatus::Deleted)
        .map(|t| project_task_view(&tasks, t))
        .collect()
}

/// Combined active task views for UI: Crew cross-CLI tasks + any native Harness `team/task` events.
pub fn load_all_task_views(paths: &Paths, root_id: &str) -> Vec<TeamTaskView> {
    let state = load(paths, root_id);
    let mut out: Vec<TeamTaskView> = state
        .tasks
        .iter()
        .filter(|t| t.status != TeamTaskStatus::Deleted)
        .map(|t| project_task_view(&state.tasks, t))
        .collect();
    let seen: HashSet<String> = out.iter().map(|t| t.id.clone()).collect();
    for t in project_harness_tasks(paths, root_id) {
        if !seen.contains(&t.id) {
            out.push(t);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_paths() -> (PathBuf, Paths) {
        let d = std::env::temp_dir().join(format!("crew-team-{}", uuid::Uuid::new_v4()));
        let paths = Paths { home: d.clone(), data_dir: d.join("data"), codex_home: d.join(".codex") };
        (d, paths)
    }

    #[test]
    fn cas_dag_lifecycle_and_write_scope_warnings() {
        let (d, paths) = temp_paths();
        let lead = TeamCaller::lead("root-1");
        let worker_a = TeamCaller::member("run-a", "codex-auth");
        let worker_b = TeamCaller::member("run-b", "claude-ui");

        let t1 = create_task(
            &paths,
            "root-1",
            CreateTaskRequest {
                subject: "Implement auth API".into(),
                description: "Add JWT endpoints".into(),
                blocked_by: vec![],
                write_scopes: vec!["./src\\auth/".into()],
            },
        )
        .unwrap();
        assert_eq!(t1.id, "task-1");
        assert_eq!(t1.revision, 1);
        assert!(t1.ready);
        assert_eq!(t1.write_scopes, vec!["src/auth"]);

        let t2 = create_task(
            &paths,
            "root-1",
            CreateTaskRequest {
                subject: "Wire login UI".into(),
                description: "Call auth API".into(),
                blocked_by: vec!["task-1".into()],
                write_scopes: vec!["src/auth/login.rs".into()],
            },
        )
        .unwrap();
        assert_eq!(t2.id, "task-2");
        assert!(!t2.ready);

        // Blocked task cannot be claimed.
        let err = update_task(
            &paths,
            "root-1",
            &worker_b,
            UpdateTaskRequest {
                task_id: "task-2".into(),
                expected_revision: 1,
                action: TeamTaskAction::Claim,
                subject: None,
                description: None,
                blocked_by: None,
                write_scopes: None,
                owner_id: None,
                owner_name: None,
            },
        )
        .unwrap_err();
        assert_eq!(err.code, "TEAM_TASK_BLOCKED");

        // Deleting task-1 while task-2 depends on it fails.
        let err = update_task(
            &paths,
            "root-1",
            &lead,
            UpdateTaskRequest {
                task_id: "task-1".into(),
                expected_revision: 1,
                action: TeamTaskAction::Delete,
                subject: None,
                description: None,
                blocked_by: None,
                write_scopes: None,
                owner_id: None,
                owner_name: None,
            },
        )
        .unwrap_err();
        assert_eq!(err.code, "TEAM_TASK_HAS_DEPENDENTS");

        // Worker A claims task-1.
        let t1 = update_task(
            &paths,
            "root-1",
            &worker_a,
            UpdateTaskRequest {
                task_id: "task-1".into(),
                expected_revision: 1,
                action: TeamTaskAction::Claim,
                subject: None,
                description: None,
                blocked_by: None,
                write_scopes: None,
                owner_id: None,
                owner_name: None,
            },
        )
        .unwrap();
        assert_eq!(t1.revision, 2);
        assert_eq!(t1.status, TeamTaskStatus::InProgress);
        assert_eq!(t1.owner_display(), Some("codex-auth"));

        // Stale revision fails CAS check.
        let err = update_task(
            &paths,
            "root-1",
            &worker_a,
            UpdateTaskRequest {
                task_id: "task-1".into(),
                expected_revision: 1,
                action: TeamTaskAction::Complete,
                subject: None,
                description: None,
                blocked_by: None,
                write_scopes: None,
                owner_id: None,
                owner_name: None,
            },
        )
        .unwrap_err();
        assert_eq!(err.code, "TEAM_TASK_STALE_REVISION");

        // Unauthorized worker B cannot complete worker A's task.
        let err = update_task(
            &paths,
            "root-1",
            &worker_b,
            UpdateTaskRequest {
                task_id: "task-1".into(),
                expected_revision: 2,
                action: TeamTaskAction::Complete,
                subject: None,
                description: None,
                blocked_by: None,
                write_scopes: None,
                owner_id: None,
                owner_name: None,
            },
        )
        .unwrap_err();
        assert_eq!(err.code, "TEAM_TASK_UNAUTHORIZED");

        // Task-2 gets write-scope overlap warning with in-progress task-1.
        let t2_view = get_task(&paths, "root-1", "task-2").unwrap();
        assert_eq!(t2_view.write_scope_warnings, vec!["write scopes overlap with task-1"]);

        // Cycle detection rejects task-1 depending on task-2.
        let err = update_task(
            &paths,
            "root-1",
            &lead,
            UpdateTaskRequest {
                task_id: "task-1".into(),
                expected_revision: 2,
                action: TeamTaskAction::SetDependencies,
                subject: None,
                description: None,
                blocked_by: Some(vec!["task-2".into()]),
                write_scopes: None,
                owner_id: None,
                owner_name: None,
            },
        )
        .unwrap_err();
        assert_eq!(err.code, "TEAM_TASK_DEPENDENCY_CYCLE");

        // Complete task-1 -> task-2 becomes ready.
        let t1 = update_task(
            &paths,
            "root-1",
            &worker_a,
            UpdateTaskRequest {
                task_id: "task-1".into(),
                expected_revision: 2,
                action: TeamTaskAction::Complete,
                subject: None,
                description: None,
                blocked_by: None,
                write_scopes: None,
                owner_id: None,
                owner_name: None,
            },
        )
        .unwrap();
        assert_eq!(t1.status, TeamTaskStatus::Completed);
        let t2_view = get_task(&paths, "root-1", "task-2").unwrap();
        assert!(t2_view.ready);

        // Non-lead cannot reassign.
        let err = update_task(
            &paths,
            "root-1",
            &worker_a,
            UpdateTaskRequest {
                task_id: "task-2".into(),
                expected_revision: 1,
                action: TeamTaskAction::Reassign,
                subject: None,
                description: None,
                blocked_by: None,
                write_scopes: None,
                owner_id: Some("run-b".into()),
                owner_name: Some("claude-ui".into()),
            },
        )
        .unwrap_err();
        assert_eq!(err.code, "TEAM_LEAD_REQUIRED");

        // Lead reassigns task-2 to worker B.
        let t2 = update_task(
            &paths,
            "root-1",
            &lead,
            UpdateTaskRequest {
                task_id: "task-2".into(),
                expected_revision: 1,
                action: TeamTaskAction::Reassign,
                subject: None,
                description: None,
                blocked_by: None,
                write_scopes: None,
                owner_id: Some("run-b".into()),
                owner_name: Some("claude-ui".into()),
            },
        )
        .unwrap();
        assert_eq!(t2.status, TeamTaskStatus::InProgress);
        assert_eq!(t2.owner_display(), Some("claude-ui"));

        // Peer messaging works.
        post_message(&paths, "root-1", "codex-auth", "claude-ui", "Auth API ready").unwrap();
        let state = load(&paths, "root-1");
        assert_eq!(state.messages.len(), 1);
        assert_eq!(state.messages[0].to, "claude-ui");
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn projects_native_harness_team_events() {
        let (d, paths) = temp_paths();
        let dir = crate::harness::home(&paths).join("sessions-plain").join("sess-1");
        std::fs::create_dir_all(&dir).unwrap();
        let log = format!(
            "{}\n{}\n",
            r#"{"type":"team/task","data":{"version":2,"teamId":"sess-1","task":{"id":"task-1","revision":1,"subject":"Audit","description":"Check API","status":"in_progress","ownerId":"sub-1","ownerName":"reviewer","blockedBy":[],"writeScopes":["src/api"]}}}"#,
            r#"{"type":"team/task","data":{"version":2,"teamId":"sess-1","task":{"id":"task-2","revision":1,"subject":"Patch","description":"Fix API","status":"pending","blockedBy":["task-1"],"writeScopes":["src/api/routes.rs"]}}}"#
        );
        std::fs::write(dir.join("session.jsonl"), log).unwrap();

        let views = project_harness_tasks(&paths, "sess-1");
        assert_eq!(views.len(), 2);
        assert_eq!(views[0].owner_display(), Some("reviewer"));
        assert!(!views[1].ready);
        assert_eq!(views[1].write_scope_warnings, vec!["write scopes overlap with task-1"]);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn rejects_invalid_write_scopes() {
        assert_eq!(normalize_write_scope("./a\\b/").unwrap(), "a/b");
        assert_eq!(normalize_write_scope("/etc/passwd").unwrap_err().code, "TEAM_INVALID_WRITE_SCOPE");
        assert_eq!(normalize_write_scope("C:/Windows").unwrap_err().code, "TEAM_INVALID_WRITE_SCOPE");
        assert_eq!(normalize_write_scope("../secret").unwrap_err().code, "TEAM_INVALID_WRITE_SCOPE");
    }

    #[test]
    fn enforces_message_rate_limit() {
        let (d, paths) = temp_paths();
        for i in 0..TEAM_MSG_MAX_PER_MIN {
            post_message(&paths, "root-rl", "a", "b", &format!("ping {i}")).unwrap();
        }
        let err = post_message(&paths, "root-rl", "a", "b", "too fast").unwrap_err();
        assert_eq!(err.code, "TEAM_MESSAGE_RATE_LIMIT");
        let _ = std::fs::remove_dir_all(d);
    }
}
