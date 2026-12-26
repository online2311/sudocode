//! Which commit and branch the workspace is on, so that a verdict or a saved
//! conversation can tell when the files under it were replaced.
use std::fmt::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::agent_mailbox::neutralize_untrusted_markup;

/// Inherited `GIT_DIR`, `GIT_WORK_TREE` and config overrides can redirect a query
/// to a different checkout. Keep discovery relative to `root`, and never fetch.
pub(crate) fn git(root: &Path) -> Command {
    let mut command = Command::new("git");
    command.current_dir(root).env_clear();
    for key in ["PATH", "SystemRoot"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    command
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "")
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    command
}

fn output(root: &Path, args: &[&str]) -> Option<String> {
    let output = git(root).args(args).output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8(output.stdout).ok())?
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Mark {
    /// `None` for a detached HEAD.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    branch: Option<String>,
    pub(crate) head: String,
}

/// Files that differ between two commits.
pub(crate) struct Changes {
    /// Relative to the workspace.
    pub(crate) files: Vec<String>,
    /// Files elsewhere in the repository.
    pub(crate) outside: usize,
}

impl Mark {
    /// `None` outside a Git repository and before its first commit.
    pub(crate) fn capture(root: &Path) -> Option<Self> {
        let text = output(root, &["rev-parse", "HEAD", "--symbolic-full-name", "HEAD"])?;
        let (head, name) = text.trim_end().split_once('\n')?;
        Some(Self {
            branch: name.strip_prefix("refs/heads/").map(str::to_owned),
            head: head.to_owned(),
        })
    }

    /// Tell the model what moved since `self`, in terms it can check.
    pub(crate) fn notice(&self, now: &Self, root: &Path) -> String {
        let name = |mark: &Self| mark.branch.as_ref().map_or(json!(null), |name| json!(name));
        let mut text = String::from("The workspace changed since your last turn.");
        if self.branch != now.branch {
            let _ = write!(
                text,
                "\nBranch: {} -> {} (null is a detached HEAD)",
                name(self),
                name(now)
            );
        }
        if self.head != now.head {
            let _ = write!(
                text,
                "\nHEAD: {} -> {}",
                short(&self.head),
                short(&now.head)
            );
            match changes(root, &self.head, &now.head) {
                Some(Changes { files, outside }) => {
                    let shown = &files[..files.len().min(20)];
                    let _ = write!(
                        text,
                        "\nFiles that differ ({}): {}",
                        files.len(),
                        json!(shown)
                    );
                    if outside > 0 {
                        let _ = write!(text, "\nFiles outside the workspace: {outside}");
                    }
                }
                None => text.push_str("\nThe files that differ are unknown."),
            }
        }
        text.push_str("\nEarlier file contents, results and the Git status in your instructions may be out of date. Check them before you rely on them.");
        format!(
            "<system-reminder>\n{}\n</system-reminder>",
            neutralize_untrusted_markup(&text)
        )
    }
}

pub(crate) fn short(commit: &str) -> &str {
    commit.get(..10).unwrap_or(commit)
}

/// `None` when a commit is missing or Git cannot compare them.
pub(crate) fn changes(root: &Path, old: &str, new: &str) -> Option<Changes> {
    let commit = |id: &str| !id.is_empty() && id.bytes().all(|b| b.is_ascii_hexdigit());
    if !commit(old) || !commit(new) {
        return None;
    }
    let prefix = output(root, &["rev-parse", "--show-prefix"])?;
    let prefix = prefix.strip_suffix('\n')?;
    let names = output(
        root,
        &[
            "diff",
            "--name-only",
            "-z",
            "--no-renames",
            "--no-relative",
            "--no-ext-diff",
            "--ignore-submodules=none",
            old,
            new,
            "--",
        ],
    )?;
    let mut changes = Changes {
        files: Vec::new(),
        outside: 0,
    };
    for name in names.split('\0').filter(|name| !name.is_empty()) {
        match name.strip_prefix(prefix) {
            Some(file) => changes.files.push(file.to_owned()),
            None => changes.outside += 1,
        }
    }
    Some(changes)
}
