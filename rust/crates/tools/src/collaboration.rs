//! Collaboration uses the normal background job and permission path.
use super::{
    agent_session_path, agent_store_dir, from_value, AgentFailure, AgentJob, AgentReply,
    SubagentLink, ToolSpec,
};
pub use launch::cap_deferred_permission;
use launch::{start_member, start_ready, Launch, Returned, Starter};
use runtime::{
    background_tasks::BackgroundTasks,
    collaboration::{
        artifact_path, chosen_model, field, quote_commands, Binding, Mode, NewMember, Pause,
        ResultWaits, Undecided,
    },
    fs_backend::{file_fingerprint, read_head_lossy, FileFingerprint, FsBackend},
    shell_check::{bare_command, check_alone, expects_failure, hidden_failure},
    tool_concurrency::builtin_is_concurrency_safe,
    workspace_mark::WorkspaceShellDiff,
    PermissionMode, Session, SubagentUpdate, ToolDispatchContext, ToolError, ToolFailureKind,
};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, LazyLock, Mutex,
};
mod checks;
mod groups;
mod guard;
mod handoff;
mod helper;
mod launch;
mod model;
mod refused;
mod takeover;
mod verdict;
use checks::{may_run_tests, only_tests};
use refused::Refused;
pub(crate) use verdict::{judge, Verdict};

impl Check {
    fn proves(&self) -> bool {
        self.passed() && self.hidden.is_none()
    }

    /// A background command proves nothing, and it matters only if it failed. A
    /// larger code or none means that a signal stopped it, as one stops a server.
    fn failed(&self) -> bool {
        match &self.background {
            Some((tasks, id)) => tasks
                .get(id)
                .and_then(|task| task.exit_code)
                .is_some_and(|code| (1..=128).contains(&code)),
            None => !self.passed(),
        }
    }

    fn hides(&self) -> bool {
        self.hidden.is_some() && self.background.is_none() && self.passed()
    }

    fn passed(&self) -> bool {
        self.exit_code == Some(0)
    }
}

/// A shell command as it ran. The saved transcript bounds large output, drops
/// compacted calls and can repeat a provider's call ID, so it cannot prove this.
struct Check {
    /// Without a `cd` to the workspace, where every call starts.
    command: String,
    /// `None` when it was refused or did not finish in the foreground.
    exit_code: Option<i64>,
    /// A command that moved to the background, such as a server to check.
    background: Option<(BackgroundTasks, String)>,
    /// Why its exit code can hide a failure.
    hidden: Option<&'static str>,
    /// It passed because a command failed, so it needs a check that passed otherwise.
    expected: bool,
    /// How to run the same check so that its exit code counts.
    alone: Option<String>,
    /// It could run tests, which have to pass.
    may_test: bool,
    /// It tested nothing, because its tool is not installed.
    lacks_tool: bool,
    failure_kind: Option<ToolFailureKind>,
    /// Why a rule kept it from running.
    refusal: Option<String>,
}

pub(super) const MAX_FINGERPRINT_BYTES: u64 = 64 * 1024 * 1024;

pub(super) fn fingerprint_unchanged(
    before: Option<&FileFingerprint>,
    after: Option<&FileFingerprint>,
) -> bool {
    match (before, after) {
        (Some(FileFingerprint::Missing), Some(FileFingerprint::Missing)) | (None, None) => true,
        (Some(FileFingerprint::Digest(a)), Some(FileFingerprint::Digest(b))) => a == b,
        _ => false,
    }
}

/// A tool call that `Assignment::finish` must settle.
pub(super) enum Started {
    Check {
        index: usize,
        shell_diff: Option<WorkspaceShellDiff>,
    },
    Write {
        path: String,
        redirected: Option<String>,
        added: bool,
        /// Fingerprint before the call, if the file was inspectable.
        before: Option<FileFingerprint>,
    },
}

impl Started {
    pub(super) fn redirected_path(&self) -> Option<&str> {
        match self {
            Self::Write { redirected, .. } => redirected.as_deref(),
            Self::Check { .. } => None,
        }
    }
}

#[derive(Clone)]
pub(super) struct Assignment {
    pub binding: Binding,
    pub pid: String,
    pub child_sid: Option<String>,
    role: String,
    required_checks: Vec<String>,
    baseline: Option<runtime::collaboration::Artifacts>,
    checks: Arc<Mutex<Vec<Check>>>,
    pub(in crate::collaboration) route: launch::Route,
    refused_shell: Arc<AtomicBool>,
    started_shell_ids: Arc<Mutex<HashMap<String, usize>>>,
}

impl Assignment {
    /// Refuse a call that this member may not make, without claiming anything.
    pub(super) fn check_call(
        &self,
        tool: &str,
        input: &str,
        fs: &dyn FsBackend,
    ) -> Result<(), ToolError> {
        let refused = ToolError::policy_denied;
        self.binding.actor(&self.pid).map_err(refused)?;
        if !matches!(
            tool,
            "read_file"
                | "write_file"
                | "edit_file"
                | "grep_search"
                | "glob_search"
                | "swarm_post_message"
                | "handoff"
        ) {
            return Ok(());
        }
        // The call itself reports arguments that are no JSON.
        let Ok(input) = serde_json::from_str::<Value>(input) else {
            return Ok(());
        };
        match tool {
            "read_file" => return guard::check_read(&input["path"], &self.withheld(fs)?, fs),
            "grep_search" => return guard::check_grep(&input, &self.withheld(fs)?, fs),
            "glob_search" => return guard::check_glob(&input, &self.withheld(fs)?, fs),
            "swarm_post_message" | "handoff" => {
                return self.check_attachment_reads(&input, fs);
            }
            _ => {}
        }
        let (path, _) = effective_write_path(tool, &input, &self.binding, fs)?;
        self.binding.check_write(&self.pid, &path).map_err(refused)
    }

    fn check_attachment_reads(&self, input: &Value, fs: &dyn FsBackend) -> Result<(), ToolError> {
        let Some(files) = input.get("files").and_then(Value::as_array) else {
            return Ok(());
        };
        let withheld = self.withheld(fs)?;
        for file in files {
            guard::check_read(file, &withheld, fs)?;
            if let Some(raw) = file.as_str() {
                let trimmed = raw.trim();
                if trimmed != raw {
                    guard::check_read(&json!(trimmed), &withheld, fs)?;
                }
            }
        }
        Ok(())
    }

    /// Where the saved histories are, which no member may inspect with file tools.
    pub(super) fn withheld(&self, fs: &dyn FsBackend) -> Result<Vec<PathBuf>, ToolError> {
        guard::histories(&self.binding, fs)
    }

    /// Claim a write or list a check before the tool runs. A check that never
    /// reports an exit code stays failed.
    pub(super) fn begin(
        &self,
        tool: &str,
        input: &Value,
        tool_use_id: Option<&str>,
        fs: &dyn FsBackend,
    ) -> Result<Option<Started>, ToolError> {
        let started = match tool {
            "write_file" | "edit_file" => {
                let (path, redirected) = effective_write_path(tool, input, &self.binding, fs)?;
                // Fingerprint before the claim. Content that a parallel call writes
                // after it then never looks untouched.
                let file = workspace_file(&path, fs).map_err(ToolError::new)?;
                let before = file_fingerprint(fs, &file, MAX_FINGERPRINT_BYTES);
                self.binding
                    .record_before(&self.pid, Some(&path), fs)
                    .map_err(ToolError::new)?;
                let added = self
                    .binding
                    .record_write(&self.pid, &path)
                    .map_err(ToolError::policy_denied)?;
                Some(Started::Write {
                    path,
                    redirected,
                    added,
                    before,
                })
            }
            "bash" | "PowerShell" => {
                let command = field(input, "command").map_err(ToolError::invalid_input)?;
                let root = fs.host_workspace_root();
                let command = bare_command(command, root.as_deref());
                let may_test = may_run_tests(command, root.as_deref());
                // The user approved the required ones as they are.
                let approved = self.required_checks.iter().any(|check| check == command);
                let mut hidden = if approved {
                    None
                } else if tool == "bash" {
                    hidden_failure(command)
                } else {
                    Some("PowerShell can hide a failure, so run checks in `bash` or list them as required checks")
                };
                let shell_diff = (self.role == "worker")
                    .then(|| WorkspaceShellDiff::capture(fs))
                    .flatten();
                let mut alone = (tool == "bash").then(|| check_alone(command)).flatten();
                let fails = tool == "bash" && hidden.is_some() && expects_failure(command);
                let expected = fails && !may_test;
                if expected {
                    hidden = None;
                } else if fails {
                    hidden = Some("tests have to pass, so this form does not count for them. If this runs no test, do without words such as `test` in it");
                    alone = None;
                }
                let index = {
                    let mut checks = self.checks();
                    checks.push(Check {
                        command: command.to_owned(),
                        exit_code: None,
                        background: None,
                        hidden,
                        expected,
                        alone,
                        may_test,
                        lacks_tool: false,
                        failure_kind: None,
                        refusal: None,
                    });
                    checks.len() - 1
                };
                if let Some(id) = tool_use_id {
                    let mut started = self.started_shell_ids();
                    *started.entry(id.to_owned()).or_insert(0) += 1;
                }
                Some(Started::Check { index, shell_diff })
            }
            _ => None,
        };
        if self.role == "worker" && !only_reads(tool, input) {
            if only_tests(tool, input) {
                self.binding
                    .clear_catchup(&self.pid)
                    .map_err(ToolError::policy_denied)?;
            } else {
                self.binding
                    .record_work(&self.pid)
                    .map_err(ToolError::policy_denied)?;
            }
        }
        Ok(started)
    }

    /// Record what the tool did, from its complete result.
    pub(super) fn finish(
        &self,
        started: &Started,
        output: Result<&str, &ToolError>,
        tasks: Option<&BackgroundTasks>,
        fs: &dyn FsBackend,
    ) -> Result<(), String> {
        let result = output.map(|text| serde_json::from_str::<Value>(text).unwrap_or_default());
        match started {
            Started::Check { index, shell_diff } => {
                let mut detached = None;
                let policy_denied = {
                    let mut checks = self.checks();
                    let check = &mut checks[*index];
                    match result {
                        Ok(result) => {
                            detached = result["backgroundTaskId"].as_str().map(str::to_owned);
                            check.exit_code = result["exit_code"].as_i64();
                            check.lacks_tool = check.finds_no_tool(&result);
                            check.background = tasks.cloned().zip(detached.clone());
                            check.failure_kind = result["failure_kind"]
                                .as_str()
                                .and_then(ToolFailureKind::from_str_value);
                            if check.failure_kind == Some(ToolFailureKind::PolicyDenied) {
                                check.refusal = result["stderr"].as_str().map(str::to_owned);
                            }
                        }
                        Err(error) => {
                            check.failure_kind = Some(error.kind());
                            if error.kind() == ToolFailureKind::PolicyDenied {
                                check.refusal = Some(error.to_string());
                            }
                        }
                    }
                    check.failure_kind == Some(ToolFailureKind::PolicyDenied)
                };
                if policy_denied {
                    self.refused_shell.store(true, Ordering::Release);
                }
                // The final text can come before its outcome, also if it ends first.
                if detached.is_some() {
                    self.binding.keep_report(&self.pid)?;
                }
                if let Some(shell_diff) = shell_diff {
                    for path in shell_diff
                        .changed_paths(fs)
                        .into_iter()
                        .filter_map(|path| artifact_path(Path::new(&path)))
                    {
                        self.binding.settle_write(&self.pid, None, Some(&path))?;
                    }
                }
            }
            Started::Write {
                path,
                redirected: _,
                added,
                before,
            } => {
                // Draft names are redirected, so the requested path is not enough.
                let actual = result
                    .ok()
                    .map(|result| workspace_path(&result["filePath"], fs))
                    .transpose()?;
                // A failed write can still have truncated or replaced the file.
                let untouched = *added
                    && actual.as_ref() != Some(path)
                    && fingerprint_unchanged(
                        before.as_ref(),
                        file_fingerprint(fs, &workspace_file(path, fs)?, MAX_FINGERPRINT_BYTES)
                            .as_ref(),
                    );
                self.binding.settle_write(
                    &self.pid,
                    untouched.then_some(path.as_str()),
                    actual.as_deref(),
                )?;
            }
        }
        Ok(())
    }

    /// Observe every tool result emitted by the child runtime so verifier shell
    /// refusals are tracked in memory across compaction without rejecting
    /// retried transient environment failures.
    pub(super) fn observe_tool_result(
        &self,
        tool_use_id: &str,
        tool_name: &str,
        is_error: bool,
        failure_kind: Option<ToolFailureKind>,
    ) {
        if !matches!(
            super::canonicalize_tool_name(tool_name).as_str(),
            "bash" | "PowerShell"
        ) {
            return;
        }
        let started_in_executor = self.take_started_shell_id(tool_use_id);
        if !is_error || failure_kind == Some(ToolFailureKind::InvalidInput) {
            return;
        }
        if failure_kind == Some(ToolFailureKind::PolicyDenied) || !started_in_executor {
            self.refused_shell.store(true, Ordering::Release);
        }
    }

    /// A member's use of the shared board.
    pub(super) fn board(
        &self,
        tool: &str,
        input: &Value,
        ctx: &ToolDispatchContext,
        fs: &Arc<dyn FsBackend>,
    ) -> Result<String, ToolError> {
        if tool == "swarm_post_message" {
            self.check_attachment_reads(input, fs.as_ref())?;
        }
        let output = self
            .binding
            .board(Some(&self.pid), tool, input, ctx)
            .map_err(refused)?;
        if tool != "swarm_post_message" {
            return Ok(output);
        }
        let mut receipt: Value =
            serde_json::from_str(&output).map_err(|error| ToolError::new(error.to_string()))?;
        let seq = receipt["seq"].as_u64().unwrap_or(u64::MAX);
        let starter = Starter::Member(self, ctx.parent_permission_mode);
        let mut wakes = start_ready(&self.binding, &starter, fs).receipts(&self.binding, seq);
        if let Some(coordinator) = receipt["wakes"].as_array() {
            wakes.extend(coordinator.iter().cloned());
        }
        if !wakes.is_empty() {
            receipt["wakes"] = json!(wakes);
        }
        Ok(receipt.to_string())
    }

    /// A member's use of the requests.
    pub(super) fn handoff(
        &self,
        input: &Value,
        ctx: &ToolDispatchContext,
        fs: &Arc<dyn FsBackend>,
    ) -> Result<String, ToolError> {
        self.check_attachment_reads(input, fs.as_ref())?;
        let starter = Starter::Member(self, ctx.parent_permission_mode);
        handoff::run(&self.binding, Some(&self.pid), &starter, input, ctx, fs).map_err(refused)
    }

    /// A top-level worker's local helper management.
    pub(super) fn helper(
        &self,
        input: &Value,
        ctx: &ToolDispatchContext,
        fs: &Arc<dyn FsBackend>,
    ) -> Result<String, ToolError> {
        helper::run(self, input, ctx, fs).map_err(refused)
    }

    fn checks(&self) -> std::sync::MutexGuard<'_, Vec<Check>> {
        self.checks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn started_shell_ids(&self) -> std::sync::MutexGuard<'_, HashMap<String, usize>> {
        self.started_shell_ids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn take_started_shell_id(&self, tool_use_id: &str) -> bool {
        let mut started = self.started_shell_ids();
        let Some(count) = started.get_mut(tool_use_id) else {
            return false;
        };
        if *count <= 1 {
            started.remove(tool_use_id);
        } else {
            *count -= 1;
        }
        true
    }
}

/// Whether this call leaves all files as they are, also after it returned. A tool
/// that is not known can change them.
fn only_reads(tool: &str, input: &Value) -> bool {
    !matches!(tool, "agent_spawn" | "pid_fork")
        && builtin_is_concurrency_safe(tool, &input.to_string())
}

/// A request that the run did not accept. The model can correct its arguments.
fn refused(message: String) -> ToolError {
    if message.starts_with("Expected ")
        || message.starts_with("Unknown ")
        || message.contains(" exceeds ")
    {
        ToolError::invalid_input(message)
    } else {
        ToolError::new(message)
    }
}

pub(super) fn workspace_file(path: &str, fs: &dyn FsBackend) -> Result<String, String> {
    let root = fs.working_root().map_err(|e| e.to_string())?;
    Ok(fs.join_path(&root, path))
}

/// The tools use the path exactly as given, including outer spaces.
fn workspace_path(path: &Value, fs: &dyn FsBackend) -> Result<String, String> {
    relative_path(path, fs)?.ok_or_else(|| "Expected an artifact in the current workspace".into())
}

/// `None` for a path outside the workspace.
pub(super) fn relative_path(path: &Value, fs: &dyn FsBackend) -> Result<Option<String>, String> {
    let path = path.as_str().ok_or("Expected a file path")?;
    let root = fs.working_root().map_err(|e| e.to_string())?;
    let full = fs
        .normalize_allow_missing(path)
        .map_err(|e| e.to_string())?;
    let full = Path::new(&full);
    let inside = |full: &Path, root: &Path| artifact_path(full.strip_prefix(root).ok()?);
    // The workspace can have other names, such as a link that the shell shows.
    Ok(inside(full, Path::new(&root)).or_else(|| {
        let root = fs.host_workspace_root()?.canonicalize().ok()?;
        inside(&resolved(full)?, &root)
    }))
}

/// Resolve the part of `path` that exists.
fn resolved(path: &Path) -> Option<PathBuf> {
    path.ancestors().find_map(|parent| {
        let rest = path.strip_prefix(parent).ok()?;
        Some(parent.canonicalize().ok()?.join(rest))
    })
}

fn walk_no_symlinks(
    root: &str,
    rel_path: &Path,
    label: &str,
    fs: &dyn FsBackend,
) -> Result<(), ToolError> {
    let host_root = fs.host_workspace_root();
    let mut stack: Vec<(String, Option<PathBuf>)> = Vec::new();
    for component in rel_path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if stack.pop().is_none() {
                    return Ok(());
                }
            }
            std::path::Component::Normal(part) => {
                let Some(part_str) = part.to_str() else {
                    return Err(ToolError::invalid_input("Invalid artifact name"));
                };
                let (next, next_host) = match stack.last() {
                    Some((dir, host_dir)) => (
                        fs.join_path(dir, part_str),
                        host_dir.as_ref().map(|h| h.join(part)),
                    ),
                    None => (
                        fs.join_path(root, part_str),
                        host_root.as_ref().map(|h| h.join(part)),
                    ),
                };
                if let Some(host_path) = &next_host {
                    match std::fs::symlink_metadata(host_path) {
                        Ok(meta) if meta.file_type().is_symlink() => {
                            return Err(ToolError::policy_denied(format!(
                                "Artifact crosses a symbolic link: {}",
                                json!(label)
                            )));
                        }
                        _ => {}
                    }
                }
                match fs.symlink_metadata(&next) {
                    Ok(meta) if meta.is_symlink => {
                        return Err(ToolError::policy_denied(format!(
                            "Artifact crosses a symbolic link: {}",
                            json!(label)
                        )));
                    }
                    Ok(meta) if !meta.is_dir => break,
                    Ok(_) => stack.push((next, next_host)),
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                        ) =>
                    {
                        break;
                    }
                    Err(e) => return Err(ToolError::new(e.to_string())),
                }
            }
            _ => return Ok(()),
        }
    }
    Ok(())
}

fn lexical_clean_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                let can_pop = matches!(
                    out.components().next_back(),
                    Some(std::path::Component::Normal(_))
                );
                if can_pop {
                    out.pop();
                } else if !out.has_root() {
                    out.push(comp.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn strip_workspace_root<'a>(
    path: &'a Path,
    root: &Path,
    canon_root: Option<&Path>,
) -> Option<&'a Path> {
    if let Ok(stripped) = path.strip_prefix(root) {
        return Some(stripped);
    }
    let canon_root = canon_root?;
    let ancestors: Vec<_> = path.ancestors().collect();
    ancestors
        .into_iter()
        .rev()
        .find(|anc| anc.canonicalize().ok().as_deref() == Some(canon_root))
        .and_then(|anc| path.strip_prefix(anc).ok())
}

fn reject_workspace_symlinks(raw: &str, rel: &str, fs: &dyn FsBackend) -> Result<(), ToolError> {
    let root = fs
        .working_root()
        .map_err(|e| ToolError::new(e.to_string()))?;
    let root_path = Path::new(&root);
    let canon_root = fs.host_workspace_root().and_then(|r| r.canonicalize().ok());
    let raw_path = Path::new(raw);
    let raw_inside = if raw_path.is_absolute() {
        strip_workspace_root(raw_path, root_path, canon_root.as_deref())
    } else {
        Some(raw_path)
    };
    if let Some(inside) = raw_inside {
        walk_no_symlinks(&root, inside, raw, fs)?;
    }
    // Also check the lexically cleaned workspace-joined path so leading `../<ws_name>/...`
    // spellings cannot skip live symlinks inside the workspace.
    let joined = if raw_path.is_absolute() {
        raw_path.to_path_buf()
    } else {
        root_path.join(raw_path)
    };
    let cleaned = lexical_clean_path(&joined);
    if let Some(cleaned_inside) = strip_workspace_root(&cleaned, root_path, canon_root.as_deref()) {
        walk_no_symlinks(&root, cleaned_inside, raw, fs)?;
    }
    walk_no_symlinks(&root, Path::new(rel), rel, fs)
}

/// The file system of a session splits a path at `\` on every platform, but only
/// Windows does so when paths are compared. Elsewhere a file with such a name is
/// out of its reach, so the other spelling of a path has no use.
fn one_spelling(path: &str) -> Result<(), String> {
    if !cfg!(windows) && path.contains('\\') {
        return Err(format!(
            "Expected / between folders instead of \\ in {}",
            json!(path)
        ));
    }
    Ok(())
}

fn effective_write_path(
    tool: &str,
    input: &Value,
    binding: &Binding,
    fs: &dyn FsBackend,
) -> Result<(String, Option<String>), ToolError> {
    let raw = input["path"]
        .as_str()
        .ok_or_else(|| ToolError::invalid_input("Expected a file path"))?;
    one_spelling(raw).map_err(ToolError::invalid_input)?;
    let raw_rel = workspace_path(&input["path"], fs).map_err(ToolError::invalid_input)?;
    reject_workspace_symlinks(raw, &raw_rel, fs)?;
    guard::check(&raw_rel, binding, fs)?;

    let root = fs
        .working_root()
        .map_err(|e| ToolError::new(e.to_string()))?;
    let in_drafts = runtime::is_in_drafts_with(Path::new(raw), Path::new(&root), fs);
    let redirect = if in_drafts {
        false
    } else if tool == "write_file" {
        let content = input["content"].as_str().unwrap_or_default();
        runtime::detect_file_intent(raw, content, None) == runtime::FileIntent::Draft
    } else {
        let probe = fs
            .normalize_allow_missing(raw)
            .unwrap_or_else(|_| raw.to_owned());
        if fs.exists(&probe).unwrap_or(false) {
            return Ok((raw_rel, None));
        }
        let existing = read_head_lossy(fs, &probe, 8 * 1024);
        let new_str = input["new_string"].as_str().unwrap_or_default();
        let sample = existing.as_deref().unwrap_or(new_str);
        runtime::detect_file_intent(raw, sample, None) == runtime::FileIntent::Draft
    };
    if !redirect {
        return Ok((raw_rel, None));
    }

    let requested = Path::new(raw);
    let file_name = requested
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("draft");
    let drafts_dir = fs.join_path(&root, runtime::DRAFTS_DIR_NAME);
    let candidate_full = fs.join_path(&drafts_dir, file_name);
    let candidate_exists = fs.exists(&candidate_full).unwrap_or(false);
    let target_full = if tool == "write_file" {
        if candidate_exists {
            let stem = requested
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("draft");
            let ext = requested
                .extension()
                .and_then(|e| e.to_str())
                .map_or_default(|e| format!(".{e}"));
            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis());
            fs.join_path(&drafts_dir, &format!("{stem}_{ts}{ext}"))
        } else {
            candidate_full
        }
    } else if candidate_exists {
        candidate_full
    } else {
        return Ok((raw_rel, None));
    };
    let resolved_rel = workspace_path(&json!(target_full), fs).map_err(ToolError::invalid_input)?;
    reject_workspace_symlinks(&target_full, &resolved_rel, fs)?;
    Ok((resolved_rel.clone(), Some(resolved_rel)))
}

#[must_use]
pub fn is_collaboration_tool(name: &str) -> bool {
    matches!(
        name,
        "teamwork"
            | "swarm"
            | "swarm_read_board"
            | "swarm_post_message"
            | "swarm_wait"
            | "swarm_channel"
            | "handoff"
            | "helper"
    )
}

pub(super) fn append_specs(specs: &mut Vec<ToolSpec>) {
    for mode in [Mode::Teamwork, Mode::Swarm] {
        if !mode.enabled() {
            continue;
        }
        let files = "Workspace-relative deliverables owned by this worker, including files changed through shell commands. Each must exist when reviewed. Omit files to delete.";
        let files = match mode {
            Mode::Teamwork => format!("{files} Finish needs one reviewer that approved all deliverables together, so omit files for it. A review of only some files is an early look."),
            Mode::Swarm => files.to_owned(),
        };
        let mut properties = json!({
            "action":{"type":"string","enum":["add","wake","model","return","status","kill","title","finish"]},
            "name":{"type":"string"},
            "role":{"type":"string","enum":["worker","reviewer","verifier"]},
            "brief":match mode {
                Mode::Swarm => json!({"type":"string","description":"Public assignment brief (posted to the board/channel; never include credentials or private data)."}),
                Mode::Teamwork => json!({"type":"string"}),
            },
            "files":{"type":"array","items":{"type":"string"},"description":files},
            "model":{"type":"string","description":"Only if the user asked for this model, otherwise omit it. A member without it uses yours. With add, the model of the member. A check that you add again keeps its own unless you give another one. With action model, the new one of a worker that has not started, has a result, failed or is paused for its quota. It applies from the next start, for the last two from their return, and the worker keeps its session. `inherit` stands for your model."},
            "depends_on":{"type":"array","items":{"type":"string"},"description":"Members that must finish first."},
            "from":{"type":"string","description":"With add, fork a new worker from this worker's saved checkpoint, keeping a new read position and no carried requests. Worker to worker only, and not with succeeds."},
            "succeeds":{"type":"string","description":"With add, replace this inactive member of the same role, transferring its files, open requests, held writes, and downstream dependencies, and retiring it. Not with from."},
            "required":{"type":"boolean","description":"Default true. If false, its failure does not block dependents, but return or kill it before checks can start."},
            "reason":{"type":"string","description":"What a returned worker must correct."},
            "scope":{"type":"array","items":{"type":"string"},"description":"Workspace-relative paths that a returned worker may modify."},
            "title":{"type":"string"}
        });
        if mode == Mode::Swarm {
            properties["channel"] = json!({"type":"string","description":"Initial channel for this member and its public brief post (defaults to main)."});
            properties["count"] = json!({"type":"integer","minimum":1,"description":"With add, create <name>-1..<name>-<count> homogeneous workers in a numbered group (Swarm only; not with shards, from, or succeeds)."});
            properties["shards"] = json!({"type":"array","description":"With add, create <name>-1..<name>-N workers with per-shard brief, files, depends_on, required, model, or channel in a numbered group (Swarm only; not with count, from, or succeeds).","items":{"type":"object","properties":{"brief":{"type":"string"},"files":{"type":"array","items":{"type":"string"}},"depends_on":{"type":"array","items":{"type":"string"}},"required":{"type":"boolean"},"model":{"type":"string"},"channel":{"type":"string"}},"additionalProperties":false}});
        }
        specs.push(ToolSpec {
            name: &mode.slash()[1..],
            description: "Add a named member with a self-contained brief. In the brief of a worker, name who acts next, not the coordinator by default. Reviewers inspect changes, and one without files checks all deliverables. Verifiers run checks. A member waits for its depends_on and for conflicting work. To repeat a check, add it again with its name, role and full brief, which replaces the old one. It keeps its files. Repeat an approved check only after the work changed. If it already judged the present work, change the brief. Several reviewers and one verifier can run at the same time. A failed or paused worker keeps its files, and checks wait, until you return or kill it. Use return for scoped rework, status to inspect work, and finish after verification.",
            input_schema: json!({
                "type":"object",
                "properties":properties,
                "required":["action"],"additionalProperties":false
            }),
            required_permission: PermissionMode::ReadOnly,
        });
    }
    if Mode::Teamwork.enabled() || Mode::Swarm.enabled() {
        specs.push(handoff::spec());
        specs.push(helper::spec());
    }
    if Mode::Swarm.enabled() {
        for (name, description, schema) in [
            (
                "swarm_post_message",
                POST.as_str(),
                json!({"type":"object","properties":{"text":{"type":"string"},"channel":{"type":"string","description":"Without it, the main channel."},"files":{"type":"array","items":{"type":"string"},"description":"Optional workspace-relative files to attach."}},"required":["text"]}),
            ),
            (
                "swarm_read_board",
                "Read unread posts; repeat for `remaining`. `since`, `seq`, or `channel` keep your cursor; pass `since=next` to page `channel` or `since`.",
                json!({"type":"object","properties":{"since":{"type":"integer"},"limit":{"type":"integer"},"seq":{"type":"integer"},"channel":{"type":"string"}}}),
            ),
            (
                "swarm_wait",
                "Yield when caught up. Wakes on mentions (`mentions_only=false` or `channel` for any post); never wakes checks.",
                json!({"type":"object","properties":{"since":{"type":"integer"},"mentions_only":{"type":"boolean"},"channel":{"type":"string"}}}),
            ),
            (
                "swarm_channel",
                "Side channels: `create` (`name`, `topic`, optional `members`; keep `restricted` private), `subscribe`, `unsubscribe`, `archive`, `list`. Use `@#name`, not `@all`.",
                json!({"type":"object","properties":{"action":{"type":"string","enum":["create","list","subscribe","unsubscribe","archive"]},"name":{"type":"string"},"topic":{"type":"string"},"members":{"type":"array","items":{"type":"string"}}},"required":["action"]}),
            ),
        ] {
            specs.push(ToolSpec {
                name,
                description,
                input_schema: schema,
                required_permission: PermissionMode::ReadOnly,
            });
        }
    }
}

static POST: LazyLock<String> = LazyLock::new(|| {
    format!(
        "Post a message. {} If you need an answer, use handoff instead. Returns `wakes`, `unmatched`.",
        Mode::Swarm.conventions()
    )
});

pub(super) fn dispatch(
    tool: &str,
    input: &Value,
    context: Option<&ToolDispatchContext>,
    fs: &Arc<dyn FsBackend>,
) -> Result<String, ToolError> {
    let ctx = context
        .ok_or_else(|| ToolError::policy_denied("Requires an active interactive session"))?;
    let binding = ctx
        .task_turn
        .as_ref()
        .and_then(|turn| turn.collaboration.as_ref())
        .ok_or_else(|| ToolError::policy_denied("Use /teamwork or /swarm to start a run"))?;
    binding.authorize(tool).map_err(ToolError::policy_denied)?;
    if tool.starts_with("swarm_") {
        board(binding, tool, input, ctx, fs)
    } else if tool == "handoff" {
        handoff::run(binding, None, &Starter::Coordinator(ctx), input, ctx, fs)
    } else {
        coordinate(binding, input, ctx, fs)
    }
    .map_err(refused)
}

fn board(
    binding: &Binding,
    tool: &str,
    input: &Value,
    ctx: &ToolDispatchContext,
    fs: &Arc<dyn FsBackend>,
) -> Result<String, String> {
    let output = binding.board(None, tool, input, ctx)?;
    if tool != "swarm_post_message" {
        return Ok(output);
    }
    let mut receipt: Value = serde_json::from_str(&output).map_err(|e| e.to_string())?;
    let seq = receipt["seq"].as_u64().unwrap_or(u64::MAX);
    let started = start_ready(binding, &Starter::Coordinator(ctx), fs);
    if !started.members.is_empty() {
        receipt["status"] = json!("running");
    }
    receipt["wakes"] = json!(started.receipts(binding, seq));
    Ok(receipt.to_string())
}

/// How long a kill waits for the agent to end. Most end at once.
pub(super) const KILL_WAIT: std::time::Duration = std::time::Duration::from_secs(5);
/// How long a kill or stop waits for running agents and child tasks to end.
pub const COLLABORATION_KILL_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// Result of attempting to stop collaboration agents and their child background tasks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StopAgentsOutcome {
    /// `true` once every targeted agent and descendant background task has stopped.
    pub all_stopped: bool,
    /// Agent IDs still running when the wait timed out.
    pub running_pids: Vec<String>,
}

fn unique_non_empty_pids(pids: &[String]) -> Vec<String> {
    let mut unique = Vec::new();
    for pid in pids {
        if !pid.is_empty() && !unique.contains(pid) {
            unique.push(pid.clone());
        }
    }
    unique
}

fn descendant_task_ids(tasks: &BackgroundTasks, pids: &[String]) -> Vec<String> {
    let mut owned = unique_non_empty_pids(pids);
    let root_count = owned.len();
    if root_count == 0 {
        return Vec::new();
    }
    let all = tasks.snapshots();
    let mut idx = 0;
    while idx < owned.len() {
        let parent = owned[idx].clone();
        for task in &all {
            if task.parent_id.as_deref() == Some(parent.as_str()) && !owned.contains(&task.id) {
                owned.push(task.id.clone());
            }
        }
        idx += 1;
    }
    owned.into_iter().skip(root_count).collect()
}

fn active_child_task_ids(tasks: &BackgroundTasks, pids: &[String]) -> Vec<String> {
    let children = descendant_task_ids(tasks, pids);
    if children.is_empty() {
        return Vec::new();
    }
    tasks
        .snapshots()
        .into_iter()
        .filter(|task| children.contains(&task.id) && task.status.is_active())
        .map(|task| task.id)
        .collect()
}

pub(super) fn has_active_child_tasks(tasks: Option<&BackgroundTasks>, pids: &[String]) -> bool {
    let Some(tasks) = tasks.filter(|_| !pids.is_empty()) else {
        return false;
    };
    !active_child_task_ids(tasks, pids).is_empty()
}

pub(super) fn request_stop_for_pids(tasks: Option<&BackgroundTasks>, pids: &[String]) {
    let Some(tasks) = tasks else {
        return;
    };
    for pid in pids.iter().filter(|pid| !pid.is_empty()) {
        let _ = tasks.stop_tree(pid);
    }
}

fn wait_for_member_background_tasks(
    tasks: Option<&BackgroundTasks>,
    pids: &[String],
    deadline: Option<std::time::Instant>,
) -> bool {
    let Some(tasks) = tasks.filter(|_| !pids.is_empty()) else {
        return true;
    };
    loop {
        request_stop_for_pids(Some(tasks), pids);
        let active_children = active_child_task_ids(tasks, pids);
        if active_children.is_empty() {
            return true;
        }
        // Re-signal in case a descendant registered between `request_stop_for_pids`
        // and the `active_child_task_ids` snapshot.
        request_stop_for_pids(Some(tasks), pids);
        for child in active_children {
            let wait_for = match deadline {
                Some(limit) => {
                    let remaining = limit.saturating_duration_since(std::time::Instant::now());
                    if remaining.is_zero() {
                        return !has_active_child_tasks(Some(tasks), pids);
                    }
                    remaining
                }
                None => std::time::Duration::from_secs(3600),
            };
            let _ = tasks.wait(&child, wait_for, None);
        }
        if !has_active_child_tasks(Some(tasks), pids) {
            return true;
        }
        let Some(limit) = deadline else {
            request_stop_for_pids(Some(tasks), pids);
            return !has_active_child_tasks(Some(tasks), pids);
        };
        if limit
            .saturating_duration_since(std::time::Instant::now())
            .is_zero()
        {
            request_stop_for_pids(Some(tasks), pids);
            return !has_active_child_tasks(Some(tasks), pids);
        }
    }
}

/// Abort running collaboration agents and their descendant background tasks,
/// waiting up to `timeout` for every target to reach a terminal state.
#[must_use]
pub fn stop_collaboration_agents(
    tasks: Option<&BackgroundTasks>,
    pids: &[String],
    timeout: std::time::Duration,
) -> StopAgentsOutcome {
    let unique_pids = unique_non_empty_pids(pids);
    if unique_pids.is_empty() {
        return StopAgentsOutcome {
            all_stopped: true,
            running_pids: Vec::new(),
        };
    }
    let deadline = std::time::Instant::now() + timeout;
    request_stop_for_pids(tasks, &unique_pids);
    let mut pending_pids = Vec::new();
    for pid in &unique_pids {
        let _ = super::abort_registered_agent(pid);
        if super::global_agent_registry().is_pending(pid) {
            pending_pids.push(pid.clone());
        }
    }
    let mut still_running = Vec::new();
    for pid in pending_pids {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if super::global_agent_registry()
            .await_agent_termination(&pid, Some(remaining))
            .is_err()
        {
            still_running.push(pid);
        }
    }
    let agent_stopped = still_running.is_empty();
    let children_stopped = wait_for_member_background_tasks(tasks, &unique_pids, Some(deadline));
    StopAgentsOutcome {
        all_stopped: agent_stopped && children_stopped,
        running_pids: still_running,
    }
}

/// Spawn a detached background thread that waits until every agent in
/// `running_pids` terminates and all descendant background tasks of `all_pids`
/// end, then runs `on_done` inside the caller's workspace root.
pub fn spawn_stop_watcher(
    tasks: Option<BackgroundTasks>,
    running_pids: Vec<String>,
    all_pids: Vec<String>,
    on_done: impl FnOnce() + Send + 'static,
) {
    let workspace = runtime::WorkspaceRootHandoff::capture();
    std::thread::spawn(move || {
        let _workspace = workspace.enter();
        for pid in &running_pids {
            if !pid.is_empty() {
                let _ = super::global_agent_registry().await_agent_termination(pid, None);
            }
        }
        if let Some(tasks) = tasks.as_ref() {
            request_stop_for_pids(Some(tasks), &all_pids);
            while !wait_for_member_background_tasks(Some(tasks), &all_pids, None) {
                request_stop_for_pids(Some(tasks), &all_pids);
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
        on_done();
    });
}

fn coordinate(
    binding: &Binding,
    input: &Value,
    ctx: &ToolDispatchContext,
    fs: &Arc<dyn FsBackend>,
) -> Result<String, String> {
    let action = field(input, "action")?;
    match action {
        "add" => add(binding, input, ctx, fs),
        "wake" => {
            let name = field(input, "name")?;
            if let Some(members) = binding.group_members(name)? {
                groups::wake_group(binding, name, &members, ctx, fs)
            } else {
                wake(binding, name, ctx, fs)
            }
        }
        "model" => model::change(binding, input, ctx, fs),
        "return" => return_work(binding, input, ctx, fs),
        "kill" => kill(binding, input, ctx, fs),
        _ => binding.manage(action, input, fs.as_ref()),
    }
}

fn kill(
    binding: &Binding,
    input: &Value,
    ctx: &ToolDispatchContext,
    fs: &Arc<dyn FsBackend>,
) -> Result<String, String> {
    let name = field(input, "name")?;
    if let Some(members) = binding.group_members(name)? {
        return groups::kill_group(binding, name, &members, ctx, fs);
    }
    kill_member(binding, name, ctx, fs)
}

fn kill_member(
    binding: &Binding,
    name: &str,
    ctx: &ToolDispatchContext,
    fs: &Arc<dyn FsBackend>,
) -> Result<String, String> {
    let input = json!({"action": "kill", "name": name});
    let input = &input;
    let tasks = ctx.background_tasks.clone();
    // Reserve the files while the agent or a command that it left behind can
    // still change them. The agent can end at any time from here on and clear
    // this, so nothing may set it again after the wait.
    let pids = binding.member_agent_ids(name)?;
    let agents = super::global_agent_registry();
    let live = has_active_child_tasks(tasks.as_ref(), &pids)
        || pids
            .iter()
            .any(|pid| !agents.await_end(pid, Some(std::time::Duration::ZERO)));
    let stopping = live && binding.set_member_stopping(name, true)?;
    if let Err(error) = binding.manage("kill", input, fs.as_ref()) {
        // An earlier kill can still wait for the agent.
        if live && !stopping {
            binding.set_member_stopping(name, false)?;
        }
        return Err(error);
    }
    let member = binding.describe(name)?;
    let latest = member["agentId"].as_str().unwrap_or_default().to_owned();
    let ended = if member["status"] == "killed" {
        format!("Retired member {name}")
    } else {
        format!("Stopped the latest attempt of {name}, but did not retire it, because its earlier result stays on record. To repeat it, add it again under the same name")
    };
    let requests = match binding.waiting_requests()? {
        requests if requests.is_empty() => requests,
        requests => format!(".{requests}"),
    };
    let pids = binding.member_agent_ids(name)?;
    let deadline = std::time::Instant::now() + KILL_WAIT;
    request_stop_for_pids(tasks.as_ref(), &pids);
    for pid in &pids {
        let _ = super::abort_registered_agent(pid);
    }
    if await_member_end(tasks.as_ref(), &pids, Some(deadline)) {
        // If this cannot be saved, the next saved change frees the files.
        let _ = binding.member_stopped(&latest);
        // Its agent still counted as at work when it ended.
        binding.call_for_results(tasks.as_ref());
        return Ok(format!("{ended}{requests}"));
    }
    let binding = binding.clone();
    std::thread::spawn(move || {
        while !await_member_end(tasks.as_ref(), &pids, None) {}
        let _ = binding.member_stopped(&latest);
        binding.call_for_results(tasks.as_ref());
    });
    Ok(format!(
        "{ended}. Its last command has not ended yet, so its files stay reserved until then{requests}"
    ))
}

/// Wait until these agents and the background tasks that they started ended.
pub(super) fn await_member_end(
    tasks: Option<&BackgroundTasks>,
    pids: &[String],
    deadline: Option<std::time::Instant>,
) -> bool {
    let agents = super::global_agent_registry();
    let ended = pids.iter().all(|pid| {
        let left = deadline.map(|at| at.saturating_duration_since(std::time::Instant::now()));
        agents.await_end(pid, left)
    });
    ended && wait_for_member_background_tasks(tasks, pids, deadline)
}

pub(super) fn optional<T: for<'de> serde::Deserialize<'de>>(
    input: &Value,
    key: &str,
) -> Result<Option<T>, String> {
    input
        .get(key)
        .map(from_value)
        .transpose()
        .map_err(|error| format!("Expected a valid {key}: {error}"))
}

pub(super) fn parse_rel_paths(input: &Value, key: &str) -> Result<Vec<String>, String> {
    let raw: Vec<String> = optional(input, key)?.unwrap_or_default();
    raw.iter().try_for_each(|path| one_spelling(path))?;
    raw.iter()
        .map(|path| artifact_path(std::path::Path::new(path)).filter(|path| path.len() <= 1024))
        .collect::<Option<Vec<_>>>()
        .filter(|paths| paths.len() <= 64)
        .ok_or_else(|| format!("Expected up to 64 relative {key} paths"))
}

fn parse_member_ref(input: &Value, key: &str) -> Result<Option<String>, String> {
    let Some(raw) = optional::<Option<String>>(input, key)?.flatten() else {
        return Ok(None);
    };
    let name = raw.trim().trim_start_matches('@');
    if name.is_empty() {
        return Err(format!("Expected member name in `{key}`"));
    }
    Ok(Some(name.to_owned()))
}

fn add(
    binding: &Binding,
    input: &Value,
    ctx: &ToolDispatchContext,
    fs: &Arc<dyn FsBackend>,
) -> Result<String, String> {
    let from = parse_member_ref(input, "from")?;
    let succeeds = parse_member_ref(input, "succeeds")?;
    if from.is_some() && succeeds.is_some() {
        return Err("`from` and `succeeds` cannot be used together".into());
    }
    let has_group = input.get("count").is_some_and(|v| !v.is_null())
        || input.get("shards").is_some_and(|v| !v.is_null());
    if has_group {
        if from.is_some() || succeeds.is_some() {
            return Err("`count` and `shards` cannot be used with `from` or `succeeds`".into());
        }
        if binding.mode != Mode::Swarm {
            return Err(
                "Numbered groups (`count`/`shards`) are only supported in /swarm. Nothing was saved."
                    .into(),
            );
        }
        return groups::add_group(binding, input, ctx, fs);
    }
    let channel: Option<String> = optional(input, "channel")?;
    if (from.is_some() || succeeds.is_some())
        && channel.as_deref().is_some_and(|c| !c.trim().is_empty())
    {
        return Err("`channel` cannot be used with `from` or `succeeds`".into());
    }
    let mut member = NewMember {
        name: field(input, "name")?.to_owned(),
        role: input["role"].as_str().unwrap_or("worker").to_owned(),
        brief: field(input, "brief")?.to_owned(),
        files: parse_rel_paths(input, "files")?,
        depends_on: optional(input, "depends_on")?.unwrap_or_default(),
        required: optional(input, "required")?.unwrap_or(true),
        model: model::asked(binding, input)?,
    };
    if input.get("files").is_none() && from.is_none() && succeeds.is_none() {
        if let Some(files) = binding.check_files(&member.name)? {
            member.files = files;
        }
    }
    if let Some(existing) = binding.existing_assignment_in_with_lineage(
        &member,
        channel.as_deref(),
        from.as_deref(),
        succeeds.as_deref(),
    )? {
        return Ok(existing);
    }
    let NewMember { name, model, .. } = &member;
    let model = model.as_deref();
    let route = model
        .map(|model| model::check(binding, model, ctx, fs))
        .transpose()?;
    if from.is_none() && succeeds.is_none() && binding.assignment(name).is_ok() {
        binding.recheck(&member)?;
        if let Some(route) = &route {
            binding.set_model_route(name, Some(route))?;
        }
        return wake(binding, name, ctx, fs);
    }
    launch::preflight(&member, ctx, fs)?;
    if let Some(source) = &from {
        binding.fork(&member, source)?;
    } else if let Some(old) = &succeeds {
        if model.is_none() {
            let inherited = model::effective_route(None, ctx, fs)?;
            binding.check_quota(&inherited)?;
        }
        binding.succeed(&member, old)?;
    } else {
        binding.enqueue_in(&member, channel.as_deref())?;
    }
    if let Some(route) = &route {
        binding.set_model_route(name, Some(route))?;
    }
    let started = wake(binding, name, ctx, fs);
    if started.is_err() && succeeds.is_none() {
        // The coordinator sees this error, so it may add the name again.
        // A successor has already retired the old member and absorbed its state.
        binding.withdraw(name)?;
    }
    started
}

/// Start a ready member in the coordinator's turn.
fn wake(
    binding: &Binding,
    name: &str,
    ctx: &ToolDispatchContext,
    fs: &Arc<dyn FsBackend>,
) -> Result<String, String> {
    // The run itself only refuses a member that conflicts with one at work. A
    // check also has to come after work that is ready but not started yet.
    if !binding.ready_members()?.iter().any(|ready| ready == name) {
        launch::schedule_pending_wake(binding, &Starter::Coordinator(ctx), fs);
        return Ok(binding.describe(name)?.to_string());
    }
    let started = start_member(binding, name, ctx, None, fs);
    launch::schedule_pending_wake(binding, &Starter::Coordinator(ctx), fs);
    started
}

fn return_work(
    binding: &Binding,
    input: &Value,
    ctx: &ToolDispatchContext,
    fs: &Arc<dyn FsBackend>,
) -> Result<String, String> {
    let name = field(input, "name")?;
    let reason = field(input, "reason")?;
    let scope = parse_rel_paths(input, "scope")?;
    let asked_model: Option<Option<String>> = optional::<Option<String>>(input, "model")?
        .flatten()
        .filter(|raw| !raw.trim().is_empty())
        .map(|raw| chosen_model(&raw));
    let interrupted = binding.check_return(name, reason, &scope)?;
    let member = binding.assignment(name)?;
    let target_choice = asked_model
        .as_ref()
        .map_or(member.model.as_deref(), Option::as_deref);
    let target_route = model::effective_route(target_choice, ctx, fs)?;
    binding.check_quota(&target_route)?;
    let title = format!("return {}", member.title());
    let earlier = binding.earlier_work(name)?;
    let changes = binding.changed_by_user(name, fs.as_ref())?;
    let returned = Returned {
        reason,
        scope: &scope,
        changes: &changes,
        interrupted,
        unfinished: earlier.unfinished,
        ran: earlier.ran,
    };
    let launch = Launch::new(binding, &member, title, ctx, fs).returning(returned);
    launch.start(
        |pid| {
            binding.prepare_return_with_model(
                name,
                reason,
                &scope,
                pid,
                asked_model.as_ref().map(|choice| choice.as_deref()),
                Some(&target_route),
            )?;
            // Read after the claim. No other agent of this worker can save now.
            Ok(binding.earlier_work(name)?.checkpoint)
        },
        Binding::fail_launch,
    )

pub(super) fn append_note(text: String, note: Option<&str>) -> String {
    match note {
        Some(note) if !note.is_empty() => format!("{text}\n\n{note}"),
        _ => text,
    }
}

/// How the end of an agent is reported.
pub(super) struct Completed {
    pub(super) outcome: Result<String, AgentFailure>,
    /// What stands before the result, because a notice cuts the end of a long one.
    pub(super) lead: Option<String>,
    pub(super) note: Option<String>,
    /// The coordinator needs no turn for it.
    pub(super) merged: bool,
}

pub(super) fn complete(job: &AgentJob, outcome: Result<AgentReply, AgentFailure>) -> Completed {
    let verdict = outcome.as_ref();
    let verdict = verdict.map_or(Err(Undecided::Silent), |reply| reply.verdict);
    let outcome = outcome.map(|reply| reply.text);
    let Some(a) = &job.collaboration else {
        let outcome = outcome.map_err(|failure| failure.message.into());
        return Completed {
            outcome,
            lead: None,
            note: None,
            merged: false,
        };
    };
    let tasks = job.subagent.as_ref().and_then(|s| s.tasks.as_ref());
    let waits = tasks.and_then(BackgroundTasks::result_waits);
    let mut lead = None;
    let (outcome, mut notes) = settle(job, a, outcome, verdict, waits, &mut lead);
    let saved = outcome.is_ok() && !job.abort_signal.is_aborted();
    let pids = a
        .binding
        .member_agent_ids_by_pid(&a.pid)
        .unwrap_or_else(|_| vec![a.pid.clone()]);
    if !has_active_child_tasks(tasks, &pids) {
        let _ = a.binding.member_stopped(&a.pid);
    }
    // This job still counts as active, so the session is never idle between the
    // two members, and the user cannot return the tools before this ends.
    if saved {
        let starter = Starter::Member(a, Some(job.permission_mode));
        let members = start_ready(&a.binding, &starter, &job.fs).members;
        if !members.is_empty() {
            let names: Vec<_> = members.into_iter().map(|(name, _)| name).collect();
            notes.push(format!(
                "Members started by this result: {}.",
                names.join(", ")
            ));
        }
    }
    let merged = a.binding.merge_result(&a.pid, waits, tasks);
    if let Some(tasks) = tasks {
        if waits == Some(ResultWaits::InQueue) && !merged {
            tasks.result_queued(&a.binding, &a.pid);
        }
        takeover::start_on_return(a, Some(job.permission_mode), &job.fs, tasks);
    }
    let blocked = a.binding.blocked_dependents(&a.pid).unwrap_or_default();
    if !blocked.is_empty() {
        notes.push(format!(
            "Members blocked by this result: {}.",
            blocked.join(", ")
        ));
    }
    notes.extend(a.binding.rework_limit().ok().flatten());
    let combined = (!notes.is_empty()).then(|| notes.join("\n\n"));
    let (outcome, note) = match outcome {
        Ok(text) => (Ok(text), combined),
        Err(failure) => {
            let message = append_note(failure.message, combined.as_deref());
            (Err(AgentFailure { message, ..failure }), None)
        }
    };
    Completed {
        outcome,
        lead,
        note,
        merged,
    }
}

pub(super) fn finish_stopping(job: &AgentJob) {
    let Some(a) = &job.collaboration else {
        return;
    };
    let tasks = job.subagent.as_ref().and_then(|s| s.tasks.as_ref());
    let pids = a
        .binding
        .member_agent_ids_by_pid(&a.pid)
        .unwrap_or_else(|_| vec![a.pid.clone()]);
    if !has_active_child_tasks(tasks, &pids) {
        let _ = a.binding.member_stopped(&a.pid);
    }
}

/// Record how the member's work ended, and where its result `waits`. A reviewer
/// needs a `verdict`. `lead` gets what the coordinator has to see before the result.
fn settle(
    job: &AgentJob,
    a: &Assignment,
    outcome: Result<String, AgentFailure>,
    verdict: Result<Verdict, Undecided>,
    waits: Option<ResultWaits>,
    lead: &mut Option<String>,
) -> (Result<String, AgentFailure>, Vec<String>) {
    // A stop that comes after this finds a member that ended by itself.
    let aborted = job.abort_signal.is_aborted();
    let pause = match &outcome {
        Err(AgentFailure {
            quota: Some(quota), ..
        }) if !aborted => Some(Pause::Quota(quota.clone())),
        outcome if (aborted || outcome.is_err()) && takeover::taken_over(job, a) => {
            Some(a.binding.take_over(&a.pid, job.fs.as_ref()))
        }
        _ => None,
    };
    // A run that stopped meanwhile has nothing to pause.
    if let Some(note) = pause.and_then(|pause| a.binding.pause(&a.pid, &pause).ok()) {
        if let Some(sink) = job.subagent.as_ref().and_then(SubagentLink::sink) {
            let reason = note.clone();
            sink.emit_in_scope(SubagentUpdate::Paused { reason });
        }
        let message = outcome.map_or_else(|failure| failure.message, |_| "stopped".into());
        let paused = AgentFailure {
            paused: true,
            ..message.into()
        };
        return (Err(paused), vec![note]);
    }
    let outcome = outcome.map_err(|failure| failure.message);
    // One that was stopped has no result.
    let binding = a.binding.with_result(waits.filter(|_| !aborted));
    if outcome.is_err() || aborted {
        let _ = binding.member_done(&a.pid, None, None);
        return (outcome.map_err(Into::into), Vec::new());
    }
    if let Some(detail) = environment_failure(a) {
        if let Err(error) = binding.member_environment_blocked(&a.pid, &detail) {
            return (Err(error.into()), Vec::new());
        }
        return (
            outcome.map_err(Into::into),
            vec![format!("Check stopped by its environment: {detail}. Repair it, then add the same check again. If the work itself is at fault, kill the check and return the work.")],
        );
    }
    if let (Err(why), "reviewer") = (verdict, a.role.as_str()) {
        return match binding.member_undecided(&a.pid, why) {
            Ok(()) => {
                let mut notes = vec![verdict::missing(why)];
                if matches!(binding.rework_limit(), Ok(None)) {
                    notes.push(verdict::AGAIN.into());
                }
                (outcome.map_err(Into::into), notes)
            }
            Err(error) => (Err(error.into()), Vec::new()),
        };
    }
    match evidence(job, a, outcome.as_deref().unwrap_or_default(), verdict) {
        Ok(Judged {
            evidence,
            lead: first,
            note,
            silent,
        }) => {
            // What it left in the background is not in its text yet.
            let tasks = job.subagent.as_ref().and_then(|s| s.tasks.as_ref());
            let unfinished = has_active_child_tasks(tasks, std::slice::from_ref(&a.pid));
            let text = outcome.as_deref().ok().filter(|_| !unfinished);
            let checkpoint = Some(a.pid.clone());
            let text = text.unwrap_or_default();
            match binding.member_reported(&a.pid, checkpoint, evidence, silent, text) {
                Ok(missed) => {
                    *lead = first;
                    let notes = note.into_iter().chain(missed).collect();
                    (outcome.map_err(Into::into), notes)
                }
                Err(error) => (Err(error.into()), Vec::new()),
            }
        }
        Err(error) => {
            if let Err(done_err) = binding.member_done(&a.pid, None, None) {
                return (Err(done_err.into()), Vec::new());
            }
            (Err(error.into()), Vec::new())
        }
    }
}

/// What the member's work proves.
struct Judged {
    /// `None` for work and failed checks.
    evidence: Option<String>,
    /// What the coordinator has to know about files that were rewritten during the
    /// check, and about commands that failed or were refused.
    lead: Option<String>,
    /// Why a check gave no evidence.
    note: Option<String>,
    /// The verifier did not report a failure itself.
    silent: bool,
}

fn evidence(
    job: &AgentJob,
    a: &Assignment,
    reply: &str,
    verdict: Result<Verdict, Undecided>,
) -> Result<Judged, String> {
    let fs = job.fs.as_ref();
    let store = agent_store_dir(fs)?;
    let session = Session::load_from_path_with(fs, agent_session_path(&store, &a.pid, fs))
        .map_err(|e| e.to_string())?;
    let mut refused = None;
    let mut note = None;
    let evidence = match a.role.as_str() {
        "reviewer" => (verdict == Ok(Verdict::Approved)).then(|| a.pid.clone()),
        "verifier" => {
            let calls = refused::of(a, &session, fs.host_workspace_root().as_deref());
            let evidence = verifier_evidence(a, &calls, reply);
            if evidence.is_some() {
                refused = calls.describe();
            } else {
                note = Some(missing_evidence(a, &calls, reply));
            }
            evidence
        }
        _ => None,
    };
    let rewritten = match &a.baseline {
        Some(baseline) => {
            let rewritten = a.binding.compare_check(baseline, fs).map_err(|reason| {
                format!("The workspace changed during verification: {reason}. Review the changes, then add this check again under its name.")
            })?;
            a.binding.record_artifacts(&a.pid, baseline.clone())?;
            rewritten
        }
        None => None,
    };
    let refused = refused.map(|refused| format!("Refused, so not run: {refused}."));
    let proves = evidence.is_some();
    let expected = expected_failures(a).filter(|_| proves);
    let expected = expected.map(|expected| format!("Expected to fail: {expected}."));
    let failed = named(a, Check::failed).filter(|_| proves);
    let failed =
        failed.map(|failed| format!("Failed, but the verifier accepts the work: {failed}."));
    let hides = named(a, Check::hides).filter(|_| proves);
    let hides = hides.map(|hides| format!("Can hide a failure, so not counted: {hides}."));
    let facts: Vec<_> = rewritten
        .into_iter()
        .chain(expected)
        .chain(failed)
        .chain(hides)
        .chain(refused)
        .collect();
    let evidence = evidence.map(|evidence| [&[evidence], facts.as_slice()].concat().join(" · "));
    Ok(Judged {
        evidence,
        lead: (!facts.is_empty()).then(|| facts.join(" ")),
        note,
        silent: a.role == "verifier" && !verifier_rejected(reply),
    })
}

/// The commands that passed because they failed. The verifier alone decided that they
/// have to, so a person has to see them. `None` if there are none.
fn expected_failures(a: &Assignment) -> Option<String> {
    named(a, |check| check.expected && check.proves())
}

/// The commands of the check for which `which` holds. `None` if there are none.
fn named(a: &Assignment, which: impl Fn(&Check) -> bool) -> Option<String> {
    let checks = a.checks();
    let checks = effective_checks(&checks).into_iter();
    let commands = quote_commands(checks.filter(|c| which(c)).map(|c| c.command.as_str()));
    (!commands.is_empty()).then_some(commands)
}

fn is_executed_check(check: &Check) -> bool {
    !(check.refusal.is_some()
        || check.exit_code.is_none()
            && check.background.is_none()
            && check.failure_kind == Some(ToolFailureKind::InvalidInput))
}

/// A check that could not run says nothing about the work, unless another one
/// ran and failed. Only the required commands count when the task declares
/// them, and only tests if some passed, each by its latest run.
fn environment_failure(a: &Assignment) -> Option<String> {
    if a.role != "verifier" {
        return None;
    }
    let checks = a.checks();
    let proven = a.proven(&effective_checks(&checks));
    let counts = |check: &Check| match a.required_checks.as_slice() {
        [] => !proven || a.has_to_pass(check),
        required => required.contains(&check.command),
    };
    let mut latest = BTreeMap::new();
    for check in checks.iter().filter(|check| is_executed_check(check)) {
        if counts(check) {
            latest.insert(check.command.as_str(), check);
        }
    }
    let mut stopped = None;
    for (command, check) in latest {
        if check.failure_kind == Some(ToolFailureKind::Environment) {
            stopped.get_or_insert(command);
        } else if check.failed() {
            return None;
        }
    }
    let command: String = stopped?.chars().take(80).collect();
    Some(format!("`{command}` could not run"))
}

/// Keep every background command and the latest foreground run of each command,
/// in the order each command first ran. One that can hide a failure is left out if
/// the same check then passed by itself.
fn effective_checks(checks: &[Check]) -> Vec<&Check> {
    let mut latest_fg = BTreeMap::new();
    for (idx, check) in checks.iter().enumerate() {
        if is_executed_check(check) && check.background.is_none() {
            latest_fg.insert(check.command.as_str(), idx);
        }
    }
    let mut seen_fg = std::collections::BTreeSet::new();
    let mut out = Vec::with_capacity(checks.len());
    for check in checks {
        if !is_executed_check(check) {
            continue;
        }
        if check.background.is_some() {
            out.push(check);
        } else if seen_fg.insert(check.command.as_str()) {
            let latest = latest_fg[check.command.as_str()];
            if !checks::repeated(checks, latest) {
                out.push(&checks[latest]);
            }
        }
    }
    out
}

fn verifier_rejected(reply: &str) -> bool {
    if reply.contains("VERIFICATION_FAILED") {
        return true;
    }
    let Some(first) = reply
        .lines()
        .map(|line| {
            line.trim_start_matches(['#', '*', '`', ' ', '\t'])
                .trim_end()
        })
        .find(|line| !line.is_empty())
    else {
        return false;
    };
    let lower = first.to_ascii_lowercase();
    let starts_word = |prefix: &str| {
        lower
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.is_empty() || !rest.as_bytes()[0].is_ascii_alphanumeric())
    };
    ["fail", "failed", "verification failed"]
        .into_iter()
        .any(starts_word)
}

/// Whether the latest foreground run of this command proves it.
fn shown(checks: &[&Check], command: &str) -> bool {
    checks
        .iter()
        .any(|check| check.command == command && check.proves())
}

/// Tell the coordinator what to correct, so that it does not have to guess.
fn missing_evidence(a: &Assignment, refused: &Refused, reply: &str) -> String {
    let expected = expected_failures(a);
    let raw_checks = a.checks();
    let checks = effective_checks(&raw_checks);
    let rejected = verifier_rejected(reply);
    let quote = |command: &str| quote_commands([command]);
    let required = &a.required_checks;
    let ran = |command: &str| {
        let mut foreground = checks.iter().filter(|check| check.background.is_none());
        foreground.any(|check| check.command == command)
    };
    let mut problems: Vec<String> = required
        .iter()
        .filter(|required| !ran(required) && !refused.contains(required))
        .map(|required| {
            format!(
                "{} did not run by itself in the foreground",
                quote(required)
            )
        })
        .collect();
    let mut form = !problems.is_empty();
    let proven = a.proven(&checks);
    // Beside passing tests, this failure would count for nothing.
    let mut untested = false;
    let counts = |check: &&&Check| check.failed() || a.spoils(check, proven);
    for check in checks.iter().filter(counts) {
        let command = quote(&check.command);
        match check.hidden {
            _ if check.background.is_some() => {
                problems.push(format!("{command} failed in the background"));
            }
            _ if check.exit_code.is_none() => {
                problems.push(format!("{command} has no exit code"));
                form = true;
            }
            _ if !check.passed() => {
                problems.push(format!("{command} failed"));
            }
            Some(reason) => {
                problems.push(format!("{command} can hide a failure: {reason}"));
                form = true;
            }
            None => {}
        }
        untested |= required.is_empty() && !proven && check.failed() && !a.has_to_pass(check);
    }
    if rejected {
        problems.push("the verifier reported a failure".into());
    }
    let mut advice = Vec::new();
    let refusals = refused.describe();
    if problems.is_empty() {
        if refused.unclear {
            problems.push("a shell call did not end normally".into());
        } else if refusals.is_some() || expected.is_some() {
            untested = true;
        } else if checks.is_empty() {
            problems.push("no shell command ran".into());
        } else {
            problems.push("no command finished in the foreground".into());
        }
        form = !untested;
    }
    if untested {
        problems.extend(expected.map(|expected| format!("expected to fail: {expected}")));
        problems.push("no command of a known test tool passed, and beside a command that failed or was refused, only that or a command that the task names shows that the work is right".into());
        advice.push("also run the tests, for example with `cargo test`, `npm test` or `python3 -m pytest`, or do without what failed or was refused");
    }
    if form {
        advice.push("run each command by itself in the foreground, and start only servers in the background");
    }
    if let Some(refusals) = refusals {
        problems.push(format!("refused, so not run: {refusals}"));
        advice.push("replace the refused commands with ones that nobody refuses, or ask the user to allow them");
    }
    let failed = rejected
        || checks.iter().any(|check| {
            check.failed() && (check.exit_code.is_some() || check.background.is_some())
        });
    let first = if failed {
        "If the work is at fault, return it to its worker, then add this check again under the same name. Otherwise,"
    } else {
        "Next,"
    };
    let mut brief = "with a revised brief that keeps its tests".to_owned();
    if !advice.is_empty() {
        brief = format!("{brief}: {}", advice.join("; "));
    }
    format!(
        "This check gave no evidence: {}. {first} add this check again under the same name, {brief}.",
        problems.join("; ")
    )
}

/// The commands that prove the work. Beside required checks or tests that passed by
/// themselves, only another one of these can take the evidence. Without them, every command
/// has to pass by its latest foreground run, none can have been refused, and none can have
/// passed because it failed, as work that cannot even start does.
fn verifier_evidence(a: &Assignment, refused: &Refused, reply: &str) -> Option<String> {
    if verifier_rejected(reply) || refused.unclear || a.refused_shell.load(Ordering::Acquire) {
        return None;
    }
    let raw_checks = a.checks();
    let checks = effective_checks(&raw_checks);
    let proven = a.proven(&checks);
    let plain = a.required_checks.is_empty()
        && refused.is_empty()
        && !checks.iter().any(|check| check.expected);
    let spoiled = checks.iter().any(|check| a.spoils(check, proven));
    let proofs = checks.iter().filter(|c| c.proves() && !c.expected);
    let proofs = quote_commands(proofs.map(|check| check.command.as_str()));
    ((proven || plain) && !spoiled && !proofs.is_empty()).then_some(proofs)
}
