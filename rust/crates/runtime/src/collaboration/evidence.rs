//! Recheck bounded, workspace-relative deliverables before admitting a verdict.
use std::collections::BTreeMap;
use std::path::{Component, Path};

use crate::agent_mailbox::neutralize_untrusted_markup;
use crate::fs_backend::FsBackend;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{Binding, Run};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Artifacts {
    revision: u64,
    /// Digest by path. `None` records a file that was written and later removed.
    files: BTreeMap<String, Option<String>>,
}

impl Binding {
    /// Only read the declared deliverables. Resolve through the actual tool
    /// backend so a managed host observes the same mounted files as its tools.
    pub fn artifacts(&self, fs: &dyn FsBackend) -> Result<Artifacts, String> {
        let (revision, paths, delivery) = self.update(|run| {
            let paths = run.deliverables();
            let delivery = run
                .remote
                .as_ref()
                .filter(|r| r.confirmed())
                .map(|r| r.delivery_files(fs))
                .transpose()?
                .cloned();
            Ok((run.revision, paths, delivery))
        })?;
        // A peer chooses some of the names an error can quote to the model.
        Artifacts::capture(fs, revision, paths, delivery.as_ref())
            .map_err(|error| neutralize_untrusted_markup(&error))
    }
}

/// Paths to check, and whether each one may be absent.
pub(super) type Deliverables = BTreeMap<String, bool>;

impl Run {
    /// A declared file must exist. A path that file tools only targeted may have
    /// been renamed or deleted since, or never created by a failed edit. A killed
    /// member's edits remain in the workspace, so they stay under review. A member
    /// that has not started, or that the run can finish without, may own a file
    /// that was never created.
    pub(super) fn deliverables(&self) -> Deliverables {
        let mut paths = Deliverables::new();
        for member in self.members.values() {
            for path in &member.written {
                paths.entry(path.clone()).or_insert(true);
            }
            if member.status != "killed" {
                let may_be_absent = member.generation == 0 || !member.required;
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
}

impl Artifacts {
    pub(super) fn capture(
        fs: &dyn FsBackend,
        revision: u64,
        mut paths: Deliverables,
        delivery: Option<&BTreeMap<String, String>>,
    ) -> Result<Self, String> {
        if let Some(expected) = delivery {
            paths.extend(expected.keys().map(|path| (path.clone(), false)));
        }
        let root = fs.working_root().map_err(|e| e.to_string())?;
        let mut budget = 64 * 1024 * 1024_u64;
        let mut files = BTreeMap::new();
        'paths: for (path, may_be_absent) in paths {
            let mut full = root.clone();
            for component in Path::new(&path).components() {
                let Component::Normal(part) = component else {
                    return Err(format!("Expected a workspace-relative artifact: {path}"));
                };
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
                        files.insert(path, None);
                        continue 'paths;
                    }
                    Err(e) => return Err(format!("Cannot check {path}: {e}")),
                };
                if metadata.is_symlink {
                    return Err(format!("Artifact crosses a symbolic link: {path}"));
                }
            }
            let metadata = fs.stat(&full).map_err(|e| e.to_string())?;
            if may_be_absent && metadata.is_dir {
                files.insert(path, None);
                continue;
            }
            if !metadata.is_file || metadata.len > budget {
                return Err(format!(
                    "Expected a regular file within the 64 MiB verification budget: {path}"
                ));
            }
            let data = fs.read(&full).map_err(|e| e.to_string())?;
            if data.len() as u64 != metadata.len {
                return Err(format!("Artifact changed during verification: {path}"));
            }
            budget -= metadata.len;
            let digest = format!("{:x}", Sha256::digest(data));
            if delivery
                .and_then(|expected| expected.get(&path))
                .is_some_and(|value| value != &digest)
            {
                return Err(format!("Peer artifact mismatch: {path}"));
            }
            files.insert(path, Some(digest));
        }
        Ok(Artifacts { revision, files })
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
            member
                .written
                .retain(|path| Some(path.as_str()) != untouched);
            if let Some(path) = actual {
                if !member.written.iter().any(|written| written == path) {
                    member.written.push(path.to_owned());
                }
                let path = path.to_owned();
                run.invalidate_checks_for_file(&path);
            }
            Ok(())
        })
    }

    /// Claim a path before a file tool runs.
    /// Returns whether this call added the claim.
    pub fn record_write(&self, pid: &str, path: &str) -> Result<bool, String> {
        self.update(|run| {
            if run
                .members
                .values()
                .any(|m| m.agent_id != pid && m.status == "working" && m.paths().any(|p| p == path))
            {
                return Err("Another active worker owns this artifact".into());
            }
            let member = run
                .members
                .values_mut()
                .find(|m| m.agent_id == pid && m.status == "working" && m.role == "worker")
                .ok_or("Only an active worker may claim a write")?;
            if let Some(scope) = &member.return_scope {
                if !scope.iter().any(|allowed| allowed == path) {
                    return Err(format!("Write outside targeted return scope: {path}"));
                }
            }
            if member.written.iter().any(|p| p == path) {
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
