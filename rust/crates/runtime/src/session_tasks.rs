//! Session-scoped task state. Short commits share the transcript writer and
//! native fencing, conditional replacement, or a managed record log.
mod managed;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

mod goal_work;
use goal::{Command, Status, TaskSpec, Tasks};
pub(crate) use goal_work::check_required;
use goal_work::Work;
pub use goal_work::{AddedEdit, StartedCheck};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::background_tasks::BackgroundTasks;
use crate::fs_backend::FsBackend;
use crate::mailbox::AssignmentOwner;
use crate::session_snapshot as snapshot;
use crate::session_writer::{ExecutionOwner, ExecutionOwnerState, SessionWriter};
use crate::workspace_mark::Mark;
use crate::workspace_settings::WorkspaceSettings;
use crate::{Session, Todo, TodoStatus, TodoStore, TurnSummary};

pub(crate) fn storage_path(transcript: &Path) -> PathBuf {
    transcript.with_extension("tasks.json")
}

static DEFAULT_GOAL_BUDGET: WorkspaceSettings<goal::Budget> = WorkspaceSettings::new();

/// Install the default goal budget from the `settings.json`
/// (`goal.defaultBudget`) of the workspace at `root`. Explicit `/goal --max-*`
/// or `create_goal.budget` fields override these defaults.
pub fn init_default_goal_budget(root: &Path, budget: goal::Budget) {
    DEFAULT_GOAL_BUDGET.install(root, budget);
}

/// Turns with the same failure and no progress before the goal stops.
const STALL_TURNS: u8 = 4;
/// Failed calls remembered between turns.
const MAX_FAILING_CALLS: usize = 64;

/// What the last goal turns showed about progress.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct StallTracker {
    no_progress_turns: u8,
    /// Failures of the last turn that failed without progress.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    last_failures: Vec<String>,
    /// Environment failures of the last turn.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    last_environment: Vec<String>,
    /// The turn saved a new confirmed or rejected decision.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    new_finding: bool,
    /// Todo items newly completed during the current goal turn.
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    turn_completed_todos: BTreeSet<String>,
    /// Todo items already completed earlier in this session.
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    completed_todo_items: BTreeSet<String>,
    /// Calls whose latest run failed, oldest first.
    #[serde(skip_serializing_if = "VecDeque::is_empty")]
    failing_calls: VecDeque<String>,
}

impl StallTracker {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }

    fn clear_turn_progress(&mut self) {
        self.new_finding = false;
        self.turn_completed_todos.clear();
    }

    /// A resume starts the counts again but keeps the facts they compare with.
    fn reset_counters(&mut self) {
        self.no_progress_turns = 0;
        self.last_failures.clear();
        self.last_environment.clear();
        self.clear_turn_progress();
    }

    /// The next stalled turns must be told to change their approach.
    fn needs_nudge(&self) -> bool {
        (2..STALL_TURNS).contains(&self.no_progress_turns)
    }
}

/// One failed call of a turn. Its identity is what the model asked for, not
/// what came back: two commands that both exit 1 are different attempts.
struct FailedCall {
    call: String,
    tool: String,
    kind: Option<crate::ToolFailureKind>,
    detail: String,
}

impl FailedCall {
    fn fingerprint(&self) -> String {
        let kind = self.kind.map_or("error", crate::ToolFailureKind::as_str);
        format!("{}:{kind}", self.call)
    }
}

/// Failures left at the end of a turn, and whether it moved the goal forward.
struct TurnFacts {
    failures: Vec<FailedCall>,
    progress: bool,
}

/// Tool name and digest of the arguments that decide what the call does. The
/// digest keeps commands and file contents out of the saved state.
fn call_identity(tool: &str, input: &str) -> String {
    let value = serde_json::from_str::<Value>(input).unwrap_or_else(|_| json!(input));
    // Naming other checks does not make a refused completion a new attempt.
    if tool == "update_goal" && value["status"] == "complete" {
        return "update_goal:complete".into();
    }
    // A shell call may reword its description or timeout for the same command.
    let key = value
        .get("command")
        .and_then(Value::as_str)
        .map_or_else(|| value.to_string(), |command| command.trim().to_owned());
    let digest = format!("{:x}", Sha256::digest(key.as_bytes()));
    format!("{tool}:{}", &digest[..16])
}

/// One line that tells a person what went wrong.
fn failure_detail(output: &str) -> String {
    let line = |text: &str| {
        text.lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .map(|line| line.chars().take(160).collect::<String>())
    };
    if output.trim_start().starts_with('{') {
        let mut stream = serde_json::Deserializer::from_str(output).into_iter::<Value>();
        if let Some(Ok(value)) = stream.next() {
            if value.is_object() {
                let text = |key: &str| value.get(key).and_then(Value::as_str).unwrap_or_default();
                let tail = &output[stream.byte_offset()..];
                return line(text("stderr"))
                    .or_else(|| line(text("returnCodeInterpretation")))
                    .or_else(|| line(tail))
                    .unwrap_or_default();
            }
        }
    }
    line(output).unwrap_or_default()
}

impl TurnFacts {
    fn collect(summary: &TurnSummary, failing: &mut VecDeque<String>) -> Self {
        // Some providers use the same call ids again in every response, so an id
        // names its calls in order. Results arrive in that order too.
        let mut inputs: BTreeMap<&str, VecDeque<&str>> = BTreeMap::new();
        for block in summary.assistant_messages.iter().flat_map(|m| &m.blocks) {
            if let crate::ContentBlock::ToolUse { id, input, .. } = block {
                inputs.entry(id).or_default().push_back(input);
            }
        }
        let mut failures: Vec<FailedCall> = Vec::new();
        let mut progress = false;
        for message in &summary.tool_results {
            for block in &message.blocks {
                let crate::ContentBlock::ToolResult {
                    tool_use_id,
                    tool_name,
                    output,
                    is_error,
                } = block
                else {
                    continue;
                };
                let tool = crate::tool_names::canonicalize_tool_name(tool_name);
                let input = inputs
                    .get_mut(tool_use_id.as_str())
                    .and_then(VecDeque::pop_front)
                    .unwrap_or_default();
                let call = call_identity(&tool, input);
                let kind = crate::session_history::tool_failure_kind(message, tool_use_id);
                let recovered = failing.iter().position(|failed| *failed == call);
                if *is_error || kind.is_some() {
                    if recovered.is_none() {
                        failing.push_back(call.clone());
                        if failing.len() > MAX_FAILING_CALLS {
                            failing.pop_front();
                        }
                    }
                    failures.retain(|failure| failure.call != call);
                    failures.push(FailedCall {
                        call,
                        tool,
                        kind,
                        detail: failure_detail(output),
                    });
                    continue;
                }
                progress |= matches!(tool.as_str(), "write_file" | "edit_file");
                if let Some(index) = recovered {
                    failing.remove(index);
                    failures.retain(|failure| failure.call != call);
                    progress = true;
                }
            }
        }
        Self { failures, progress }
    }
}

/// Why the engine or the model ended a goal's automatic turns. Local stats
/// record this instead of the reason text, which can quote the task.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopCause {
    NoToolCalls,
    RepeatedFailure,
    RepeatedEnvironmentFailure,
    Turns,
    Tokens,
    Time,
}

impl From<goal::Limit> for StopCause {
    fn from(limit: goal::Limit) -> Self {
        match limit {
            goal::Limit::Turns => Self::Turns,
            goal::Limit::Tokens => Self::Tokens,
            goal::Limit::Time => Self::Time,
        }
    }
}

/// A goal whose automatic turns ended with this turn.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GoalStopped {
    pub status: Status,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub usage: goal::Usage,
    #[serde(skip_serializing_if = "goal::Budget::is_empty")]
    pub budget: goal::Budget,
}

impl GoalStopped {
    /// One line for a person.
    #[must_use]
    pub fn notice(&self) -> String {
        let status = json!(self.status);
        let status = status.as_str().unwrap_or_default().replace('_', " ");
        match &self.reason {
            Some(reason) => format!("Goal · {status} · {reason}"),
            None => format!("Goal · {status}"),
        }
    }
}

pub const MAX_DECISION_ITEMS: usize = 16;
pub const MAX_DECISION_BYTES: usize = 512;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RejectedHypothesis {
    pub hypothesis: String,
    pub evidence: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DecisionLedger {
    #[serde(default)]
    pub revision: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub confirmed: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rejected: Vec<RejectedHypothesis>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unverified: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DecisionPatch {
    pub add_confirmed: Vec<String>,
    pub add_rejected: Vec<RejectedHypothesis>,
    pub add_unverified: Vec<String>,
    pub remove: Vec<String>,
    pub clear: bool,
}

fn normalize_decision_text(value: &str, label: &str) -> Result<String, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(format!("Decision {label} must not be empty"));
    }
    if trimmed.len() > MAX_DECISION_BYTES {
        return Err(format!(
            "Decision {label} exceeds {MAX_DECISION_BYTES} bytes limit"
        ));
    }
    Ok(trimmed.to_owned())
}

impl DecisionLedger {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.confirmed.is_empty() && self.rejected.is_empty() && self.unverified.is_empty()
    }

    /// Returns whether the patch adds a confirmed or rejected entry. Open
    /// questions, removals and rewording find out nothing new.
    pub fn apply_patch(&mut self, patch: DecisionPatch) -> Result<bool, String> {
        let mut next = self.clone();
        if patch.clear {
            next.confirmed.clear();
            next.rejected.clear();
            next.unverified.clear();
        }
        for needle in patch.remove {
            let needle = needle.trim();
            if needle.is_empty() {
                continue;
            }
            next.confirmed.retain(|item| !item.starts_with(needle));
            next.unverified.retain(|item| !item.starts_with(needle));
            next.rejected
                .retain(|item| !item.hypothesis.starts_with(needle));
        }
        for item in patch.add_confirmed {
            let item = normalize_decision_text(&item, "confirmed entry")?;
            if !next.confirmed.iter().any(|existing| existing == &item) {
                if next.confirmed.len() >= MAX_DECISION_ITEMS {
                    return Err(format!(
                        "Decision confirmed list limit reached ({MAX_DECISION_ITEMS} items)"
                    ));
                }
                next.confirmed.push(item);
            }
        }
        for item in patch.add_rejected {
            let hypothesis = normalize_decision_text(&item.hypothesis, "rejected hypothesis")?;
            let evidence = normalize_decision_text(&item.evidence, "rejected evidence")?;
            if let Some(existing) = next
                .rejected
                .iter_mut()
                .find(|entry| entry.hypothesis == hypothesis)
            {
                existing.evidence = evidence;
            } else {
                if next.rejected.len() >= MAX_DECISION_ITEMS {
                    return Err(format!(
                        "Decision rejected list limit reached ({MAX_DECISION_ITEMS} items)"
                    ));
                }
                next.rejected.push(RejectedHypothesis {
                    hypothesis,
                    evidence,
                });
            }
        }
        for item in patch.add_unverified {
            let item = normalize_decision_text(&item, "unverified entry")?;
            if !next.unverified.iter().any(|existing| existing == &item) {
                if next.unverified.len() >= MAX_DECISION_ITEMS {
                    return Err(format!(
                        "Decision unverified list limit reached ({MAX_DECISION_ITEMS} items)"
                    ));
                }
                next.unverified.push(item);
            }
        }
        let finding = next
            .confirmed
            .iter()
            .any(|item| !self.confirmed.contains(item))
            || next.rejected.iter().any(|item| {
                !self
                    .rejected
                    .iter()
                    .any(|prev| prev.hypothesis == item.hypothesis)
            });
        let changed = self.confirmed != next.confirmed
            || self.rejected != next.rejected
            || self.unverified != next.unverified;
        if changed {
            next.revision = self.revision.saturating_add(1);
        }
        *self = next;
        Ok(finding)
    }

    /// The ledger as the model sees it. The revision makes each version's text
    /// unique, so history shows whether the model has seen this one.
    #[must_use]
    pub fn render(&self) -> Option<String> {
        let lines = self.render_lines()?;
        Some(format!(
            "Decision ledger (revision {})\n{lines}",
            self.revision
        ))
    }

    #[must_use]
    pub fn render_lines(&self) -> Option<String> {
        if self.is_empty() {
            return None;
        }
        let mut out = String::new();
        if !self.confirmed.is_empty() {
            out.push_str("Confirmed:\n");
            for item in &self.confirmed {
                let _ = writeln!(out, "- {item}");
            }
        }
        if !self.rejected.is_empty() {
            out.push_str("Rejected hypotheses (do not repeat without new evidence):\n");
            for entry in &self.rejected {
                let _ = writeln!(out, "- {} — evidence: {}", entry.hypothesis, entry.evidence);
            }
        }
        if !self.unverified.is_empty() {
            out.push_str("Unverified:\n");
            for item in &self.unverified {
                let _ = writeln!(out, "- {item}");
            }
        }
        Some(out.trim_end().to_owned())
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Progress {
    goal_id: Option<Uuid>,
    items: Vec<Todo>,
    counted: BTreeSet<String>,
    streak: usize,
}

impl Progress {
    fn record_completions(&mut self, items: &[Todo]) -> Option<&'static str> {
        for item in items {
            if item.status == TodoStatus::Completed && self.counted.insert(item.content.clone()) {
                self.streak += 1;
            }
        }
        if crate::verification_watcher::streak_threshold().is_some_and(|n| self.streak >= n) {
            self.streak = 0;
            return Some(crate::verification_watcher::VERIFICATION_NUDGE_TEXT);
        }
        None
    }
}

/// A worker has no persistent task writer during its run. Its dispatches and
/// compaction snapshots share this list, never the parent's or a sibling's.
#[derive(Clone, Debug, Default)]
pub struct ChildTodos(Arc<Mutex<Progress>>);

impl ChildTodos {
    fn lock(&self) -> std::sync::MutexGuard<'_, Progress> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[must_use]
    pub fn replace(&self, items: Vec<Todo>) -> Option<&'static str> {
        let mut progress = self.lock();
        let nudge = progress.record_completions(&items);
        progress.items = items;
        nudge
    }

    pub fn reset_verification(&self) {
        self.lock().streak = 0;
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) enum TodoScope {
    #[default]
    Standalone,
    Session,
    Child(ChildTodos),
}

#[derive(Serialize, Deserialize)]
struct Claim {
    ticket: Uuid,
    owner: ExecutionOwner,
    goal_id: Uuid,
    spec: Uuid,
}

#[derive(Serialize, Deserialize)]
struct Outcome {
    turn: String,
    owner: ExecutionOwner,
    text: String,
}

#[derive(Serialize, Deserialize)]
struct State {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    collaboration: Option<crate::collaboration::Run>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    teamwork_receipts: Vec<Uuid>,
    version: u32,
    session_id: String,
    tasks: Tasks,
    #[serde(default, skip_serializing_if = "DecisionLedger::is_empty")]
    decisions: DecisionLedger,
    #[serde(default, skip_serializing_if = "StallTracker::is_default")]
    stall: StallTracker,
    #[serde(default, skip_serializing_if = "Work::is_default")]
    work: Work,
    progress: Option<Progress>,
    claim: Option<Claim>,
    outcomes: VecDeque<Outcome>,
    /// Where the last successful turn left the workspace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workspace: Option<Mark>,
    /// True after a committed workspace transitioned to an uncommitted state
    /// (such as an unborn orphan branch), so switching back to the prior commit
    /// still reports a workspace change.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    workspace_cleared: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    managed: Option<managed::Journal>,
}

impl State {
    fn decode(bytes: Option<&[u8]>, sid: &str) -> Result<Self, String> {
        let Some(bytes) = bytes else {
            return Ok(Self {
                version: 1,
                session_id: sid.into(),
                tasks: Tasks::default(),
                collaboration: None,
                teamwork_receipts: Vec::new(),
                decisions: DecisionLedger::default(),
                stall: StallTracker::default(),
                work: Work::default(),
                progress: None,
                claim: None,
                outcomes: VecDeque::new(),
                workspace: None,
                workspace_cleared: false,
                managed: None,
            });
        };
        let mut state: Self = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
        if !matches!(state.version, 1 | 2) {
            return Err(format!(
                "Unsupported session task version {}. Upgrade scode before editing this session.",
                state.version
            ));
        }
        // Older clients reject v2 rather than silently reinterpreting a
        // managed binding as a standalone goal eligible for continuation.
        if state.managed.is_some() && state.version != 2 {
            return Err("Session task identity or version mismatch".into());
        }
        if state.session_id != sid {
            return Err("Session task identity mismatch".into());
        }
        state.tasks.validate()?;
        if let Some(journal) = &state.managed {
            journal.validate(&state)?;
        }
        if state
            .progress
            .as_ref()
            .is_some_and(|p| p.goal_id != state.goal_id())
        {
            return Err("Session progress refers to a different goal".into());
        }
        if let Some(run) = &mut state.collaboration {
            run.stop_unreadable();
        }
        Ok(state)
    }

    fn goal_id(&self) -> Option<Uuid> {
        self.tasks.goal.as_ref().map(|g| g.id)
    }

    fn binding(&self) -> Option<(Uuid, Uuid)> {
        self.tasks.goal.as_ref().map(|g| (g.id, g.task_spec_ref))
    }

    fn view(&self) -> Value {
        json!({"goal":self.tasks.goal, "task": self.tasks.spec(), "proposed": self.tasks.proposal(),
            "plan_revision": self.tasks.plan.as_ref().map(|p|p.revision),
            "approval_revision": self.tasks.plan.as_ref().and_then(|p|p.approval_revision),
            "todos":self.progress.as_ref().map(|p| &p.items),
            "decisions": &self.decisions})
    }

    fn approve(&mut self, document: &str, revision: Uuid) -> Result<(), String> {
        if self.tasks.plan_document().as_deref() != Some(document) {
            return Err("Plan changed during review".into());
        }
        self.tasks.approve(revision)?;
        self.work.unreviewed_spec = None;
        Ok(())
    }

    fn apply(&mut self, command: Command) -> Result<(), String> {
        let previous = self.goal_id();
        let resumes = matches!(command, Command::Resume(_));
        let clears = matches!(command, Command::Clear);
        let user_spec = matches!(command, Command::Accept | Command::Edit(_));
        self.tasks.apply(command)?;
        if user_spec {
            self.work.unreviewed_spec = None;
        }
        if self.tasks.ready()
            && self
                .collaboration
                .as_ref()
                .is_some_and(crate::collaboration::Run::active)
        {
            return Err("Stop the active collaboration before resuming a goal".into());
        }
        if self.goal_id() != previous {
            let mut completed_todo_items = std::mem::take(&mut self.stall.completed_todo_items);
            if let Some(progress) = &self.progress {
                completed_todo_items.extend(
                    progress
                        .counted
                        .iter()
                        .map(|s| s.trim())
                        .chain(
                            progress
                                .items
                                .iter()
                                .filter(|t| t.status == TodoStatus::Completed)
                                .map(|t| t.content.trim()),
                        )
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                );
            }
            self.progress = Some(Progress {
                goal_id: self.goal_id(),
                ..Progress::default()
            });
            self.stall = StallTracker {
                completed_todo_items,
                ..StallTracker::default()
            };
            self.work = Work::default();
            self.outcomes.clear();
        } else if resumes {
            self.stall.reset_counters();
        }
        // What was found before the first goal belongs to that goal.
        if clears || (previous.is_some() && self.goal_id() != previous) {
            self.decisions = DecisionLedger::default();
        }
        Ok(())
    }
}

/// Read-only view of one transcript's tasks, independent of its writer lease.
#[derive(Clone)]
pub struct TaskReader {
    storage: Arc<snapshot::Snapshot>,
    sid: String,
}

#[derive(Clone)]
pub struct TaskStore {
    reader: TaskReader,
    workspace_override: bool,
    interactions: Arc<snapshot::Snapshot>,
    transcript: String,
    writer: Arc<SessionWriter>,
    /// Whose settings apply to this session, on whichever thread it runs.
    workspace: Option<PathBuf>,
}

impl std::fmt::Debug for TaskStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TaskStore")
            .field("sid", &self.reader.sid)
            .finish_non_exhaustive()
    }
}

impl Session {
    #[must_use]
    pub fn task_reader(&self) -> Option<TaskReader> {
        Some(TaskReader::new(self.sidecars()?, &self.session_id))
    }

    pub fn task_store(&self) -> Result<TaskStore, String> {
        let sidecars = self
            .sidecars()
            .ok_or("Goals require a persistent session")?;
        Ok(TaskStore {
            reader: TaskReader::new(sidecars, &self.session_id),
            interactions: Arc::clone(&sidecars.interactions),
            transcript: self
                .persistence_path()
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_default(),
            writer: self.persisted_writer()?,
            workspace_override: self.workspace_override(),
            workspace: self.workspace_root.clone(),
        })
    }

    pub fn task_store_if_present(&self) -> Result<Option<TaskStore>, String> {
        let Some(sidecars) = self.sidecars() else {
            return Ok(None);
        };
        if !sidecars.tasks.exists()? {
            return Ok(None);
        }
        self.task_store().map(Some)
    }

    /// Bind ACP progress to the registered session, including when the
    /// client has not negotiated the read-only task snapshot extension.
    pub fn bind_session_todos(&mut self) {
        self.todo_scope = TodoScope::Session;
    }

    #[must_use]
    pub fn session_todos_bound(&self) -> bool {
        matches!(self.todo_scope, TodoScope::Session)
    }

    #[must_use]
    pub fn with_child_todos(mut self) -> Self {
        self.todo_scope = TodoScope::Child(ChildTodos::default());
        self
    }

    pub(crate) fn child_todos(&self) -> Option<&ChildTodos> {
        match &self.todo_scope {
            TodoScope::Child(progress) => Some(progress),
            _ => None,
        }
    }

    fn workspace_override(&self) -> bool {
        matches!(self.todo_scope, TodoScope::Standalone)
            && std::env::var_os("SUDOCODE_TODO_STORE").is_some()
    }

    /// A workspace and its legacy file can belong to several concurrent
    /// sessions. Only the standalone CLI can opt into a workspace list.
    #[must_use]
    pub fn current_todos(&self) -> Vec<Todo> {
        if let Some(child) = self.child_todos() {
            return child.lock().items.clone();
        }
        if let Some(own) = self.own_todos() {
            return own.list();
        }
        if let Some(reader) = self.task_reader().filter(|_| !self.workspace_override()) {
            match reader.read() {
                Ok(state) => {
                    if let Some(progress) = state.progress {
                        return progress.items;
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, "could not load session progress");
                    return Vec::new();
                }
            }
        }
        if self.session_todos_bound() {
            return Vec::new();
        }
        TodoStore::open(&self.fs_handle()).list()
    }

    /// Persistent decision ledger (confirmed / rejected hypotheses / unverified).
    #[must_use]
    pub fn current_decisions(&self) -> DecisionLedger {
        let Some(path) = self.persistence_path() else {
            return DecisionLedger::default();
        };
        let fs = self.fs_handle();
        let path = storage_path(path);
        match snapshot::inspect(fs.as_ref(), &path.to_string_lossy())
            .and_then(|(bytes, _)| State::decode(bytes.as_deref(), &self.session_id))
        {
            Ok(state) => state.decisions,
            Err(error) => {
                tracing::warn!(%error, "could not load session decisions");
                DecisionLedger::default()
            }
        }
    }
}

impl TaskReader {
    pub(crate) fn new(sidecars: &snapshot::Sidecars, sid: &str) -> Self {
        Self {
            storage: Arc::clone(&sidecars.tasks),
            sid: sid.to_owned(),
        }
    }

/// How a session settled a peer offer.
pub(crate) enum Intake {
    Settled(String),
    Declined(&'static str),
}

impl TaskStore {
    pub(crate) fn workspace(&self) -> Option<&Path> {
        self.workspace.as_deref()
    }

    pub(crate) fn collaboration_fs(&self) -> &dyn FsBackend {
        self.reader.storage.fs.as_ref()
    }

    pub(crate) fn transcript(&self) -> &Path {
        Path::new(&self.transcript)
    }

    pub(crate) fn collaboration_sid(&self) -> &str {
        &self.reader.sid
    }

    pub(crate) fn assignment_owner(&self) -> AssignmentOwner {
        AssignmentOwner {
            sid: self.reader.sid.clone(),
            transcript: self.transcript.clone(),
        }
    }

    pub(crate) fn owner_exists(&self, owner: &AssignmentOwner) -> Result<bool, String> {
        self.reader
            .storage
            .fs
            .exists(&owner.transcript)
            .map_err(|e| e.to_string())
    }

    /// Whether another session still needs peer events for `run`. A deleted
    /// session, or one that finished or abandoned the run, does not.
    pub(crate) fn owner_awaits(&self, owner: &AssignmentOwner, run: Uuid) -> Result<bool, String> {
        if !self.owner_exists(owner)? {
            return Ok(false);
        }
        let path = storage_path(Path::new(&owner.transcript));
        let (bytes, _) = snapshot::inspect(self.reader.storage.fs.as_ref(), &path.to_string_lossy())?;
        Ok(State::decode(bytes.as_deref(), &owner.sid)?
            .collaboration
            .is_some_and(|current| current.id == run && current.busy()))
    }

    pub(crate) fn collaboration_owner(&self) -> Result<ExecutionOwner, String> {
        self.writer.execution_owner()
    }

    pub(crate) fn check_collaboration_owner(
        &self,
        owner: &ExecutionOwner,
        terminal_cleanup: bool,
    ) -> Result<(), String> {
        let state = self.writer.execution_owner_state(Some(owner))?;
        if (terminal_cleanup && state != ExecutionOwnerState::Live)
            || matches!(
                state,
                ExecutionOwnerState::Current | ExecutionOwnerState::Retired
            )
            || (state == ExecutionOwnerState::Unverified
                && self.writer.execution_owner_state(None)? == ExecutionOwnerState::Retired)
        {
            return Ok(());
        }
        Err("Another session owns this collaboration or its execution is unconfirmed".into())
    }

    /// Whether `owner` is another session that still runs.
    pub(crate) fn is_live(&self, owner: &ExecutionOwner) -> bool {
        self.writer.execution_owner_state(Some(owner)) == Ok(ExecutionOwnerState::Live)
    }

    pub(crate) fn collaboration_owner_retired(
        &self,
        owner: Option<&ExecutionOwner>,
    ) -> Result<bool, String> {
        Ok(self.writer.execution_owner_state(owner)? == ExecutionOwnerState::Retired)
    }

    fn read(&self) -> Result<State, String> {
        // Some backends have no conditional write support. Ordinary turns
        // with no task state must remain usable on those backends.
        if !self.storage.fs.fenced_locks() && !self.storage.exists()? {
            return State::decode(None, &self.sid);
        }
        let state = State::decode(self.storage.inspect()?.0.as_deref(), &self.sid)?;
        if state.managed.is_some() {
            return Err(managed::REQUIRED.into());
        }
        Ok(state)
    }

    /// One validated revision for the host. Never expose claims, outcomes or
    /// unrelated session history. A standalone plan can have its own spec.
    pub fn snapshot(&self) -> Result<Value, String> {
        let state = self.read()?;
        let mut view = state.view();
        let tasks = &state.tasks;
        view["plan"] = json!(tasks.plan);
        if let Some(plan) = &tasks.plan {
            if Some(plan.task_spec_ref) != tasks.goal.as_ref().map(|g| g.task_spec_ref) {
                view["plan_task"] = json!(tasks.plan_spec());
            }
        }
        Ok(view)
    }
}

impl TaskStore {
    fn change<T>(&self, apply: impl FnOnce(&mut State) -> Result<T, String>) -> Result<T, String> {
        let guard = self.writer.write()?;
        let (bytes, version) = self.reader.storage.read(&guard)?;
        let mut state = State::decode(bytes.as_deref(), &self.reader.sid)?;
        if self.writer.managed_goal.get().is_some() || state.managed.is_some() {
            return Err(managed::REQUIRED.into());
        }
        let value = apply(&mut state)?;
        // An event without a snapshot that refers to it has no effect. The other
        // way round, the snapshot would refer to an event that does not exist.
        if let Some(run) = &mut state.collaboration {
            run.save_events(self.reader.storage.fs.as_ref(), self.transcript())?;
        }
        // A v1 writer would silently drop the run and its delivery receipts.
        if state.collaboration.is_some() || !state.teamwork_receipts.is_empty() {
            state.version = 2;
        }
        self.commit(
            &state,
            &guard,
            &version,
            bytes.as_deref(),
            snapshot::MAX_BYTES,
        )?;
        Ok(value)
    }

    fn commit(
        &self,
        state: &State,
        guard: &crate::session_writer::SessionWriteGuard<'_>,
        version: &snapshot::Version,
        previous: Option<&[u8]>,
        limit: usize,
    ) -> Result<Vec<u8>, String> {
        state.tasks.validate()?;
        let bytes = serde_json::to_vec(state).map_err(|e| e.to_string())?;
        if previous != Some(&bytes) {
            if bytes.len() > limit {
                return Err("Session tasks exceed the storage limit".into());
            }
            self.reader.storage.write(version, &bytes, guard)?;
        }
        Ok(bytes)
    }

    fn dispatch<T>(
        &self,
        command: Command,
        project: impl FnOnce(&State) -> T,
    ) -> Result<T, String> {
        if self.writer.managed_goal.get().is_some() {
            return Err(managed::REQUIRED.into());
        }
        if matches!(command, Command::Get) {
            return Ok(project(&self.reader.read()?));
        }
        let command = self.with_default_budget(command);
        let (result, completed) = self.change(|state| {
            let complete = |state: &State| {
                let goal = state.tasks.goal.as_ref();
                goal.filter(|goal| goal.status == Status::Complete).cloned()
            };
            let before = complete(state);
            state.apply(command)?;
            let completed = complete(state).filter(|_| before.is_none());
            Ok((project(state), completed))
        })?;
        if let Some(goal) = completed {
            crate::run_ledger::record_goal_outcome(&self.reader.sid, &goal, None);
        }
        Ok(result)
    }

    fn with_default_budget(&self, command: Command) -> Command {
        match command {
            Command::Create(spec, budget) => {
                let default = DEFAULT_GOAL_BUDGET.get(self.workspace());
                Command::Create(spec, budget.merge_over(&default.unwrap_or_default()))
            }
            other => other,
        }
    }

    /// Keep receipt identity after a later run replaces the visible task slot.
    /// Commit it atomically with intake, so a crash before the commit is retryable.
    /// An error is retried. An offer this session cannot take is `Declined`.
    pub(crate) fn receive_offer(
        &self,
        id: Uuid,
        apply: impl FnOnce(&mut Option<crate::collaboration::Run>) -> Result<Intake, String>,
    ) -> Result<Intake, String> {
        self.change(|state| {
            if state.teamwork_receipts.contains(&id) {
                return Ok(Intake::Settled("Duplicate teamwork offer".into()));
            }
            if state.tasks.ready() {
                return Ok(Intake::Declined("Session has an active goal"));
            }
            if state.teamwork_receipts.len() >= 4096 {
                return Ok(Intake::Declined("Session assignment limit reached"));
            }
            let message = apply(&mut state.collaboration)?;
            if state.collaboration.as_ref().is_some_and(|run| run.id == id) {
                state.teamwork_receipts.push(id);
            }
            Ok(message)
        })
    }

    pub(crate) fn sid(&self) -> &str {
        &self.sid
    }

    pub(crate) fn update_run<T>(
        &self,
        f: impl FnOnce(&mut Option<crate::collaboration::Run>) -> Result<T, String>,
    ) -> Result<T, String> {
        let mut unsaved = Vec::new();
        let result = self.change(|state| {
            if let Some(run) = &mut state.collaboration {
                unsaved = run.settle_unsaved();
            }
            let result = f(&mut state.collaboration)?;
            if state.tasks.ready()
                && state
                    .collaboration
                    .as_ref()
                    .is_some_and(crate::collaboration::Run::active)
            {
                return Err("Pause the active goal before starting collaboration".into());
            }
            Ok(result)
        });
        if result.is_err() {
            crate::collaboration::remember(self, unsaved);
        }
        result
    }

    pub fn collaboration(&self) -> Result<Option<crate::collaboration::Run>, String> {
        Ok(self.read()?.collaboration)
    }

    pub fn command(&self, command: Command) -> Result<Value, String> {
        self.dispatch(command, State::view)
    }

    pub fn slash(&self, args: &str) -> Result<String, String> {
        self.dispatch(Command::parse(args)?, |state| {
            let (Some(goal), Some(spec)) = (&state.tasks.goal, state.tasks.spec()) else {
                return "No goal. Use /goal <objective> to start one.".into();
            };
            let mut result = format!(
                "Goal · {} · {} turns · {} tokens · {}\n{}",
                json!(goal.status).as_str().unwrap_or_default(),
                goal.usage.turns,
                goal.usage.tokens,
                goal::format_duration_ms(goal.usage.elapsed_ms),
                spec.markdown()
            );
            let _ = write!(result, "\n{}", spec.required_checks_line());
            if let Some(budget) = goal.budget.format_limits(&goal.usage) {
                let _ = write!(result, "\nBudget · {budget}");
            }
            if let Some(reason) = &goal.reason {
                let _ = write!(result, "\n{reason}");
            }
            if let Some(proposed) = state.tasks.proposal() {
                let _ = write!(
                    result,
                    "\nProposed change · /goal accept or /goal reject\n{}\n{}",
                    proposed.markdown(),
                    proposed.required_checks_line()
                );
            }
            if let Some(decisions) = state.decisions.render_lines() {
                let _ = write!(result, "\n{decisions}");
            }
            result
        })
    }

    /// Only one contender may commit a ticket. An interrupted owner never
    /// authorizes another process to repeat work with unknown side effects.
    pub fn continuation(&self) -> Result<Option<crate::turn_input::TurnInput>, String> {
        let Some(ticket) = self.claim()? else {
            return Ok(None);
        };
        let nudge = self.read().is_ok_and(|state| state.stall.needs_nudge());
        let mut text = String::from(
            "<system-reminder>Automatic goal continuation. Check the current goal, previous work and new user direction. Make concrete progress on the next unfinished step. Verify existing results before repeating an action. If finished, run the checks on the final files, then mark complete with the commands that passed in checks. If awaiting a decision or background result, yield. After three attempts at the same external blocker, report it with update_goal.</system-reminder>",
        );
        if nudge {
            text.push_str("\n<system-reminder>Stall warning: repeated failures without file changes, newly completed todos, or decision-ledger evidence. Record the rejected hypothesis via TodoWrite(decisions), change your approach, or call update_goal(status=\"blocked\", reason=...). The fourth such turn without progress in between stops this goal as stalled.</system-reminder>");
        }
        Ok(Some(crate::turn_input::TurnInput {
            id: u64::MAX,
            text,
            display: String::new(),
            source: crate::turn_input::InputSource::Goal(ticket),
            pasted: Vec::new(),
            brings: None,
            attachments: Vec::new(),
        }))
    }

    fn claim(&self) -> Result<Option<Uuid>, String> {
        if self.writer.managed_goal.get().is_some() {
            return Ok(None);
        }
        let current = self.reader.read()?;
        if !current.tasks.ready() {
            return Ok(None);
        }
        self.change(|state| {
            if !state.tasks.ready() { return Ok(None); }
            if let Some(claim) = &state.claim {
                let owner = self.writer.execution_owner_state(Some(&claim.owner))?;
                let retired = owner == ExecutionOwnerState::Retired
                    || (owner == ExecutionOwnerState::Unverified
                        && self.writer.execution_owner_state(None)? == ExecutionOwnerState::Retired);
                if retired {
                    state.claim = None;
                    state.tasks.apply(Command::Set(Status::Paused, Some("Previous continuation ended unexpectedly. Check its work before /goal resume.".into())))?;
                }
                return Ok(None);
            }
            if crate::session_interactions::needs_attention(&self.interactions, &self.reader.sid)? {
                return Ok(None);
            }
            let goal = state.tasks.goal.as_ref().ok_or("Missing goal")?;
            let ticket = Uuid::new_v4();
            state.claim = Some(Claim { ticket, owner: self.writer.execution_owner()?, goal_id: goal.id, spec: goal.task_spec_ref });
            Ok(Some(ticket))
        })
    }

    pub fn release(&self, ticket: Uuid) -> Result<(), String> {
        self.retire(ticket, false)
    }

    /// A preflight error can end a turn before the runtime sees its ticket.
    /// Never replay uncertain work automatically.
    pub fn retire(&self, ticket: Uuid, failed: bool) -> Result<(), String> {
        self.change(|state| {
            let owner = self.writer.execution_owner()?;
            let Some(claim) = state
                .claim
                .as_ref()
                .filter(|c| c.ticket == ticket && c.owner == owner)
            else {
                return Ok(());
            };
            if failed && state.tasks.ready() && state.binding() == Some((claim.goal_id, claim.spec))
            {
                state.tasks.apply(Command::Set(
                    Status::Paused,
                    Some(
                        "Continuation failed. Check the previous turn before /goal resume.".into(),
                    ),
                ))?;
            }
            state.claim = None;
            Ok(())
        })
    }

    pub fn plan_spec(&self, document: &str, revision: Uuid) -> Result<TaskSpec, String> {
        let tasks = self.reader.read()?.tasks;
        if tasks.plan.as_ref().is_none_or(|p| p.revision != revision)
            || tasks.plan_document().as_deref() != Some(document)
        {
            return Err("Plan revision changed during review".into());
        }
        tasks
            .plan_spec()
            .cloned()
            .ok_or_else(|| "Task definition missing".into())
    }

    pub fn approve(&self, document: &str, revision: Uuid) -> Result<(), String> {
        self.change(|state| state.approve(document, revision))
    }
}

/// Return value of [`TaskTurn::update_todos_and_decisions`].
pub type TodosUpdate = (Option<DecisionLedger>, Option<&'static str>);

/// All concurrent tools in a turn use the same goal identity. A replacement in
/// another context cannot redirect a late tool result to the new task.
#[derive(Clone, Debug)]
pub struct TaskTurn {
    pub collaboration: Option<crate::collaboration::Binding>,
    pub store: TaskStore,
    /// The decision ledger when the turn began.
    pub decisions: Option<String>,
    bound: Arc<Mutex<Option<(Uuid, Uuid)>>>,
    ticket: Option<Uuid>,
    started_with: Option<Uuid>,
    /// The workspace when the turn began.
    workspace: Option<Mark>,
    active: bool,
    /// The model ended the goal during this turn. `finish` reports it once the
    /// turn's usage is counted.
    ended: Arc<AtomicBool>,
    /// Loading the session stopped its run, and the user has to know.
    pub(crate) stopped_run: bool,
    /// The run of which this turn tells the model that the user stopped it.
    stop_told: Option<Uuid>,
    managed_dispatch: Option<String>,
}

impl TaskTurn {
    pub fn begin(store: TaskStore, ticket: Option<Uuid>) -> Result<(Self, Option<String>), String> {
        Self::begin_with_prompt(store, ticket, "")
    }

    pub(crate) fn begin_with_prompt(
        store: TaskStore,
        ticket: Option<Uuid>,
        prompt: &str,
    ) -> Result<(Self, Option<String>), String> {
        let (mut state, managed_dispatch) = if store.writer.managed_goal.get().is_some() {
            if ticket.is_some() || prompt.is_empty() {
                return Err(managed::REQUIRED.into());
            }
            let (state, dispatch) = store.start_managed(prompt)?;
            (state, Some(dispatch))
        } else {
            (store.reader.read()?, None)
        };
        let owner = store.writer.execution_owner()?;
        if let Some(run) = &mut state.collaboration {
            run.recover_ended(&owner, &store);
        }
        if let Some(ticket) = ticket {
            if !state.tasks.ready()
                || !state.claim.as_ref().is_some_and(|claim| {
                    claim.ticket == ticket
                        && claim.owner == owner
                        && state.goal_id() == Some(claim.goal_id)
                        && state
                            .tasks
                            .goal
                            .as_ref()
                            .is_some_and(|g| g.task_spec_ref == claim.spec)
                })
            {
                return Err("Goal continuation superseded".into());
            }
        }
        if state.tasks.ready()
            && (state.stall.new_finding || !state.stall.turn_completed_todos.is_empty())
        {
            store.change(|s| {
                s.stall.clear_turn_progress();
                Ok(())
            })?;
            state.stall.clear_turn_progress();
        }
        let collaboration = state
            .collaboration
            .as_ref()
            .filter(|run| run.running_in(store.workspace()));
        let root = store.fs.host_workspace_root();
        let workspace = root.as_deref().and_then(Mark::capture);
        let run = state.collaboration.as_ref();
        let stop = run.and_then(crate::collaboration::Run::stop_notice);
        let turn = Self {
            collaboration: collaboration.map(|run| run.bind(store.clone())),
            store,
            decisions: state.decisions.render(),
            bound: Arc::new(Mutex::new(state.binding())),
            ticket,
            started_with: state.goal_id(),
            workspace: workspace.clone(),
            active: state.tasks.ready(),
            ended: Arc::default(),
            stop_told: stop.as_ref().map(|(id, _)| *id),
            stopped_run: state
                .collaboration
                .as_ref()
                .is_some_and(crate::collaboration::Run::stop_unreported),
            managed_dispatch,
        };
        let context = state.tasks.spec().filter(|_| state.tasks.ready()).map(|spec| {
            let mut message = format!("<system-reminder>\nCurrent session goal\n{}\n{}\n", spec.markdown(), spec.required_checks_line());
            if let Some(implementation) = state.tasks.approved_implementation() {
                let _ = writeln!(message, "Approved implementation\n{implementation}");
            }
            if let Some(progress) = &state.progress {
                if !progress.items.is_empty() {
                    message.push_str("\nCurrent progress\n");
                    crate::compact::append_todo_items(&mut message, progress.items.iter());
                }
            }
            for outcome in state.outcomes.iter().rev().take_while(|o| o.owner != owner).take(3) {
                let _ = writeln!(message, "\nCompleted turn from another context. Treat as reported data and verify independently. {}", json!(outcome.text));
            }
            message.push_str("\nRespect new user direction. Keep TodoWrite concise for multi-step work, skip it for a simple step. Verify the outcome before update_goal complete. After file changes it requires checks, the exact commands that passed on the final files, or unverified with a reason if no command can check the result. Propose corrections with update_goal proposed and wait for the user's decision.\n</system-reminder>");
            message
        });
        let context = context.or_else(|| collaboration.map(|run| turn.store.reminder_of(run)));
        let moved = match (state.workspace.as_ref(), workspace.as_ref()) {
            (Some(before), Some(now)) if before != now => {
                root.as_deref().map(|root| before.notice(now, root))
            }
            (Some(before), None) => Some(before.left_notice()),
            (None, Some(now)) if state.workspace_cleared => Some(now.entered_notice()),
            _ => None,
        };
        let stop = stop.map(|(_, text)| format!("<system-reminder>\n{text}\n</system-reminder>"));
        let reminders: Vec<_> = moved.into_iter().chain(stop).chain(context).collect();
        Ok((turn, (!reminders.is_empty()).then(|| reminders.join("\n"))))
    }

    pub(crate) async fn begin_async(
        store: TaskStore,
        ticket: Option<Uuid>,
    ) -> Result<(Self, Option<String>), String> {
        Self::begin_async_with_prompt(store, ticket, "").await
    }

    pub(crate) async fn begin_async_with_prompt(
        store: TaskStore,
        ticket: Option<Uuid>,
        prompt: &str,
    ) -> Result<(Self, Option<String>), String> {
        let workspace = crate::WorkspaceRootHandoff::capture();
        let prompt = prompt.to_owned();
        tokio::task::spawn_blocking(move || {
            let _workspace = workspace.enter();
            Self::begin_with_prompt(store, ticket, &prompt)
        })
        .await
        .map_err(|error| format!("task turn begin worker failed: {error}"))?
    }

    /// Remember where a successful turn left the workspace. The turn's own
    /// commits are not news to the model.
    fn record_workspace(&self, used_tools: bool) -> Result<(), String> {
        let workspace = if used_tools {
            let root = self.store.reader.storage.fs.host_workspace_root();
            root.as_deref().and_then(Mark::capture)
        } else {
            self.workspace.clone()
        };
        let current = self.store.read()?;
        if workspace.is_none() {
            if current.workspace.is_none() {
                return Ok(());
            }
            return self.store.change(|state| {
                if state.workspace.take().is_some() {
                    state.workspace_cleared = true;
                }
                Ok(())
            });
        }
        if current.workspace == workspace && !current.workspace_cleared {
            return Ok(());
        }
        self.store.change(|state| {
            state.workspace = workspace;
            state.workspace_cleared = false;
            Ok(())
        })
    }

    fn change<T>(&self, f: impl FnOnce(&mut State) -> Result<T, String>) -> Result<T, String> {
        let mut bound = self.bound.lock().map_err(|_| "Task turn poisoned")?;
        let apply = |state: &mut State| {
            if state.binding() != *bound {
                return Err(
                    "The session goal changed. Read the current goal before continuing.".into(),
                );
            }
            Ok((f(state)?, state.binding()))
        };
        let (result, id) = if let Some(id) = &self.managed_dispatch {
            self.store.managed_turn(id, apply)?
        } else {
            self.store.change(apply)?
        };
        *bound = id;
        Ok(result)
    }

    pub fn tool(
        &self,
        name: &str,
        input: &Value,
        fs: &dyn FsBackend,
        tasks: Option<&BackgroundTasks>,
    ) -> Result<Value, String> {
        let mut command = Command::tool(name, input)?;
        if self.managed_dispatch.is_some() {
            command = managed::model_command(command)?;
        } else if matches!(command, Command::Get) {
            return self.store.command(command);
        }
        // Nobody reviews this text, unlike a task that the user writes or accepts.
        if let Command::Create(spec, _) = &command {
            check_required(spec)?;
        }
        let command = self.store.with_default_budget(command);
        let proof = match &command {
            Command::Complete(claim) if self.store.reader.read()?.tasks.ready() => {
                Some(self.prove(claim, fs, tasks)?)
            }
            _ => None,
        };
        let (view, status, replaced) = self.change(|state| {
            if !matches!(command, Command::Create(..) | Command::Get) && !state.tasks.ready() {
                return Err("Only the user can resume a paused or pending goal".into());
            }
            let before = state.tasks.goal.clone();
            if matches!(command, Command::Complete(_)) {
                let proof = proof.filter(|proof| proof.covers(state)).ok_or(
                    "The task or its files changed during this call. The goal stays active. Complete it again.",
                )?;
                state.apply(Command::Set(Status::Complete, proof.note))?;
                if let Some(goal) = &mut state.tasks.goal {
                    goal.checked = proof.checked;
                }
            } else {
                let created_by_model = matches!(command, Command::Create(..));
                state.apply(command)?;
                if created_by_model {
                    state.work.unreviewed_spec =
                        state.tasks.goal.as_ref().map(|goal| goal.task_spec_ref);
                }
            }
            let replaced = before.filter(|goal| state.goal_id() != Some(goal.id));
            let status = state.tasks.goal.as_ref().map(|g| g.status);
            Ok((state.view(), status, replaced))
        })?;
        // `finish` sees only the new goal, so a goal that ended earlier in this
        // turn is recorded here.
        if let Some(goal) = replaced.filter(|_| self.ended.load(Ordering::Acquire)) {
            crate::run_ledger::record_goal_outcome(&self.store.reader.sid, &goal, None);
        }
        self.ended.store(
            status.is_some_and(|status| status != Status::Active),
            Ordering::Release,
        );
        Ok(view)
    }

    pub fn draft(
        &self,
        patch: &TaskSpec,
        body: &str,
        legacy: bool,
    ) -> Result<(String, Uuid), String> {
        if self.managed_dispatch.is_some() {
            return Err(managed::REQUIRED.into());
        }
        self.change(|state| {
            state.tasks.draft(patch, body, legacy)?;
            let plan = state.tasks.plan.as_ref().ok_or("Draft missing")?;
            Ok((
                state
                    .tasks
                    .plan_document()
                    .ok_or("Task definition missing")?,
                plan.revision,
            ))
        })
    }

    pub fn approve(&self, document: &str, revision: Uuid) -> Result<(), String> {
        self.change(|state| state.approve(document, revision))
    }

    #[must_use]
    pub fn has_goal_or_collaboration(&self) -> bool {
        self.active || self.collaboration.is_some()
    }

    pub fn todos(&self, items: Vec<Todo>) -> Result<Option<&'static str>, String> {
        self.update_todos_and_decisions(Some(items), None)
            .map(|(_, nudge)| nudge)
            .map_err(|error| error.to_string())
    }

    pub fn update_todos_and_decisions(
        &self,
        items: Option<Vec<Todo>>,
        patch: Option<DecisionPatch>,
    ) -> Result<TodosUpdate, crate::ToolError> {
        let mut invalid = false;
        let update = self.change(|state| {
            let mut nudge = None;
            let goal_ready = state.tasks.ready();
            if let Some(items) = items {
                let goal_id = state.goal_id();
                let progress = state.progress.get_or_insert_with(|| Progress {
                    goal_id,
                    ..Progress::default()
                });
                let use_override = self.store.workspace_override;
                for existing in progress
                    .counted
                    .iter()
                    .map(|s| s.trim())
                    .chain(
                        progress
                            .items
                            .iter()
                            .filter(|t| t.status == TodoStatus::Completed)
                            .map(|t| t.content.trim()),
                    )
                    .filter(|s| !s.is_empty())
                {
                    state.stall.completed_todo_items.insert(existing.to_owned());
                }
                if use_override {
                    for existing in TodoStore::open(&self.store.reader.storage.fs)
                        .list()
                        .iter()
                        .filter(|t| t.status == TodoStatus::Completed)
                    {
                        let key = existing.content.trim();
                        if !key.is_empty() {
                            state.stall.completed_todo_items.insert(key.to_owned());
                        }
                    }
                }
                for item in &items {
                    if item.status == TodoStatus::Completed
                        && progress.counted.insert(item.content.clone())
                    {
                        progress.streak += 1;
                    }
                    let key = item.content.trim();
                    if !key.is_empty() {
                        if item.status == TodoStatus::Completed {
                            if state.stall.completed_todo_items.insert(key.to_owned()) && goal_ready
                            {
                                state.stall.turn_completed_todos.insert(key.to_owned());
                            }
                        } else {
                            state.stall.turn_completed_todos.remove(key);
                        }
                    }
                }
                if use_override {
                    // A standalone invocation may temporarily redirect its writes.
                    // Leave any existing session list intact for the next resume.
                    let _ = TodoStore::open(&self.store.reader.storage.fs).set(items);
                } else {
                    progress.items = items;
                }
                if crate::verification_watcher::streak_threshold()
                    .is_some_and(|n| progress.streak >= n)
                {
                    progress.streak = 0;
                    nudge = Some(crate::verification_watcher::VERIFICATION_NUDGE_TEXT);
                }
            }
            let decisions = patch
                .map(|patch| {
                    let finding = state
                        .decisions
                        .apply_patch(patch)
                        .inspect_err(|_| invalid = true)?;
                    if goal_ready {
                        state.stall.new_finding |= finding;
                    }
                    Ok::<_, String>(state.decisions.clone())
                })
                .transpose()?;
            Ok((decisions, nudge))
        });
        update.map_err(|error| {
            if invalid {
                crate::ToolError::invalid_input(error)
            } else {
                crate::ToolError::new(error)
            }
        })
    }

    pub fn reset_verification(&self) -> Result<(), String> {
        self.change(|state| {
            if let Some(progress) = &mut state.progress {
                progress.streak = 0;
            }
            Ok(())
        })
    }

    /// Count the turn and decide whether automatic turns continue. Returns the
    /// goal when they stopped with this turn, so the engine can say so.
    pub fn finish(
        &self,
        id: &str,
        summary: Option<&TurnSummary>,
        elapsed_ms: u64,
    ) -> Result<Option<GoalStopped>, String> {
        if let Some(summary) = summary.filter(|summary| !summary.cancelled) {
            if let Err(error) = self.record_workspace(!summary.tool_results.is_empty()) {
                tracing::warn!(%error, "could not record the workspace commit");
            }
            let told = self.stop_told.map(|run| self.store.stop_told(run));
            if let Some(Err(error)) = told {
                tracing::warn!(%error, "the model learns again that the run was stopped");
            }
        }
        self.finish_goal(id, summary, elapsed_ms)
    }

    pub(crate) async fn finish_async(
        &self,
        id: &str,
        summary: Option<&TurnSummary>,
        elapsed_ms: u64,
    ) -> Result<Option<GoalStopped>, String> {
        if let Some(summary) = summary.filter(|summary| !summary.cancelled) {
            let used_tools = !summary.tool_results.is_empty();
            let turn = self.clone();
            let workspace = crate::WorkspaceRootHandoff::capture();
            let recorded = tokio::task::spawn_blocking(move || {
                let _workspace = workspace.enter();
                turn.record_workspace(used_tools)
            })
            .await
            .unwrap_or_else(|error| Err(format!("workspace mark worker failed: {error}")));
            if let Err(error) = recorded {
                tracing::warn!(%error, "could not record the workspace commit");
            }
            let told = self.stop_told.map(|run| self.store.stop_told(run));
            if let Some(Err(error)) = told {
                tracing::warn!(%error, "the model learns again that the run was stopped");
            }
        }
        self.finish_goal(id, summary, elapsed_ms)
    }

    fn finish_goal(
        &self,
        id: &str,
        summary: Option<&TurnSummary>,
        elapsed_ms: u64,
    ) -> Result<Option<GoalStopped>, String> {
        if let Some(dispatch) = &self.managed_dispatch {
            self.store
                .finish_managed_turn(dispatch, summary, elapsed_ms)?;
            return Ok(None);
        }
        let bound = *self.bound.lock().map_err(|_| "Task turn poisoned")?;
        if self.ticket.is_none()
            && (bound.is_none() || (!self.active && self.started_with == bound.map(|(id, _)| id)))
        {
            return Ok(None);
        }
        let ended = self.ended.load(Ordering::Acquire);
        let stopped = self.store.change(|state| {
            if let Some(ticket) = self.ticket {
                if state.claim.as_ref().is_none_or(|c| c.ticket != ticket) {
                    return Ok(None);
                }
                state.claim = None;
            }
            if state.binding() != bound || state.outcomes.iter().any(|o| o.turn == id) {
                return Ok(None);
            }
            let Some(goal) = state.tasks.goal.as_mut() else {
                return Ok(None);
            };
            if let Some(summary) = summary {
                goal.usage.turns = goal.usage.turns.saturating_add(1);
                goal.usage.tokens = goal
                    .usage
                    .tokens
                    .saturating_add(u64::from(summary.turn_usage.total_tokens()));
                goal.usage.elapsed_ms = goal.usage.elapsed_ms.saturating_add(elapsed_ms);
            }
            let was_active = goal.status == Status::Active;
            let mut cause = None;
            let finished = summary.filter(|summary| !summary.cancelled);
            if let Some(summary) = finished {
                let mut facts = TurnFacts::collect(summary, &mut state.stall.failing_calls);
                let new_finding = std::mem::take(&mut state.stall.new_finding);
                let new_todos = !std::mem::take(&mut state.stall.turn_completed_todos).is_empty();
                facts.progress |= new_finding || new_todos;
                if was_active {
                    let idle = self.ticket.is_some() && summary.tool_results.is_empty();
                    if let Some((status, stop, reason)) =
                        judge(goal, &mut state.stall, &facts, idle)
                    {
                        goal.status = status;
                        goal.reason = Some(reason);
                        cause = Some(stop);
                    }
                }
            } else {
                state.stall.clear_turn_progress();
                if was_active {
                    goal.status = Status::Paused;
                    goal.reason = Some(
                        "Turn failed or was interrupted. Use /goal resume to continue.".into(),
                    );
                }
            }
            let stopped = ((was_active || ended) && goal.status != Status::Active)
                .then(|| (goal.clone(), cause));
            if let Some(summary) = finished {
                state.outcomes.push_back(Outcome {
                    turn: id.into(),
                    owner: self.store.writer.execution_owner()?,
                    text: outcome_text(summary),
                });
                while state.outcomes.len() > 8 {
                    state.outcomes.pop_front();
                }
            }
            Ok(stopped)
        })?;
        Ok(stopped.map(|(goal, cause)| {
            // A paused goal has no outcome yet.
            if goal.status != Status::Paused {
                crate::run_ledger::record_goal_outcome(&self.store.sid, &goal, cause);
            }
            GoalStopped {
                status: goal.status,
                reason: goal.reason,
                usage: goal.usage,
                budget: goal.budget,
            }
        }))
    }
}

/// The start of the turn's last message, for other contexts of the same goal.
fn outcome_text(summary: &TurnSummary) -> String {
    summary
        .assistant_messages
        .last()
        .into_iter()
        .flat_map(|message| &message.blocks)
        .filter_map(|block| match block {
            crate::ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .flat_map(str::chars)
        .take(1024)
        .collect()
}

/// Decide whether an active goal stops after this turn.
fn judge(
    goal: &mut goal::Goal,
    stall: &mut StallTracker,
    facts: &TurnFacts,
    idle: bool,
) -> Option<(Status, StopCause, String)> {
    // The same broken environment twice in a row needs a person, not a retry.
    // Progress in between can be the repair, such as a fix for a command that hangs.
    let environment = || {
        facts
            .failures
            .iter()
            .filter(|failure| failure.kind == Some(crate::ToolFailureKind::Environment))
    };
    let repeated = environment()
        .find(|failure| stall.last_environment.contains(&failure.fingerprint()))
        .map(|failure| (failure.tool.clone(), failure.detail.clone()));
    stall.last_environment = environment().map(FailedCall::fingerprint).collect();
    if let Some((tool, detail)) = repeated.filter(|_| !facts.progress) {
        return Some((
            Status::Blocked,
            StopCause::RepeatedEnvironmentFailure,
            format!(
                "Repeated environment failure in `{tool}`: {detail}. Fix the environment before /goal resume."
            ),
        ));
    }
    if idle {
        goal.stalled_turns = goal.stalled_turns.saturating_add(1);
        if goal.stalled_turns >= 3 {
            return Some((
                Status::Stalled,
                StopCause::NoToolCalls,
                "Three continuations without observable progress. Review and /goal resume.".into(),
            ));
        }
    } else {
        goal.stalled_turns = 0;
    }
    if facts.progress {
        stall.no_progress_turns = 0;
        stall.last_failures.clear();
    } else if !facts.failures.is_empty() {
        let failures: Vec<_> = facts.failures.iter().map(FailedCall::fingerprint).collect();
        let repeats = failures
            .iter()
            .any(|failure| stall.last_failures.contains(failure));
        stall.no_progress_turns = if repeats {
            stall.no_progress_turns.saturating_add(1)
        } else {
            1
        };
        stall.last_failures = failures;
        if stall.no_progress_turns >= STALL_TURNS {
            return Some((
                Status::Stalled,
                StopCause::RepeatedFailure,
                "Four turns with repeated failures and no observable progress. Review and /goal resume."
                    .into(),
            ));
        }
    }
    let (limit, reason) = goal.budget.exceeded(&goal.usage)?;
    Some((Status::BudgetExhausted, limit.into(), reason))
}
