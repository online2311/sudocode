//! Tell the session's goal which files a tool changed and which commands passed.
use super::{
    canonicalize_tool_name,
    collaboration::{fingerprint_unchanged, relative_path, workspace_file, MAX_FINGERPRINT_BYTES},
    execute_tool_with_enforcer, to_pretty_json,
};
use runtime::{
    collaboration::artifact_path,
    fs_backend::{file_fingerprint, FileFingerprint, FsBackend},
    permission_enforcer::PermissionEnforcer,
    session_tasks::{AddedEdit, TaskTurn},
    workspace_mark::WorkspaceShellDiff,
    HookAbortSignal, ToolDispatchContext, ToolError,
};
use serde_json::Value;
use std::path::Path;
use std::sync::Arc;

/// Run a built-in tool and record what it did for the goal of this turn. This
/// wraps the dispatcher because several tools return from its middle.
pub(super) fn execute(
    enforcer: Option<&PermissionEnforcer>,
    name: &str,
    input: &Value,
    abort_signal: Option<&HookAbortSignal>,
    ctx: Option<&ToolDispatchContext>,
    fs: &Arc<dyn FsBackend>,
) -> Result<String, ToolError> {
    let run = || execute_tool_with_enforcer(enforcer, name, input, abort_signal, ctx, fs);
    let turn = ctx.and_then(ToolDispatchContext::goal_turn);
    let Some(turn) = turn.filter(|turn| turn.has_goal()) else {
        return run();
    };
    let (output, recorded) = match canonicalize_tool_name(name).as_str() {
        tool @ ("bash" | "PowerShell") => {
            let command = input["command"].as_str().unwrap_or_default();
            let started = turn.begin_check_for_tool(tool, command, fs.as_ref());
            let shell_diff = WorkspaceShellDiff::capture(fs.as_ref());
            let output = run();
            let mut recorded = Ok(());
            if let Some(shell_diff) = shell_diff {
                for path in shell_diff
                    .changed_paths(fs.as_ref())
                    .into_iter()
                    .filter_map(|path| artifact_path(Path::new(&path)))
                {
                    let edit_result = turn.record_edit(&path).map(|_| ());
                    if recorded.is_ok() {
                        recorded = edit_result;
                    }
                }
            }
            if let Some(started) = started {
                let check_result = turn.finish_check(started, output.as_deref().ok());
                if recorded.is_ok() {
                    recorded = check_result;
                }
            }
            (output, recorded)
        }
        "write_file" | "edit_file" => {
            let edit = Edit::begin(turn, &input["path"], fs.as_ref()).map_err(|error| {
                ToolError::new(format!(
                    "Cannot record this edit for the session goal, so it did not run: {error}"
                ))
            })?;
            let output = run();
            let recorded = edit.finish(turn, output.as_deref().ok(), fs.as_ref());
            (output, recorded)
        }
        _ => return run(),
    };
    if let Err(error) = recorded {
        tracing::warn!(%error, "could not record work for the session goal");
    }
    output
}

/// An edit is recorded before it runs, so that a crash or a lost result cannot
/// hide it from the goal.
struct Edit {
    /// `None` outside the workspace, which no check covers, and for a path that
    /// the tool will refuse.
    path: Option<String>,
    added: Option<AddedEdit>,
    before: Option<FileFingerprint>,
}

impl Edit {
    fn begin(turn: &TaskTurn, path: &Value, fs: &dyn FsBackend) -> Result<Self, String> {
        let path = relative_path(path, fs).ok().flatten();
        let before = path.as_ref().and_then(|path| content(path, fs));
        let added = match &path {
            Some(path) => turn.record_edit(path)?,
            None => None,
        };
        Ok(Self {
            path,
            added,
            before,
        })
    }

    /// A draft name is redirected, so the result says where the edit landed.
    fn finish(
        self,
        turn: &TaskTurn,
        output: Option<&str>,
        fs: &dyn FsBackend,
    ) -> Result<(), String> {
        let actual = match output {
            Some(text) => {
                let result: Value = serde_json::from_str(text).unwrap_or_default();
                relative_path(&result["filePath"], fs)?
            }
            None => None,
        };
        if let Some(actual) = &actual {
            turn.record_edit(actual)?;
        }
        let (Some(path), Some(added)) = (self.path, self.added) else {
            return Ok(());
        };
        // A failed edit can still have changed the file.
        if actual.as_ref() == Some(&path)
            || !fingerprint_unchanged(self.before.as_ref(), content(&path, fs).as_ref())
        {
            return Ok(());
        }
        turn.forget_edit(&added)
    }
}

fn content(path: &str, fs: &dyn FsBackend) -> Option<FileFingerprint> {
    file_fingerprint(fs, &workspace_file(path, fs).ok()?, MAX_FINGERPRINT_BYTES)
}

/// The model's own access to the session goal.
pub(super) fn tool(
    name: &str,
    input: &Value,
    ctx: Option<&ToolDispatchContext>,
    fs: &dyn FsBackend,
) -> Result<String, ToolError> {
    let (ctx, turn) = ctx
        .and_then(|ctx| Some((ctx, ctx.task_turn.as_ref()?)))
        .ok_or_else(|| ToolError::policy_denied("Goals require a persistent session"))?;
    let view = turn
        .tool(name, input, fs, ctx.background_tasks.as_ref())
        .map_err(ToolError::invalid_input)?;
    to_pretty_json(view).map_err(ToolError::new)
}
