//! Recheck bounded, workspace-relative deliverables before admitting a verdict.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path};

use crate::agent_mailbox::{neutralize_untrusted_markup, untrusted_json};
use crate::fs_backend::FsBackend;
use crate::workspace_mark::{changes, first_names, short, Mark};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

use super::{peer::Remote, Binding, Member, Run};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Artifacts {
    revision: u64,
    /// Digest by path. `None` records a file that was written and later removed.
    files: BTreeMap<String, Option<String>>,
    /// The commit that everything else in the workspace was based on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    head: Option<String>,
    /// The stamps of the files that exist. A check compares them only with those
    /// at its own end, so nobody saves them.
    #[serde(skip)]
    stamps: BTreeMap<String, Stamp>,
}

/// When a file was last changed. A write that restores the content shows here only.
type Stamp = (i64, i64);

fn stamp(file: &Path) -> Option<Stamp> {
    let metadata = std::fs::symlink_metadata(file).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        // Unlike the modification time, no program sets this one back.
        Some((metadata.ctime(), metadata.ctime_nsec()))
    }
    #[cfg(not(unix))]
    {
        let time = metadata.modified().ok()?;
        let time = time.duration_since(std::time::UNIX_EPOCH).ok()?;
        let seconds = i64::try_from(time.as_secs()).ok()?;
        Some((seconds, time.subsec_nanos().into()))
    }
}

impl Binding {
    /// Only read the declared deliverables. Resolve through the actual tool
    /// backend so a managed host observes the same mounted files as its tools.
    pub fn artifacts(&self, fs: &dyn FsBackend) -> Result<Artifacts, String> {
        let (revision, mut paths, remote, reworked) = self.update(|run| {
            let remote = run.remote.clone().filter(Remote::confirmed);
            Ok((run.revision, run.deliverables(), remote, run.reworked()))
        })?;
        let mut delivery = remote
            .as_ref()
            .map(|remote| remote.delivery_files(fs).cloned())
            .transpose()?;
        if let Some(expected) = &mut delivery {
            // Local work replaced these files, so their current content counts.
            expected.retain(|path, _| {
                if !reworked.includes(path) {
                    return true;
                }
                // They may be gone too, unless a worker declared that they exist.
                let key = super::path_key(path);
                let known = paths.iter_mut().find(|(p, _)| super::path_key(p) == key);
                if let Some((_, may_be_absent)) = known {
                    *may_be_absent |= !reworked.declared.contains(key.as_ref());
                } else {
                    paths.insert(path.clone(), true);
                }
                false
            });
        }
        // A peer chooses some of the names an error can quote to the model.
        Artifacts::capture(fs, revision, paths, delivery.as_ref())
            .map_err(|error| neutralize_untrusted_markup(&error))
    }

    /// Compare the files at the end of a check with `baseline` from its start. An
    /// error says why the check cannot count. Otherwise the result is what to say
    /// about files that were rewritten in between, which does not end the check.
    /// Only what it judged matters. `finish` asks for a check of any other file
    /// that became a deliverable meanwhile.
    pub fn compare_check(
        &self,
        baseline: &Artifacts,
        fs: &dyn FsBackend,
    ) -> Result<Option<String>, String> {
        let now = self
            .update(|run| Ok(run.revision))
            .and_then(|revision| {
                let paths = baseline.files.keys().map(|path| (path.clone(), true));
                Artifacts::capture(fs, revision, paths.collect(), None)
            })
            .map_err(|error| neutralize_untrusted_markup(&error))?;
        let moved = |head: Option<&String>| now.moved_from(head, fs);
        match baseline.outdated_with(&now, now.revision, moved) {
            Some(reason) => Err(reason),
            None => Ok(baseline.rewritten_until(&now)),
        }
    }
}

/// The delivered files now, and why the workspace is no longer on the commit of
/// each check. Git answers before the run is locked.
pub(super) struct Observed {
    pub(super) artifacts: Artifacts,
    /// The revision when the look began, or `None` if a worker was at work then.
    begun: Option<u64>,
    /// See [`Run::assigned`].
    assigned: u64,
    moves: BTreeMap<Option<String>, Option<String>>,
}

impl Observed {
    pub(super) fn new(binding: &Binding, fs: &dyn FsBackend) -> Result<Self, String> {
        let begun = binding.update(|run| {
            let mut workers = run.members.values().filter(|m| m.role == "worker");
            Ok((!workers.any(Member::at_work)).then_some(run.revision))
        })?;
        let artifacts = binding.artifacts(fs)?;
        let (assigned, heads): (_, Vec<_>) = binding.update(|run| {
            let checked = run.members.values().filter_map(|m| m.artifacts.as_ref());
            Ok((run.assigned(), checked.map(|a| a.head.clone()).collect()))
        })?;
        let mut moves = BTreeMap::new();
        for head in heads {
            moves
                .entry(head)
                .or_insert_with_key(|head| artifacts.moved_from(head.as_ref(), fs));
        }
        Ok(Self {
            artifacts,
            begun,
            assigned,
            moves,
        })
    }

    /// The same as the check of `checked` saw it, for a look that reads no files.
    /// Files that became deliverables since then, or stopped being one, count as
    /// changed, and every commit as the present one.
    pub(super) fn as_checked(checked: &Artifacts, run: &Run) -> Self {
        let mut artifacts = checked.clone();
        let deliverables = run.deliverables();
        let remote = run.remote.as_ref().filter(|remote| remote.confirmed());
        let delivered: BTreeMap<_, _> = remote
            .into_iter()
            .flat_map(Remote::files)
            .map(|path| (super::path_key(path), path))
            .collect();
        artifacts.files.retain(|path, _| {
            deliverables.contains_key(path) || delivered.contains_key(&super::path_key(path))
        });
        for path in deliverables.into_keys() {
            artifacts.files.entry(path).or_default();
        }
        // A worker can have declared a delivered file with another spelling.
        for path in delivered.into_values() {
            if artifacts.digest_of(path).is_none() {
                artifacts.files.insert(path.clone(), None);
            }
        }
        let judged = run.members.values().filter_map(|m| m.artifacts.as_ref());
        let moves = judged.map(|a| (a.head.clone(), None)).collect();
        Self {
            artifacts,
            begun: Some(run.revision),
            assigned: run.assigned(),
            moves,
        }
    }

    /// Work that was going on during the look can have ended, so nothing else
    /// shows it.
    pub(super) fn check_begun(&self, revision: u64) -> Result<(), String> {
        if self.begun == Some(revision) {
            return Ok(());
        }
        Err(
            "Unverified work. A worker was at work while finish read the files. Call finish again."
                .into(),
        )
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
        checked.outdated_with(&self.artifacts, self.assigned, |_| self.head_move(checked))
    }

    pub(super) fn scoped_outdates(
        &self,
        checked: &Artifacts,
        files: &[String],
        covered: impl Fn(&str, Option<&Option<String>>) -> bool,
    ) -> Option<String> {
        if let Some(path) = files.iter().find(|file| {
            let now = self.artifacts.digest_of(file);
            checked.digest_of(file) != now && !covered(file, now)
        }) {
            let path = untrusted_json(path);
            return Some(format!("{path} changed"));
        }
        self.head_move(checked)
    }
}

/// Paths to check, and whether each one may be absent.
pub(crate) type Deliverables = BTreeMap<String, bool>;

impl Run {
    /// Whether a write to this path adds a claim, or why the member may not write it.
    fn adds_write(&self, pid: &str, path: &str) -> Result<bool, String> {
        let (caller_name, member) = self
            .members
            .iter()
            .find(|(_, m)| m.agent_id == pid && m.status == "working" && m.role == "worker")
            .ok_or("Only an active worker may claim a write")?;
        if member.parent.is_some()
            && !member
                .files
                .iter()
                .any(|allowed| super::path_within(allowed, path))
        {
            return Err(format!(
                "Helper {caller_name} has no file delegation covering {path}"
            ));
        }
        if let Some((helper_name, _)) = self.members.iter().find(|(_, m)| {
            m.agent_id != pid
                && m.parent.as_deref() == Some(caller_name.as_str())
                && (m.at_work() || m.waits() || m.holding())
                && m.paths().any(|p| super::paths_overlap(p, path))
        }) {
            return Err(format!(
                "Helper {helper_name} owns or holds this artifact until it finishes or is killed"
            ));
        }
        let allow_parent_while_helper = |other_name: &str| {
            member.parent.as_deref() == Some(other_name)
                && member
                    .files
                    .iter()
                    .any(|allowed| super::path_within(allowed, path))
        };
        if self.members.iter().any(|(name, m)| {
            m.agent_id != pid
                && !allow_parent_while_helper(name)
                && m.at_work()
                && m.paths().any(|p| super::paths_overlap(p, path))
        }) {
            return Err("Another active worker owns this artifact".into());
        }
        // The coordinator chose the scope of a returned worker, so another
        // failed worker cannot keep it from that work.
        let returned = member.return_scope.is_some();
        let holder = self.members.iter().find(|(name, m)| {
            !allow_parent_while_helper(name)
                && m.holding()
                && m.paths().any(|held| super::paths_overlap(held, path))
        });
        if let Some((name, m)) = holder.filter(|_| !returned) {
            let state = if m.paused() { "is paused" } else { "failed" };
            return Err(format!(
                "Worker {name} {state} and holds this artifact until the coordinator returns or kills {name}"
            ));
        }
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
        Ok(true)
    }

    /// A declared file must exist. A path that file tools only targeted may have
    /// been renamed or deleted since, or never created by a failed edit. A killed
    /// member's edits remain in the workspace, so they stay under review. A member
    /// that has not started, or that the run can finish without, may own a file
    /// that was never created. The correction of a finding can remove its file.
    pub(super) fn deliverables(&self) -> Deliverables {
        let mut paths = Deliverables::new();
        for member in self.members.values() {
            for path in &member.written {
                paths.entry(path.clone()).or_insert(true);
            }
            if member.status != "killed" {
                let may_be_absent =
                    member.generation == 0 || !member.required || member.findings.is_some();
                for path in &member.files {
                    paths
                        .entry(path.clone())
                        .and_modify(|absent| *absent &= may_be_absent)
                        .or_insert(may_be_absent);
                }
            }
        }
        paths
    }

    /// What workers of this run really worked on.
    fn reworked(&self) -> Reworked {
        let mut reworked = Reworked::default();
        let ran = |m: &&Member| m.role == "worker" && m.ran();
        for member in self.members.values().filter(ran) {
            let files = member.files.iter().chain(&member.written);
            reworked
                .files
                .extend(files.map(|path| super::path_key(path).into_owned()));
            // The scope of a killed generation is still in place.
            let scopes = member.returned_for.iter();
            let latest = member.return_scope.iter().flatten();
            reworked.scopes.extend(scopes.chain(latest).cloned());
            if member.status != "killed" {
                let declared = member.files.iter();
                reworked
                    .declared
                    .extend(declared.map(|path| super::path_key(path).into_owned()));
            }
        }
        reworked
    }
}

/// What local work may have replaced in a peer's delivery.
#[derive(Default)]
struct Reworked {
    files: BTreeSet<String>,
    /// Files that must exist, because a worker declared them.
    declared: BTreeSet<String>,
    /// Files or directories that a worker was returned for.
    scopes: Vec<String>,
}

impl Reworked {
    fn includes(&self, path: &str) -> bool {
        self.files.contains(super::path_key(path).as_ref())
            || self
                .scopes
                .iter()
                .any(|scope| super::path_within(scope, path))
    }
}

/// How much content one snapshot may read.
pub(super) const DIGEST_BUDGET: u64 = 64 * 1024 * 1024;

/// The digest of a workspace file, or `None` if it may be absent and is.
pub(super) fn digest(
    fs: &dyn FsBackend,
    root: &str,
    host_root: Option<&Path>,
    path: &str,
    may_be_absent: bool,
    budget: &mut u64,
) -> Result<Option<String>, String> {
    Ok(
        digest_with_len(fs, root, host_root, path, may_be_absent, budget)?
            .map(|(digest, _)| digest),
    )
}

/// The digest and byte length of a workspace file, or `None` if it may be absent and is.
pub(super) fn digest_with_len(
    fs: &dyn FsBackend,
    root: &str,
    host_root: Option<&Path>,
    path: &str,
    may_be_absent: bool,
    budget: &mut u64,
) -> Result<Option<(String, u64)>, String> {
    let mut full = root.to_owned();
    let mut host_full = host_root.map(Path::to_path_buf);
    for component in Path::new(path).components() {
        let Component::Normal(part) = component else {
            return Err(format!(
                "Expected a workspace-relative artifact: {}",
                untrusted_json(path)
            ));
        };
        if let Some(host_dir) = &mut host_full {
            host_dir.push(part);
            if std::fs::symlink_metadata(&*host_dir).is_ok_and(|meta| meta.file_type().is_symlink())
            {
                return Err(format!(
                    "Artifact crosses a symbolic link: {}",
                    untrusted_json(path)
                ));
            }
        }
        full = fs.join_path(&full, part.to_str().ok_or("Invalid artifact name")?);
        let metadata = match fs.symlink_metadata(&full) {
            Ok(metadata) => metadata,
            Err(e)
                if may_be_absent
                    && matches!(
                        e.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ) =>
            {
                return Ok(None);
            }
            Err(e) => return Err(format!("Cannot check {}: {e}", untrusted_json(path))),
        };
        if metadata.is_symlink {
            return Err(format!(
                "Artifact crosses a symbolic link: {}",
                untrusted_json(path)
            ));
        }
    }
    let metadata = fs.stat(&full).map_err(|e| e.to_string())?;
    if may_be_absent && metadata.is_dir {
        return Ok(None);
    }
    if !metadata.is_file || metadata.len > *budget {
        return Err(format!(
            "Expected a regular file within the 64 MiB verification budget: {}",
            untrusted_json(path)
        ));
    }
    let data = fs.read(&full).map_err(|e| e.to_string())?;
    if data.len() as u64 != metadata.len {
        return Err(format!(
            "Artifact changed during verification: {}",
            untrusted_json(path)
        ));
    }
    *budget -= metadata.len;
    Ok(Some((format!("{:x}", Sha256::digest(data)), metadata.len)))
}

impl Artifacts {
    pub(crate) fn capture(
        fs: &dyn FsBackend,
        revision: u64,
        mut paths: Deliverables,
        delivery: Option<&BTreeMap<String, String>>,
    ) -> Result<Self, String> {
        if let Some(expected) = delivery {
            paths.extend(expected.keys().map(|path| (path.clone(), false)));
        }
        let root = fs.working_root().map_err(|e| e.to_string())?;
        let host_root = fs.host_workspace_root();
        let mut budget = DIGEST_BUDGET;
        let mut files = BTreeMap::new();
        let mut stamps = BTreeMap::new();
        for (path, may_be_absent) in paths {
            // Before the content, so that no later write can hide between them.
            let stamp = host_root.as_ref().and_then(|root| stamp(&root.join(&path)));
            let digest = digest(
                fs,
                &root,
                host_root.as_deref(),
                &path,
                may_be_absent,
                &mut budget,
            )?;
            if let Some(digest) = &digest {
                if delivery
                    .and_then(|expected| expected.get(&path))
                    .is_some_and(|value| value != digest)
                {
                    return Err(format!("Peer artifact mismatch: {}", untrusted_json(&path)));
                }
                stamps.extend(stamp.map(|stamp| (path.clone(), stamp)));
            }
            files.insert(path, digest);
        }
        let head = fs
            .host_workspace_root()
            .and_then(|root| Mark::capture(&root))
            .map(|mark| mark.head);
        Ok(Artifacts {
            revision,
            files,
            head,
            stamps,
        })
    }

    /// Installers, generators and builds rewrite files as they were. But another
    /// content can also have been there meanwhile, so somebody has to know.
    fn rewritten_until(&self, now: &Self) -> Option<String> {
        let files = self.files.iter().filter(|(path, digest)| {
            digest.is_some() && self.stamps.get(*path) != now.stamps.get(*path)
        });
        let files: Vec<_> = files.map(|(path, _)| path).collect();
        (!files.is_empty()).then(|| {
            format!(
                "Files rewritten with the same content during this check {}. A command of a check or a background command of a worker can do that. If no check explains it, repeat this check with a revised brief.",
                first_names(&files, 3)
            )
        })
    }

    /// Why a verdict on this snapshot does not cover `now`, if it does not. The
    /// latest new work began at the revision `assigned`.
    /// Committing the checked files keeps it. Moving to a commit that changes
    /// anything else does not, because the check ran against other code.
    pub(super) fn outdated_with(
        &self,
        now: &Self,
        assigned: u64,
        moved_from: impl FnOnce(Option<&String>) -> Option<String>,
    ) -> Option<String> {
        if self.revision < assigned {
            return Some(
                "work was assigned after the check, or a worker that went on could change files"
                    .into(),
            );
        }
        let paths = self.files.keys().chain(now.files.keys());
        if let Some(path) = paths
            .into_iter()
            .find(|path| self.files.get(*path) != now.files.get(*path))
        {
            // A peer can choose this name.
            let path = untrusted_json(path);
            return Some(format!("{path} changed"));
        }
        moved_from(self.head.as_ref())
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
        format!("{:x}", Sha256::digest(json!(self.files).to_string()))
    }

    /// Read-only view of all captured digests (`None` records a removed path).
    #[must_use]
    pub fn digests(&self) -> &BTreeMap<String, Option<String>> {
        &self.files
    }

    /// The digest of `file`, or `None` if this snapshot does not include it.
    pub(super) fn digest_of(&self, file: &str) -> Option<&Option<String>> {
        let key = super::path_key(file);
        self.files
            .iter()
            .find(|(path, _)| super::path_key(path) == key)
            .map(|(_, digest)| digest)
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

    /// Whether a member may claim a path now, without claiming it.
    pub fn check_write(&self, pid: &str, path: &str) -> Result<(), String> {
        self.update(|run| run.adds_write(pid, path).map(drop))
    }

    /// Claim a path before a file tool runs.
    /// Returns whether this call added the claim.
    pub fn record_write(&self, pid: &str, path: &str) -> Result<bool, String> {
        self.update(|run| {
            let added = run.adds_write(pid, path)?;
            if let Some(member) = run.members.values_mut().find(|m| m.agent_id == pid) {
                member.written.extend(added.then(|| path.to_owned()));
                member.catchup_eligible = false;
            }
            Ok(added)
        })
    }
}
