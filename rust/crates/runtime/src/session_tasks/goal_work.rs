//! What tools changed for a goal, and which commands passed on that content.
//! The engine records both, so the model cannot complete a goal on its word.
use std::collections::{BTreeSet, VecDeque};

use goal::{quote_commands, Completion, TaskSpec};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{State, TaskTurn};
use crate::background_tasks::{BackgroundTaskKind, BackgroundTasks};
use crate::collaboration::Artifacts;
use crate::fs_backend::FsBackend;
use crate::shell_check::{bare_command, hidden_failure};

const MAX_FILES: usize = 512;
const MAX_CHECKS: usize = 64;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Work {
    /// Workspace files that file tools changed.
    files: BTreeSet<String>,
    /// More files changed than `files` holds.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    overflow: bool,
    /// Model-created `task_spec_ref` from `create_goal` not yet reviewed by the user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) unreviewed_spec: Option<Uuid>,
    /// The latest run of each command, oldest first.
    checks: VecDeque<Check>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Check {
    /// Digest of the command. The text can hold secrets.
    command: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    powershell: bool,
    spec: Uuid,
    snapshot: Snapshot,
    result: CheckResult,
}

/// The content that a command ran on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Snapshot {
    files: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    head: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum CheckResult {
    Passed,
    Failed,
    /// The ID of a background command, whose result comes later.
    Background(String),
}

/// A command that is about to run. Its snapshot dates from before the start, so
/// a change during the run counts as a change after the check.
pub struct StartedCheck {
    goal: Uuid,
    command: String,
    powershell: bool,
    spec: Uuid,
    snapshot: Snapshot,
}

/// A path that `record_edit` added to the record of a goal.
pub struct AddedEdit {
    goal: Uuid,
    path: String,
}

/// Why a goal may end, and the state that this was judged on.
pub(super) struct Proof {
    pub(super) note: Option<String>,
    pub(super) checked: bool,
    binding: (Uuid, Uuid),
    work: Work,
}

impl Proof {
    pub(super) fn covers(&self, state: &State) -> bool {
        state.binding() == Some(self.binding) && state.work == self.work
    }
}

fn command_digest(command: &str, fs: &dyn FsBackend) -> String {
    let command = bare_command(command, fs.host_workspace_root().as_deref());
    format!("{:x}", Sha256::digest(command.as_bytes()))
}

impl Work {
    pub(super) fn is_default(&self) -> bool {
        *self == Self::default()
    }

    fn capture(&self, fs: &dyn FsBackend) -> Result<Artifacts, String> {
        if self.overflow {
            return Err(format!("more than {MAX_FILES} files changed"));
        }
        let paths = self.files.iter().map(|path| (path.clone(), true));
        Artifacts::capture_files(fs, 0, paths.collect(), None)
    }

    /// Why `command` proves nothing about the content of `now`, if it does not.
    fn problem(
        &self,
        command: &str,
        spec: Uuid,
        now: &Artifacts,
        fs: &dyn FsBackend,
        tasks: Option<&BackgroundTasks>,
    ) -> Option<String> {
        let digest = command_digest(command, fs);
        let Some(check) = self.checks.iter().find(|check| check.command == digest) else {
            return Some(if self.files.is_empty() {
                "has not run since this goal started".into()
            } else {
                "has not run since this goal changed files".into()
            });
        };
        let passed = match &check.result {
            CheckResult::Passed => Ok(()),
            CheckResult::Failed => Err("failed"),
            CheckResult::Background(id) => background_result(tasks, id),
        };
        if let Err(problem) = passed {
            return Some(problem.into());
        }
        if check.spec != spec {
            return Some("passed before the task was revised".into());
        }
        if check.snapshot.files != now.digest() {
            return Some("passed before the latest file changes".into());
        }
        now.moved_from(check.snapshot.head.as_ref(), fs)
            .map(|moved| format!("passed before {moved}"))
    }

    /// Accept a completion, with a note for the user and whether checks prove
    /// it, or say what is missing.
    fn prove(
        &self,
        spec_id: Uuid,
        spec: &TaskSpec,
        claim: &Completion,
        fs: &dyn FsBackend,
        tasks: Option<&BackgroundTasks>,
    ) -> Result<(Option<String>, bool), String> {
        let working = tasks.is_some_and(|tasks| {
            tasks
                .snapshots()
                .iter()
                .any(|task| task.kind == BackgroundTaskKind::Agent && task.status.is_active())
        });
        if working {
            return Err("A background agent is still working. End your turn, wait for its result and check it before you complete the goal.".into());
        }
        let note = |proof: Option<String>, checked| {
            let note = match (proof, &claim.reason) {
                (Some(proof), Some(reason)) => Some(format!("{proof} · {reason}")),
                (proof, reason) => proof.or_else(|| reason.clone()),
            };
            (note, checked)
        };
        let root = fs.host_workspace_root();
        let bare = |command: &String| bare_command(command, root.as_deref()).to_owned();
        let required: Vec<_> = spec.required_checks().iter().map(bare).collect();
        if let Some(reason) = &claim.unverified {
            if !required.is_empty() {
                let list = quote_commands(required.iter().map(String::as_str));
                return Err(format!(
                    "This goal has required checks ({list}), so `unverified` cannot complete it. Run every required check on the current files, propose a revised `how_to_verify` for user review, or ask the user to run `/goal complete`."
                ));
            }
            return Ok(note(Some(format!("Not verified: {reason}")), false));
        }
        if self.files.is_empty() && required.is_empty() {
            return Ok(note(None, false));
        }
        let mut commands = required.clone();
        for command in claim.checks.iter().map(bare) {
            if !commands.contains(&command) {
                commands.push(command);
            }
        }
        let advice = if required.is_empty() {
            "The goal stays active. Run the exact command by itself on the current files, then complete with it in `checks`. Use `unverified` with a reason only if no command can check the result."
        } else {
            "The goal stays active. Run every required check by itself on the current files, then complete. If a required check cannot run, propose a revised `how_to_verify` for user review or ask the user to run `/goal complete`."
        };
        if commands.is_empty() {
            return Err(format!(
                "This goal changed files, and no passing check was named. {advice}"
            ));
        }
        let now = self.capture(fs).map_err(|error| {
            if required.is_empty() {
                format!("Cannot compare the changed files with a check: {error}. Complete with `unverified` and the reason.")
            } else {
                format!("Cannot compare the changed files with a check: {error}. Ask the user to run `/goal complete`.")
            }
        })?;
        let user_approved = self.unreviewed_spec != Some(spec_id);
        let problems: Vec<_> = commands
            .iter()
            .filter_map(|command| {
                let digest = command_digest(command, fs);
                let ran_in_powershell = self
                    .checks
                    .iter()
                    .find(|check| check.command == digest)
                    .is_some_and(|check| check.powershell);
                // Only human-authored or human-accepted required checks authorize PowerShell.
                let hidden = if required.contains(command) && user_approved {
                    None
                } else if ran_in_powershell {
                    Some("PowerShell can hide a failure, so run checks in `bash` or list them as required checks")
                } else {
                    hidden_failure(command)
                };
                let problem = match hidden {
                    Some(reason) => format!("does not show that it passed: {reason}"),
                    None => self.problem(command, spec_id, &now, fs, tasks)?,
                };
                Some(format!("`{command}` {problem}."))
            })
            .collect();
        if !problems.is_empty() {
            return Err(format!("{} {advice}", problems.join(" ")));
        }
        let commands = quote_commands(commands.iter().map(String::as_str));
        Ok(note(Some(format!("Checked with {commands}")), true))
    }
}

/// Refuse required checks whose exit code can hide a failure.
pub(crate) fn check_required(spec: &TaskSpec) -> Result<(), String> {
    for command in spec.required_checks() {
        if let Some(reason) = hidden_failure(&command) {
            return Err(format!(
                "`{command}` in how_to_verify does not show that it passed: {reason}. Require the check by itself."
            ));
        }
    }
    Ok(())
}

/// A background command proves something only once its exit is known.
fn background_result(tasks: Option<&BackgroundTasks>, id: &str) -> Result<(), &'static str> {
    const UNKNOWN: Result<(), &str> = Err("ran in the background and its result is not known");
    let Some(tasks) = tasks else { return UNKNOWN };
    let exit_code = match tasks.get(id) {
        Some(task) if task.status.is_active() => return Err("is still running"),
        Some(task) => task.exit_code.map(i64::from),
        None => tasks
            .durable_terminal(id)
            .ok()
            .flatten()
            .and_then(|result| result["exit_code"].as_i64()),
    };
    match exit_code {
        Some(0) => Ok(()),
        Some(_) => Err("failed"),
        None => UNKNOWN,
    }
}

impl TaskTurn {
    fn goal_id(&self) -> Option<Uuid> {
        let bound = self.bound.lock().ok()?;
        bound.map(|(id, _)| id)
    }

    /// Whether this turn has a goal now. A sub-agent can start before its goal.
    #[must_use]
    pub fn has_goal(&self) -> bool {
        self.goal_id().is_some()
    }

    /// Update the record of the goal that this turn worked for. A sub-agent can
    /// report after the task was revised, but not for another goal. A completed
    /// goal keeps its record, because the user can resume it.
    fn record<T: Default>(&self, goal: Uuid, f: impl FnOnce(&mut Work) -> T) -> Result<T, String> {
        self.store.change(|state| {
            Ok(if state.goal_id() == Some(goal) {
                f(&mut state.work)
            } else {
                T::default()
            })
        })
    }

    /// Record a workspace file that a tool changes. Returns what to undo with
    /// `forget_edit` if the tool leaves the file as it was.
    pub fn record_edit(&self, path: &str) -> Result<Option<AddedEdit>, String> {
        let Some(goal) = self.goal_id() else {
            return Ok(None);
        };
        self.record(goal, |work| {
            let key = crate::collaboration::path_key(path);
            if work
                .files
                .iter()
                .any(|existing| crate::collaboration::path_key(existing) == key)
            {
                return None;
            }
            if work.files.len() >= MAX_FILES {
                work.overflow = true;
                return None;
            }
            let path = path.to_owned();
            work.files.insert(path.clone());
            Some(AddedEdit { goal, path })
        })
    }

    pub fn forget_edit(&self, added: &AddedEdit) -> Result<(), String> {
        self.record(added.goal, |work| {
            let key = crate::collaboration::path_key(&added.path);
            work.files
                .retain(|existing| crate::collaboration::path_key(existing) != key);
        })
    }

    /// Check a claim against the record without holding the session's locks,
    /// because hashing files, Git and task results can take long. The caller
    /// accepts the proof only while the returned state is still current.
    pub(super) fn prove(
        &self,
        claim: &Completion,
        fs: &dyn FsBackend,
        tasks: Option<&BackgroundTasks>,
    ) -> Result<Proof, String> {
        let state = self.store.read()?;
        let binding = state.binding().ok_or("No goal")?;
        let spec = state.tasks.spec().ok_or("No goal")?;
        let (note, checked) = state.work.prove(binding.1, spec, claim, fs, tasks)?;
        Ok(Proof {
            note,
            checked,
            binding,
            work: state.work,
        })
    }

    /// Note the content that a command is about to check. `None` when there is
    /// no change of a goal to check.
    pub fn begin_check(&self, command: &str, fs: &dyn FsBackend) -> Option<StartedCheck> {
        self.begin_check_for_tool("bash", command, fs)
    }

    /// Note the content and shell tool (`bash` vs `PowerShell`) that is about to
    /// run a check.
    pub fn begin_check_for_tool(
        &self,
        tool: &str,
        command: &str,
        fs: &dyn FsBackend,
    ) -> Option<StartedCheck> {
        let goal = self.goal_id()?;
        let state = self.store.read().ok()?;
        let status = state.tasks.goal.as_ref()?.status;
        if state.goal_id() != Some(goal) || status == goal::Status::Complete {
            return None;
        }
        let (_, spec) = state.binding()?;
        let now = state.work.capture(fs).ok()?;
        Some(StartedCheck {
            goal,
            command: command_digest(command, fs),
            powershell: tool == "PowerShell",
            spec,
            snapshot: Snapshot {
                files: now.digest(),
                head: now.head().cloned(),
            },
        })
    }

    /// Record how the command ended, from its complete result.
    pub fn finish_check(&self, started: StartedCheck, output: Option<&str>) -> Result<(), String> {
        let output: Value = output
            .and_then(|text| serde_json::from_str(text).ok())
            .unwrap_or_default();
        let result = match output["backgroundTaskId"].as_str() {
            Some(id) => CheckResult::Background(id.to_owned()),
            None if output["exit_code"] == 0 => CheckResult::Passed,
            None => CheckResult::Failed,
        };
        let StartedCheck {
            goal,
            command,
            powershell,
            spec,
            snapshot,
        } = started;
        self.record(goal, |work| {
            work.checks.retain(|check| check.command != command);
            work.checks.push_back(Check {
                command,
                powershell,
                spec,
                snapshot,
                result,
            });
            if work.checks.len() > MAX_CHECKS {
                work.checks.pop_front();
            }
        })
    }
}
