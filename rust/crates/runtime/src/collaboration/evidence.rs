//! Recheck bounded, workspace-relative deliverables before admitting a verdict.
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::Read as _;
use std::path::{Component, Path, PathBuf};

use crate::agent_mailbox::neutralize_untrusted_markup;
use crate::fs_backend::{FsBackend, FsMetadata};
use crate::workspace_mark::{changes, other_dirty_digest, short, Mark};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

use super::{peer::Remote, Binding, Run};

const VERIFICATION_BUDGET_BYTES: u64 = 64 * 1024 * 1024;
const VERIFICATION_CHUNK_BYTES: usize = 64 * 1024;
const MAX_EXPANDED_FILES: usize = 512;
const MAX_EXPANDED_DIRS: usize = 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Artifacts {
    revision: u64,
    /// Digest by path. `None` records a file that was written and later removed.
    files: BTreeMap<String, Option<String>>,
    /// The commit that everything else in the workspace was based on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    head: Option<String>,
    /// Digest of dirty/untracked Git files outside `files`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    other_dirty: Option<String>,
}

impl Binding {
    /// Only read the declared deliverables. Resolve through the actual tool
    /// backend so a managed host observes the same mounted files as its tools.
    pub fn artifacts(&self, fs: &dyn FsBackend) -> Result<Artifacts, String> {
        let (revision, paths, remote) = self.update(|run| {
            let remote = run.remote.clone().filter(Remote::confirmed);
            Ok((run.revision, run.deliverables(), remote))
        })?;
        let delivery = remote
            .as_ref()
            .map(|remote| remote.delivery_files(fs))
            .transpose()?;
        // A peer chooses some of the names an error can quote to the model.
        Artifacts::capture(fs, revision, paths, delivery)
            .map_err(|error| neutralize_untrusted_markup(&error))
    }
}

/// The delivered files now, and why the workspace is no longer on the commit of
/// each check. Git answers before the run is locked.
pub(super) struct Observed {
    pub(super) artifacts: Artifacts,
    moves: BTreeMap<Option<String>, Option<String>>,
}

impl Observed {
    pub(super) fn new(binding: &Binding, fs: &dyn FsBackend) -> Result<Self, String> {
        let artifacts = binding.artifacts(fs)?;
        let heads: Vec<_> = binding.update(|run| {
            let checked = run.members.values().filter_map(|m| m.artifacts.as_ref());
            Ok(checked.map(|a| a.head.clone()).collect())
        })?;
        let mut moves = BTreeMap::new();
        for head in heads {
            moves
                .entry(head)
                .or_insert_with_key(|head| artifacts.moved_from(head.as_ref(), fs));
        }
        Ok(Self { artifacts, moves })
    }

    pub(super) fn head_move(&self, earlier: &Artifacts) -> Option<String> {
        // A check that ended since then has not been compared.
        let unknown = || Some("the Git HEAD of the check was not compared".into());
        self.moves
            .get(&earlier.head)
            .cloned()
            .unwrap_or_else(unknown)
    }

    pub(super) fn head_moved(&self, earlier: &Artifacts) -> bool {
        self.head_move(earlier).is_some()
    }

    pub(super) fn outdates(&self, checked: &Artifacts) -> Option<String> {
        checked.outdated_with(&self.artifacts, |_| self.head_move(checked))
    }

    pub(super) fn scoped_outdates(
        &self,
        checked: &Artifacts,
        files: &[String],
        covered: impl Fn(&str, Option<&Option<String>>) -> bool,
    ) -> Option<String> {
        let checked_by_key = index_digests(checked.digests());
        let now_by_key = index_digests(self.artifacts.digests());
        let mut seen = BTreeSet::new();
        for (key, (display, _)) in checked_by_key.iter().chain(now_by_key.iter()) {
            if !seen.insert(key.as_ref()) {
                continue;
            }
            if !files.iter().any(|scope| super::path_within(scope, display)) {
                continue;
            }
            let before = checked_by_key.get(key).map(|(_, digest)| *digest);
            let now = now_by_key.get(key).map(|(_, digest)| *digest);
            if before.and_then(Option::as_deref) != now.and_then(Option::as_deref)
                && !covered(display, now)
            {
                let path = neutralize_untrusted_markup(&json!(display).to_string());
                return Some(format!("{path} changed"));
            }
        }
        self.head_move(checked)
    }
}

fn index_digests(
    files: &BTreeMap<String, Option<String>>,
) -> BTreeMap<Cow<'_, str>, (&str, &Option<String>)> {
    files
        .iter()
        .map(|(path, digest)| (super::path_key(path), (path.as_str(), digest)))
        .collect()
}

/// Paths to check, and whether each one may be absent.
pub(crate) type Deliverables = BTreeMap<String, bool>;

impl Run {
    /// A declared file must exist. A path that file tools only targeted may have
    /// been renamed or deleted since, or never created by a failed edit. A killed
    /// member's edits remain in the workspace, so they stay under review. A member
    /// that has not started, or that the run can finish without, may own a file
    /// that was never created.
    pub(super) fn deliverables(&self) -> Deliverables {
        let mut by_key = BTreeMap::<String, (String, bool)>::new();
        for member in self.members.values() {
            for path in &member.written {
                let key = super::path_key(path).into_owned();
                by_key.entry(key).or_insert_with(|| (path.clone(), true));
            }
            if member.status != "killed" {
                let may_be_absent = member.generation == 0 || !member.required;
                for path in &member.files {
                    let key = super::path_key(path).into_owned();
                    by_key
                        .entry(key)
                        .and_modify(|(display, absent)| {
                            display.clone_from(path);
                            *absent &= may_be_absent;
                        })
                        .or_insert_with(|| (path.clone(), may_be_absent));
                }
            }
        }
        by_key.into_values().collect()
    }
}

struct CaptureState<'a> {
    fs: &'a dyn FsBackend,
    delivery_by_key: BTreeMap<String, &'a String>,
    budget: u64,
    expanded_files: usize,
    expanded_dirs: usize,
    files_by_key: BTreeMap<String, (String, Option<String>)>,
}

impl CaptureState<'_> {
    fn capture_regular_file(
        &mut self,
        path: &str,
        full: &str,
        metadata: &FsMetadata,
        path_norm_key: &str,
    ) -> Result<String, String> {
        if !metadata.is_file || metadata.is_dir || metadata.len > self.budget {
            return Err(format!(
                "Expected a regular file within the 64 MiB verification budget: {}",
                json!(path)
            ));
        }
        let mut reader = self.fs.open_snapshot(full).map_err(|e| e.to_string())?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; VERIFICATION_CHUNK_BYTES];
        let mut total: u64 = 0;
        loop {
            let read = match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(read) => read,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error.to_string()),
            };
            total = total.saturating_add(u64::try_from(read).unwrap_or(u64::MAX));
            if total > metadata.len {
                return Err(format!(
                    "Artifact changed during verification: {}",
                    json!(path)
                ));
            }
            hasher.update(&buf[..read]);
        }
        if total != metadata.len {
            return Err(format!(
                "Artifact changed during verification: {}",
                json!(path)
            ));
        }
        self.budget -= metadata.len;
        let digest = format!("{:x}", hasher.finalize());
        if self
            .delivery_by_key
            .get(path_norm_key)
            .is_some_and(|value| *value != &digest)
        {
            return Err(format!("Peer artifact mismatch: {}", json!(path)));
        }
        Ok(digest)
    }

    fn capture_directory(
        &mut self,
        root_rel: &str,
        root_key: String,
        root_full: String,
        root_host: Option<PathBuf>,
        may_be_absent: bool,
    ) -> Result<(), String> {
        let mut queue = VecDeque::from([(root_rel.to_owned(), root_full, root_host)]);
        let mut found_regular_files = 0usize;
        while let Some((dir_rel, dir_full, dir_host)) = queue.pop_front() {
            if self.expanded_dirs >= MAX_EXPANDED_DIRS {
                return Err(format!(
                    "Declared directory exceeds the {MAX_EXPANDED_DIRS}-directory verification limit: {}",
                    json!(root_rel)
                ));
            }
            self.expanded_dirs += 1;
            let mut entries = self
                .fs
                .readdir(&dir_full)
                .map_err(|e| format!("Cannot check {}: {e}", json!(dir_rel)))?;
            entries.sort_by(|a, b| a.name.cmp(&b.name));
            for entry in entries {
                if entry.name.is_empty()
                    || matches!(entry.name.as_str(), "." | "..")
                    || entry.name.contains(['/', '\\'])
                    || entry.name.eq_ignore_ascii_case(".git")
                    || entry.name.eq_ignore_ascii_case(".scode")
                    || entry.name.eq_ignore_ascii_case(".sudocode-agents")
                {
                    continue;
                }
                let child_rel = format!("{dir_rel}/{}", entry.name);
                let child_full = self.fs.join_path(&dir_full, &entry.name);
                let child_host = dir_host.as_ref().map(|host| host.join(&entry.name));
                if let Some(host_path) = &child_host {
                    if std::fs::symlink_metadata(host_path)
                        .is_ok_and(|meta| meta.file_type().is_symlink())
                    {
                        return Err(format!(
                            "Artifact crosses a symbolic link: {}",
                            json!(child_rel)
                        ));
                    }
                }
                let meta = self
                    .fs
                    .symlink_metadata(&child_full)
                    .map_err(|e| format!("Cannot check {}: {e}", json!(child_rel)))?;
                if meta.is_symlink {
                    return Err(format!(
                        "Artifact crosses a symbolic link: {}",
                        json!(child_rel)
                    ));
                }
                if meta.is_dir {
                    queue.push_back((child_rel, child_full, child_host));
                } else if meta.is_file {
                    found_regular_files += 1;
                    let child_key = super::path_key(&child_rel).into_owned();
                    if self
                        .files_by_key
                        .get(&child_key)
                        .is_some_and(|(_, digest)| digest.is_some())
                    {
                        continue;
                    }
                    if self.expanded_files >= MAX_EXPANDED_FILES {
                        return Err(format!(
                            "Declared directory exceeds the {MAX_EXPANDED_FILES}-file verification limit: {}",
                            json!(root_rel)
                        ));
                    }
                    self.expanded_files += 1;
                    let digest =
                        self.capture_regular_file(&child_rel, &child_full, &meta, &child_key)?;
                    self.files_by_key
                        .insert(child_key, (child_rel, Some(digest)));
                } else {
                    return Err(format!(
                        "Expected a regular file within the 64 MiB verification budget: {}",
                        json!(child_rel)
                    ));
                }
            }
        }
        if found_regular_files == 0 {
            if may_be_absent {
                self.files_by_key
                    .entry(root_key)
                    .or_insert_with(|| (root_rel.to_owned(), None));
            } else {
                return Err(format!(
                    "Declared directory contains no regular files: {}",
                    json!(root_rel)
                ));
            }
        }
        Ok(())
    }

    fn capture_path(
        &mut self,
        root: &str,
        host_root: Option<&Path>,
        path_norm_key: String,
        path: String,
        may_be_absent: bool,
    ) -> Result<(), String> {
        let mut full = root.to_owned();
        let mut host_full = host_root.map(Path::to_path_buf);
        for component in Path::new(&path).components() {
            let Component::Normal(part) = component else {
                return Err(format!(
                    "Expected a workspace-relative artifact: {}",
                    json!(path)
                ));
            };
            if let Some(host_dir) = &mut host_full {
                host_dir.push(part);
                if std::fs::symlink_metadata(&*host_dir)
                    .is_ok_and(|meta| meta.file_type().is_symlink())
                {
                    return Err(format!("Artifact crosses a symbolic link: {}", json!(path)));
                }
            }
            full = self
                .fs
                .join_path(&full, part.to_str().ok_or("Invalid artifact name")?);
            let metadata = match self.fs.symlink_metadata(&full) {
                Ok(metadata) => metadata,
                Err(e)
                    if may_be_absent
                        && matches!(
                            e.kind(),
                            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                        ) =>
                {
                    self.files_by_key
                        .entry(path_norm_key)
                        .or_insert((path, None));
                    return Ok(());
                }
                Err(e) => return Err(format!("Cannot check {}: {e}", json!(path))),
            };
            if metadata.is_symlink {
                return Err(format!("Artifact crosses a symbolic link: {}", json!(path)));
            }
        }
        let metadata = self.fs.stat(&full).map_err(|e| e.to_string())?;
        if metadata.is_dir {
            if self.delivery_by_key.contains_key(&path_norm_key) {
                return Err(format!(
                    "Expected a regular file within the 64 MiB verification budget: {}",
                    json!(path)
                ));
            }
            return self.capture_directory(&path, path_norm_key, full, host_full, may_be_absent);
        }
        if self
            .files_by_key
            .get(&path_norm_key)
            .is_some_and(|(_, digest)| digest.is_some())
        {
            return Ok(());
        }
        let digest = self.capture_regular_file(&path, &full, &metadata, &path_norm_key)?;
        self.files_by_key
            .insert(path_norm_key, (path, Some(digest)));
        Ok(())
    }
}

impl Artifacts {
    pub(crate) fn capture(
        fs: &dyn FsBackend,
        revision: u64,
        paths: Deliverables,
        delivery: Option<&BTreeMap<String, String>>,
    ) -> Result<Self, String> {
        Self::capture_inner(fs, revision, paths, delivery, true)
    }

    /// Capture only the requested deliverables (and Git HEAD), skipping the
    /// unrelated-dirty-files workspace scan when the caller never checks
    /// `other_dirty`.
    pub(crate) fn capture_files(
        fs: &dyn FsBackend,
        revision: u64,
        paths: Deliverables,
        delivery: Option<&BTreeMap<String, String>>,
    ) -> Result<Self, String> {
        Self::capture_inner(fs, revision, paths, delivery, false)
    }

    fn capture_inner(
        fs: &dyn FsBackend,
        revision: u64,
        paths: Deliverables,
        delivery: Option<&BTreeMap<String, String>>,
        track_other_dirty: bool,
    ) -> Result<Self, String> {
        let mut paths_by_key = BTreeMap::<String, (String, bool)>::new();
        for (path, may_be_absent) in paths {
            let key = super::path_key(&path).into_owned();
            paths_by_key
                .entry(key)
                .and_modify(|(_, absent)| *absent &= may_be_absent)
                .or_insert((path, may_be_absent));
        }
        let mut delivery_by_key = BTreeMap::new();
        if let Some(expected) = delivery {
            for (path, digest) in expected {
                let key = super::path_key(path).into_owned();
                delivery_by_key.insert(key.clone(), digest);
                paths_by_key
                    .entry(key)
                    .and_modify(|(display, absent)| {
                        display.clone_from(path);
                        *absent = false;
                    })
                    .or_insert_with(|| (path.clone(), false));
            }
        }
        let root = fs.working_root().map_err(|e| e.to_string())?;
        let host_root = fs.host_workspace_root();
        let mut state = CaptureState {
            fs,
            delivery_by_key,
            budget: VERIFICATION_BUDGET_BYTES,
            expanded_files: 0,
            expanded_dirs: 0,
            files_by_key: BTreeMap::new(),
        };
        for (path_norm_key, (path, may_be_absent)) in paths_by_key {
            state.capture_path(
                &root,
                host_root.as_deref(),
                path_norm_key,
                path,
                may_be_absent,
            )?;
        }
        let head = host_root
            .as_deref()
            .and_then(Mark::capture)
            .map(|mark| mark.head);
        let other_dirty = if track_other_dirty {
            host_root.as_deref().and_then(|root| {
                let mut covered_keys: BTreeSet<String> =
                    state.files_by_key.keys().cloned().collect();
                add_runtime_state_keys(root, &mut covered_keys);
                other_dirty_digest(root, &covered_keys)
            })
        } else {
            None
        };
        let files: BTreeMap<String, Option<String>> = state.files_by_key.into_values().collect();
        Ok(Artifacts {
            revision,
            files,
            head,
            other_dirty,
        })
    }

    /// Why a verdict on this snapshot does not cover `now`, if it does not.
    /// Committing the checked files keeps it. Moving to a commit that changes
    /// anything else does not, because the check ran against other code.
    pub fn outdated(&self, now: &Self, fs: &dyn FsBackend) -> Option<String> {
        self.outdated_with(now, |head| now.moved_from(head, fs))
    }

    /// `outdated` for a caller that must not wait for Git.
    pub(super) fn outdated_with(
        &self,
        now: &Self,
        moved_from: impl FnOnce(Option<&String>) -> Option<String>,
    ) -> Option<String> {
        if self.revision != now.revision {
            return Some("work was assigned after the check".into());
        }
        if let Some(moved) = moved_from(self.head.as_ref()) {
            return Some(moved);
        }
        let before_by_key = index_digests(&self.files);
        let now_by_key = index_digests(&now.files);
        let mut seen = BTreeSet::new();
        for (key, (display, _)) in before_by_key.iter().chain(now_by_key.iter()) {
            if !seen.insert(key.as_ref()) {
                continue;
            }
            let before = before_by_key.get(key).map(|(_, digest)| *digest);
            let after = now_by_key.get(key).map(|(_, digest)| *digest);
            if before.and_then(Option::as_deref) != after.and_then(Option::as_deref) {
                // A peer can choose this name.
                let path = neutralize_untrusted_markup(&json!(display).to_string());
                return Some(format!("{path} changed"));
            }
        }
        if self.other_dirty != now.other_dirty {
            return Some("other workspace files changed".to_owned());
        }
        None
    }

    /// Whether the workspace left the commit `head` for one that changes files
    /// outside this snapshot.
    pub(crate) fn moved_from(&self, head: Option<&String>, fs: &dyn FsBackend) -> Option<String> {
        let (Some(old), Some(new)) = (head, self.head.as_ref()) else {
            return (head != self.head.as_ref()).then(|| "the Git HEAD changed".into());
        };
        if old == new {
            return None;
        }
        let only_checked_files = fs
            .host_workspace_root()
            .and_then(|root| changes(&root, old, new))
            .is_some_and(|changes| {
                changes.outside == 0
                    && changes.files.iter().all(|file| {
                        self.files
                            .keys()
                            .any(|checked| super::path_key(checked) == super::path_key(file))
                    })
            });
        (!only_checked_files).then(|| {
            format!(
                "HEAD moved from {} to {}, which changes other files",
                short(old),
                short(new)
            )
        })
    }

    pub(crate) fn head(&self) -> Option<&String> {
        self.head.as_ref()
    }

    /// One digest of all files and their paths.
    pub(crate) fn digest(&self) -> String {
        let normalized: BTreeMap<_, _> = self
            .files
            .iter()
            .map(|(path, digest)| (super::path_key(path), digest))
            .collect();
        format!("{:x}", Sha256::digest(json!(normalized).to_string()))
    }

    /// Read-only view of all captured digests (`None` records a removed path).
    #[must_use]
    pub fn digests(&self) -> &BTreeMap<String, Option<String>> {
        &self.files
    }

    /// Digests of the files that exist. A removed file cannot be delivered.
    pub(super) fn into_files(self) -> BTreeMap<String, String> {
        self.files
            .into_iter()
            .filter_map(|(path, digest)| Some((path, digest?)))
            .collect()
    }
}

impl Binding {
    pub fn record_artifacts(&self, pid: &str, artifacts: Artifacts) -> Result<(), String> {
        self.update(|run| {
            let member = run
                .members
                .values_mut()
                .find(|m| m.agent_id == pid && m.status == "working")
                .ok_or("Stale verification generation")?;
            if member.revision != artifacts.revision {
                return Err("Verification revision changed".into());
            }
            member.artifacts = Some(artifacts);
            Ok(())
        })
    }

    /// Drop a claim whose file was not touched, and record the path a tool wrote.
    /// That file exists by now, so neither a kill nor the claim limit may hide it.
    pub fn settle_write(
        &self,
        pid: &str,
        untouched: Option<&str>,
        actual: Option<&str>,
    ) -> Result<(), String> {
        self.update(|run| {
            let member = run
                .members
                .values_mut()
                .find(|m| m.agent_id == pid)
                .ok_or("Unknown worker")?;
            member.written.retain(|path| {
                untouched.is_none_or(|u| super::path_key(path) != super::path_key(u))
            });
            if let Some(path) = actual {
                let key = super::path_key(path);
                if !member
                    .written
                    .iter()
                    .any(|written| super::path_key(written) == key)
                {
                    member.written.push(path.to_owned());
                }
                run.invalidate_checks_for_file(path);
            }
            Ok(())
        })
    }

    /// Claim a path before a file tool runs.
    /// Returns whether this call added the claim.
    pub fn record_write(&self, pid: &str, path: &str) -> Result<bool, String> {
        self.update(|run| {
            if run.members.values().any(|m| {
                m.agent_id != pid && m.at_work() && m.paths().any(|p| super::paths_overlap(p, path))
            }) {
                return Err("Another active worker owns this artifact".into());
            }
            let member = run
                .members
                .values_mut()
                .find(|m| m.agent_id == pid && m.status == "working" && m.role == "worker")
                .ok_or("Only an active worker may claim a write")?;
            let key = super::path_key(path);
            if let Some(scope) = &member.return_scope {
                if !scope
                    .iter()
                    .any(|allowed| super::path_within(allowed, path))
                {
                    return Err(format!("Write outside targeted return scope: {path}"));
                }
            }
            if member.written.iter().any(|p| super::path_key(p) == key) {
                return Ok(false);
            }
            if member.written.len() >= 64 {
                return Err("Too many artifacts for one assignment".into());
            }
            member.written.push(path.to_owned());
            Ok(true)
        })
    }
}

/// Exclude runtime-owned config/cache/state directories when they happen to be
/// nested inside a Git workspace (for example a `$HOME` dotfiles repository or
/// an isolated `SUDO_CODE_CONFIG_HOME` subdirectory).
fn add_runtime_state_keys(root: &Path, covered_keys: &mut BTreeSet<String>) {
    let Ok(canon_root) = root.canonicalize() else {
        return;
    };
    let mut candidates = vec![
        root.join(crate::config::default_config_home()),
        crate::config::project_config_dir(root),
    ];
    if let Some(home) = crate::user_paths::home_dir() {
        candidates.push(home.join(".scode"));
        candidates.push(home.join(".nexus"));
    }
    for var in ["SUDOCODE_MEMORY_DIR", "SUDOCODE_TODO_STORE"] {
        if let Some(path) = std::env::var_os(var).filter(|v| !v.is_empty()) {
            candidates.push(root.join(path));
        }
    }
    let mut visited = 0usize;
    for candidate in candidates {
        let Ok(canon) = candidate.canonicalize() else {
            continue;
        };
        let Ok(rel_root) = canon.strip_prefix(&canon_root) else {
            continue;
        };
        if rel_root.as_os_str().is_empty() {
            continue;
        }
        let already_ignored = rel_root
            .components()
            .next()
            .and_then(|comp| comp.as_os_str().to_str())
            .is_some_and(|seg| {
                seg.eq_ignore_ascii_case(".scode") || seg.eq_ignore_ascii_case(".sudocode-agents")
            });
        if already_ignored {
            continue;
        }
        collect_host_rel_keys(&canon_root, &canon, covered_keys, &mut visited);
    }
}

fn collect_host_rel_keys(
    canon_root: &Path,
    target: &Path,
    covered_keys: &mut BTreeSet<String>,
    visited: &mut usize,
) {
    const MAX_RUNTIME_STATE_ENTRIES: usize = 4096;
    let Ok(meta) = std::fs::symlink_metadata(target) else {
        return;
    };
    if meta.file_type().is_symlink() {
        return;
    }
    if !meta.is_dir() {
        if let Some(rel) = target
            .strip_prefix(canon_root)
            .ok()
            .and_then(super::artifact_path)
        {
            covered_keys.insert(super::path_key(&rel).into_owned());
        }
        return;
    }
    let mut queue = VecDeque::from([target.to_path_buf()]);
    while let Some(dir) = queue.pop_front() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if *visited >= MAX_RUNTIME_STATE_ENTRIES {
                return;
            }
            *visited += 1;
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                queue.push_back(path);
            } else if let Some(rel) = path
                .strip_prefix(canon_root)
                .ok()
                .and_then(super::artifact_path)
            {
                covered_keys.insert(super::path_key(&rel).into_owned());
            }
        }
    }
}
