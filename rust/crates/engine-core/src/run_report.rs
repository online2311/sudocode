//! Read-only summary of the local run ledger, for `scode run stats`.

use std::collections::BTreeMap;
use std::path::Path;

use runtime::run_ledger::{CollaborationKind, RunLedgerEntry, RunLedgerEvent};
use runtime::ToolFailureKind;
use serde::Serialize;

#[derive(Debug, Default, Serialize)]
pub struct ToolFailureEntry {
    pub tool: String,
    pub total: u64,
    pub by_kind: BTreeMap<&'static str, u64>,
}

#[derive(Debug, Default, Serialize)]
pub struct ToolFailureSummary {
    pub total: u64,
    pub by_kind: BTreeMap<&'static str, u64>,
    pub environment_share_pct: Option<f64>,
    pub top_tools: Vec<ToolFailureEntry>,
}

#[derive(Debug, Default, Serialize)]
pub struct GoalSummary {
    pub total: u64,
    pub by_status: BTreeMap<String, u64>,
    /// Completed goals whose last file changes passed a check.
    pub checked: u64,
    pub completion_rate_pct: Option<f64>,
    pub total_turns: u64,
    pub total_tokens: u64,
}

#[derive(Debug, Default, Serialize)]
pub struct CollaborationSummary {
    /// Runs with at least one recorded event.
    pub runs: u64,
    pub verified: u64,
    pub returns: u64,
    pub environment_blocked: u64,
    pub check_failed: u64,
    /// Verified runs that needed no return and had no failed check.
    pub first_pass_rate_pct: Option<f64>,
    /// Runs in which an environment stopped a check.
    pub environment_blocked_share_pct: Option<f64>,
}

#[derive(Debug, Serialize)]
pub struct RunStatsReport {
    pub schema_version: u32,
    pub total_events: u64,
    pub malformed_rows: u64,
    pub tool_failures: ToolFailureSummary,
    pub goals: GoalSummary,
    pub collaborations: CollaborationSummary,
}

// Display percentages lose precision only above 2^53 events.
#[allow(clippy::cast_precision_loss)]
fn percentage(part: u64, total: u64) -> Option<f64> {
    (total > 0).then(|| (part as f64 / total as f64) * 100.0)
}

enum LedgerRow {
    Event(RunLedgerEvent),
    Malformed,
}

/// Events in the order they were recorded. The writer bounds both files.
fn load_events(path: &Path, limit: Option<usize>) -> (Vec<RunLedgerEvent>, u64) {
    let mut rows = Vec::new();
    for data in telemetry::JsonlFile::read_files(path, 1) {
        for line in String::from_utf8_lossy(&data).lines() {
            match serde_json::from_str::<RunLedgerEntry>(line) {
                Ok(entry) => rows.push(LedgerRow::Event(entry.event)),
                Err(_) if line.trim().is_empty() => {}
                Err(_) => rows.push(LedgerRow::Malformed),
            }
        }
    }
    let start = match limit {
        None => 0,
        Some(0) => rows.len(),
        Some(limit) => rows
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, row)| matches!(row, LedgerRow::Event(_)))
            .nth(limit - 1)
            .map_or_else(
                || {
                    let earliest_valid = rows
                        .iter()
                        .position(|row| matches!(row, LedgerRow::Event(_)))
                        .unwrap_or(rows.len());
                    earliest_valid.min(rows.len().saturating_sub(limit))
                },
                |(index, _)| index,
            ),
    };
    let mut events = Vec::new();
    let mut malformed = 0;
    for row in rows.into_iter().skip(start) {
        match row {
            LedgerRow::Event(event) => events.push(event),
            LedgerRow::Malformed => malformed += 1,
        }
    }
    (events, malformed)
}

/// Summarise the ledger at `path`, or only its latest `limit` events.
#[must_use]
pub fn read_report(path: &Path, limit: Option<usize>) -> RunStatsReport {
    let (events, malformed_rows) = load_events(path, limit);
    let mut failures = ToolFailureSummary::default();
    let mut tools: BTreeMap<&str, ToolFailureEntry> = BTreeMap::new();
    let mut goals = GoalSummary::default();
    let mut outcomes = BTreeMap::new();
    let mut runs: BTreeMap<_, Vec<CollaborationKind>> = BTreeMap::new();
    for event in &events {
        match event {
            RunLedgerEvent::ToolFailure {
                tool, failure_kind, ..
            } => {
                let kind = failure_kind.as_str();
                failures.total += 1;
                *failures.by_kind.entry(kind).or_default() += 1;
                let entry = tools.entry(tool).or_default();
                entry.total += 1;
                *entry.by_kind.entry(kind).or_default() += 1;
            }
            // Usage counts from the start of the goal, so a later row replaces
            // the rows before it.
            RunLedgerEvent::GoalOutcome {
                goal,
                status,
                turns,
                tokens,
                checked,
                ..
            } => {
                outcomes.insert(*goal, (*status, *turns, *tokens, *checked));
            }
            RunLedgerEvent::CollaborationEvent { run, kind, .. } => {
                runs.entry(*run).or_default().push(*kind);
            }
        }
    }

    for (status, turns, tokens, checked) in outcomes.into_values() {
        goals.checked += u64::from(checked);
        let status = serde_json::json!(status);
        let status = status.as_str().unwrap_or_default().to_owned();
        goals.total += 1;
        *goals.by_status.entry(status).or_default() += 1;
        goals.total_turns = goals.total_turns.saturating_add(turns);
        goals.total_tokens = goals.total_tokens.saturating_add(tokens);
    }

    let environment = ToolFailureKind::Environment.as_str();
    failures.environment_share_pct = percentage(
        failures
            .by_kind
            .get(environment)
            .copied()
            .unwrap_or_default(),
        failures.total,
    );
    failures.top_tools = tools
        .into_iter()
        .map(|(tool, entry)| ToolFailureEntry {
            tool: tool.to_owned(),
            ..entry
        })
        .collect();
    failures
        .top_tools
        .sort_by_key(|entry| std::cmp::Reverse(entry.total));
    failures.top_tools.truncate(10);
    let completed = goals.by_status.get("complete").copied().unwrap_or_default();
    goals.completion_rate_pct = percentage(completed, goals.total);

    RunStatsReport {
        schema_version: 1,
        total_events: events.len() as u64,
        malformed_rows,
        tool_failures: failures,
        goals,
        collaborations: summarize_runs(&runs),
    }
}

fn summarize_runs<K>(runs: &BTreeMap<K, Vec<CollaborationKind>>) -> CollaborationSummary {
    use CollaborationKind::{CheckFailed, EnvironmentBlocked, Return, Verified};

    let events = |kind| runs.values().flatten().filter(|k| **k == kind).count() as u64;
    let runs_where = |matches: &dyn Fn(&[CollaborationKind]) -> bool| {
        runs.values().filter(|kinds| matches(kinds)).count() as u64
    };
    let total = runs.len() as u64;
    let verified = runs_where(&|kinds| kinds.contains(&Verified));
    let first_pass = runs_where(&|kinds| {
        kinds.contains(&Verified) && !kinds.contains(&Return) && !kinds.contains(&CheckFailed)
    });
    let environment = runs_where(&|kinds| kinds.contains(&EnvironmentBlocked));
    CollaborationSummary {
        runs: total,
        verified,
        returns: events(Return),
        environment_blocked: events(EnvironmentBlocked),
        check_failed: events(CheckFailed),
        first_pass_rate_pct: percentage(first_pass, verified),
        environment_blocked_share_pct: percentage(environment, total),
    }
}
