//! Local, bounded, append-only record of how runs fail: tool failure kinds, goal
//! outcomes and collaboration rework. `scode run stats` reads it.
//!
//! It never leaves this machine, never fails a turn, and holds no commands,
//! paths, file contents or reason text.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use telemetry::{JsonlFile, Rotation};

use crate::session_tasks::StopCause;

/// A full file becomes the rotated one, so two files bound the record.
pub const MAX_LEDGER_BYTES: u64 = 512 * 1024;
const MAX_TOOL_NAME: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunLedgerEntry {
    pub at_unix_secs: u64,
    /// The session. A sub-agent's failures carry its own session.
    pub sid: String,
    #[serde(flatten)]
    pub event: RunLedgerEvent,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RunLedgerEvent {
    ToolFailure {
        tool: String,
        failure_kind: crate::ToolFailureKind,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
    },
    /// A resumed goal can end more than once. Its last row is the outcome.
    GoalOutcome {
        goal: uuid::Uuid,
        status: goal::Status,
        turns: u64,
        tokens: u64,
        elapsed_ms: u64,
        /// Absent when the model or a person ended the goal.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cause: Option<StopCause>,
        /// The goal ended with a passing check.
        #[serde(default)]
        checked: bool,
    },
    CollaborationEvent {
        run: uuid::Uuid,
        mode: String,
        kind: CollaborationKind,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        role: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CollaborationKind {
    Return,
    EnvironmentBlocked,
    CheckFailed,
    Verified,
}

#[must_use]
pub fn ledger_path() -> PathBuf {
    crate::config::default_config_home()
        .join("cache")
        .join("run-stats")
        .join("events.jsonl")
}

/// The file that holds the events before `path`'s.
#[must_use]
pub fn rotated_path(path: &Path) -> PathBuf {
    JsonlFile::rotated_path(path, 1)
}

fn append(sid: &str, event: RunLedgerEvent) {
    let entry = RunLedgerEntry {
        at_unix_secs: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs()),
        sid: sid.to_owned(),
        event,
    };
    // Stats are advisory: a full disk or read-only home must not end a turn.
    let rotation = Rotation {
        max_bytes: MAX_LEDGER_BYTES,
        retained_files: 1,
    };
    let _ =
        JsonlFile::new(&ledger_path(), Some(rotation)).and_then(|file| file.append_json(&entry));
}

pub fn record_tool_failure(
    sid: &str,
    tool: &str,
    failure_kind: crate::ToolFailureKind,
    exit_code: Option<i32>,
) {
    // The model can call a tool that does not exist, by any name.
    let tool = crate::tool_names::canonicalize_tool_name(tool)
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':'))
        .take(MAX_TOOL_NAME)
        .collect();
    append(
        sid,
        RunLedgerEvent::ToolFailure {
            tool,
            failure_kind,
            exit_code,
        },
    );
}

pub fn record_goal_outcome(sid: &str, goal: &goal::Goal, cause: Option<StopCause>) {
    append(
        sid,
        RunLedgerEvent::GoalOutcome {
            goal: goal.id,
            status: goal.status,
            turns: goal.usage.turns,
            tokens: goal.usage.tokens,
            elapsed_ms: goal.usage.elapsed_ms,
            cause,
            checked: goal.checked,
        },
    );
}

pub fn record_collaboration(
    sid: &str,
    run: uuid::Uuid,
    mode: crate::collaboration::Mode,
    kind: CollaborationKind,
    role: Option<&str>,
) {
    append(
        sid,
        RunLedgerEvent::CollaborationEvent {
            run,
            mode: mode.tool().to_owned(),
            kind,
            role: role.map(str::to_owned),
        },
    );
}
