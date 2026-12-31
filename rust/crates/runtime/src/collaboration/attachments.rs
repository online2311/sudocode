//! Bounded workspace file attachments for board posts and handoff messages.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::agent_mailbox::{neutralize_untrusted_markup, untrusted_json};
use crate::fs_backend::{FsBackend, SUB_AGENTS_DIR};
use crate::session_control::saved_sessions;
use crate::workspace_root::{scoped_workspace_root, WorkspaceRootScope};
use crate::ManagedRoot;

use super::evidence::{digest_with_len, DIGEST_BUDGET};
use super::{artifact_path, path_key, path_within};

const MAX_FILES: usize = 64;
const MAX_PATH_BYTES: usize = 1024;
pub(super) const MAX_FILES_BYTES: usize = 8192;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Attachment {
    pub(super) path: String,
    pub(super) size: u64,
    pub(super) sha256: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AttachmentStatus {
    Unchanged,
    Changed,
    Missing,
    Unreadable,
}

impl AttachmentStatus {
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Unchanged => "unchanged",
            Self::Changed => "changed",
            Self::Missing => "missing",
            Self::Unreadable => "unreadable",
        }
    }
}

pub(super) fn parse_files(input: &Value) -> Result<Vec<String>, String> {
    let Some(value) = input.get("files").filter(|value| !value.is_null()) else {
        return Ok(Vec::new());
    };
    let Some(items) = value.as_array() else {
        return Err("Expected `files` to be an array of file paths. Nothing was saved.".into());
    };
    if items.len() > MAX_FILES {
        return Err(format!(
            "Expected up to {MAX_FILES} attached files. Nothing was saved."
        ));
    }
    items
        .iter()
        .map(|item| {
            let Some(raw) = item.as_str() else {
                return Err(
                    "Expected `files` to contain non-empty relative file paths. Nothing was saved."
                        .to_owned(),
                );
            };
            if raw.is_empty() || raw != raw.trim() {
                return Err(
                    "Expected `files` to contain non-empty relative file paths without leading or trailing whitespace. Nothing was saved."
                        .to_owned(),
                );
            }
            Ok(raw.to_owned())
        })
        .collect()
}

fn withheld_keys(
    root: &str,
    host_root: Option<&Path>,
    fs: &dyn FsBackend,
    saved_in: &[PathBuf],
) -> Vec<String> {
    let root_path = Path::new(root);
    let mut dirs = vec![
        saved_sessions(root_path, fs),
        root_path.join(SUB_AGENTS_DIR),
    ];
    if let Some(host) = host_root {
        dirs.push(host.join(SUB_AGENTS_DIR));
    }
    if let Ok(raw) = std::env::var("SUDOCODE_AGENT_STORE") {
        if !raw.trim().is_empty() {
            let path = PathBuf::from(&raw);
            if path.is_absolute() {
                dirs.push(path);
            } else {
                dirs.push(root_path.join(&path));
                if let Some(host) = host_root {
                    dirs.push(host.join(&path));
                }
            }
        }
    }
    if let Some(managed) = fs.managed_root(ManagedRoot::SubAgents) {
        dirs.push(PathBuf::from(managed));
    }
    dirs.extend(saved_in.iter().cloned());
    let mut keys = Vec::new();
    for dir in dirs {
        for base in [Some(root_path), host_root] {
            let Some(base) = base else {
                continue;
            };
            if let Ok(rel) = dir.strip_prefix(base) {
                if let Some(rel) = artifact_path(rel) {
                    keys.push(rel.to_lowercase());
                }
            }
            if let (Ok(canon_dir), Ok(canon_base)) = (dir.canonicalize(), base.canonicalize()) {
                if let Ok(rel) = canon_dir.strip_prefix(&canon_base) {
                    if let Some(rel) = artifact_path(rel) {
                        keys.push(rel.to_lowercase());
                    }
                }
            }
        }
    }
    keys.sort();
    keys.dedup();
    keys
}

fn is_withheld(rel: &str, keys: &[String]) -> bool {
    let lowered = rel.to_lowercase();
    keys.iter().any(|place| path_within(place, &lowered))
}

pub(super) fn collect(
    fs: &dyn FsBackend,
    workspace_hint: Option<&Path>,
    is_member: bool,
    saved_in: Option<&[PathBuf]>,
    raw_files: &[String],
) -> Result<Vec<Attachment>, String> {
    if raw_files.is_empty() {
        return Ok(Vec::new());
    }
    if raw_files.len() > MAX_FILES {
        return Err(format!(
            "Expected up to {MAX_FILES} attached files. Nothing was saved."
        ));
    }
    let _scope = scoped_workspace_root()
        .is_none()
        .then_some(workspace_hint)
        .flatten()
        .map(WorkspaceRootScope::enter);
    let root = fs
        .working_root()
        .map_err(|e| format!("{e}. Nothing was saved."))?;
    let host_root = fs.host_workspace_root();
    let withheld = if is_member {
        withheld_keys(&root, host_root.as_deref(), fs, saved_in.unwrap_or(&[]))
    } else {
        Vec::new()
    };
    let mut budget = DIGEST_BUDGET;
    let mut seen = BTreeSet::new();
    let mut attachments = Vec::new();
    for raw in raw_files {
        if !cfg!(windows) && raw.contains('\\') {
            return Err(format!(
                "Expected / between folders instead of \\ in {}. Nothing was saved.",
                untrusted_json(raw)
            ));
        }
        if raw.len() > MAX_PATH_BYTES {
            return Err(format!(
                "Expected a file path of at most {MAX_PATH_BYTES} bytes. Nothing was saved."
            ));
        }
        let rel = artifact_path(Path::new(raw)).ok_or_else(|| {
            format!(
                "Expected a workspace-relative file without `..` or leading `/`: {}. Nothing was saved.",
                untrusted_json(raw)
            )
        })?;
        if is_member && is_withheld(&rel, &withheld) {
            return Err(format!(
                "Not allowed: {} is in the saved histories of this run, which are withheld from members. Nothing was saved.",
                untrusted_json(raw)
            ));
        }
        if !seen.insert(path_key(&rel).into_owned()) {
            continue;
        }
        let Some((sha256, size)) =
            digest_with_len(fs, &root, host_root.as_deref(), &rel, false, &mut budget)
                .map_err(|err| format!("{err}. Nothing was saved."))?
        else {
            return Err(format!(
                "Expected an existing workspace-relative file: {}. Nothing was saved.",
                untrusted_json(raw)
            ));
        };
        attachments.push(Attachment {
            path: rel,
            size,
            sha256,
        });
    }
    let meta_bytes = worst_case_json_len(&attachments);
    if meta_bytes > MAX_FILES_BYTES {
        return Err(format!(
            "Expected attached files metadata within {MAX_FILES_BYTES} bytes (got {meta_bytes}). Nothing was saved."
        ));
    }
    Ok(attachments)
}

pub(super) fn worst_case_json(files: &[Attachment]) -> Vec<Value> {
    files
        .iter()
        .map(|att| {
            json!({
                "path": neutralize_untrusted_markup(&att.path),
                "size": att.size,
                "sha256": att.sha256,
                "status": AttachmentStatus::Unreadable.as_str(),
            })
        })
        .collect()
}

pub(super) fn worst_case_json_len(files: &[Attachment]) -> usize {
    if files.is_empty() {
        return 0;
    }
    neutralize_untrusted_markup(&json!(worst_case_json(files)).to_string()).len()
}

pub(super) struct Verifier<'a> {
    fs: &'a dyn FsBackend,
    #[allow(dead_code)]
    scope: Option<WorkspaceRootScope>,
    root: Result<String, String>,
    host_root: Option<PathBuf>,
    cache: BTreeMap<(String, u64, String), AttachmentStatus>,
}

impl<'a> Verifier<'a> {
    pub(super) fn new(fs: &'a dyn FsBackend, workspace_hint: Option<&Path>) -> Self {
        let scope = scoped_workspace_root()
            .is_none()
            .then_some(workspace_hint)
            .flatten()
            .map(WorkspaceRootScope::enter);
        let root = fs.working_root().map_err(|e| e.to_string());
        let host_root = fs.host_workspace_root();
        Self {
            fs,
            scope,
            root,
            host_root,
            cache: BTreeMap::new(),
        }
    }

    pub(super) fn status(&mut self, att: &Attachment) -> AttachmentStatus {
        let key = (att.path.clone(), att.size, att.sha256.clone());
        if let Some(status) = self.cache.get(&key) {
            return *status;
        }
        let status = self.verify_uncached(att);
        self.cache.insert(key, status);
        status
    }

    fn verify_uncached(&self, att: &Attachment) -> AttachmentStatus {
        if artifact_path(Path::new(&att.path)).as_deref() != Some(att.path.as_str()) {
            return AttachmentStatus::Unreadable;
        }
        let Ok(root) = &self.root else {
            return AttachmentStatus::Unreadable;
        };
        let mut budget = DIGEST_BUDGET;
        match digest_with_len(
            self.fs,
            root,
            self.host_root.as_deref(),
            &att.path,
            true,
            &mut budget,
        ) {
            Ok(Some((sha256, size))) => {
                if sha256 == att.sha256 && size == att.size {
                    AttachmentStatus::Unchanged
                } else {
                    AttachmentStatus::Changed
                }
            }
            Ok(None) => {
                let mut full = root.clone();
                for part in Path::new(&att.path).components() {
                    if let std::path::Component::Normal(name) = part {
                        if let Some(name) = name.to_str() {
                            full = self.fs.join_path(&full, name);
                        }
                    }
                }
                if self.fs.stat(&full).is_ok_and(|meta| meta.is_dir) {
                    AttachmentStatus::Unreadable
                } else {
                    AttachmentStatus::Missing
                }
            }
            Err(_) => AttachmentStatus::Unreadable,
        }
    }

    pub(super) fn json_list(&mut self, files: &[Attachment]) -> Vec<Value> {
        files
            .iter()
            .map(|att| {
                let status = self.status(att);
                json!({
                    "path": neutralize_untrusted_markup(&att.path),
                    "size": att.size,
                    "sha256": att.sha256,
                    "status": status.as_str(),
                })
            })
            .collect()
    }
}
