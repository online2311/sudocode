//! What members must not write with their file tools, although it is in the workspace.
use super::{agent_store_dir, resolved};
use runtime::{
    collaboration::{artifact_path, path_within, Binding},
    fs_backend::FsBackend,
    session_control::saved_sessions,
    ToolError,
};
use serde_json::json;
use std::path::{Path, PathBuf};

/// They hold the states and the evidence of the run.
const SESSIONS: &str = "is in the saved sessions of Sudo Code, which no member changes, so put what others have to know into your result.";
/// Another member continues from what it finds there.
const AGENTS: &str = "is in the saved histories of the agents, which no member changes, so put what others have to know into your result.";
/// The host runs programs that they name with its next Git command.
const GIT: &str = "is Git's own data, whose settings can start programs, so make a change there with a git command in the shell, or name it in your result.";

/// Refuse a workspace-relative `path` that no member may write.
pub(super) fn check(path: &str, binding: &Binding, fs: &dyn FsBackend) -> Result<(), ToolError> {
    let root = fs
        .working_root()
        .map_err(|error| ToolError::new(error.to_string()))?;
    let root = Path::new(&root);
    let mut places = vec![
        (saved_sessions(root, fs), SESSIONS),
        (agent_store_dir(fs).map_err(ToolError::new)?, AGENTS),
        (root.join(".git"), GIT),
    ];
    let saved = binding.saved_in().map_err(ToolError::new)?;
    places.extend(saved.into_iter().map(|file| (file, SESSIONS)));
    let refused = reason(&root.join(path), root, &places).or_else(|| {
        // One file can have several names, by a link or by the rules of its file
        // system, so ask the host for the real ones too.
        let host = fs.host_workspace_root()?.canonicalize().ok()?;
        let real = |path: &Path| resolved(&host.join(path));
        let places = places
            .iter()
            .filter_map(|(dir, why)| Some((real(dir)?, *why)));
        reason(&real(Path::new(path))?, &host, &places.collect::<Vec<_>>())
    });
    match refused {
        Some(why) => Err(ToolError::policy_denied(format!(
            "Not allowed: {} {why}",
            json!(path)
        ))),
        None => Ok(()),
    }
}

/// Why `file` is refused. A place outside the workspace at `root` refuses nothing.
fn reason(file: &Path, root: &Path, places: &[(PathBuf, &'static str)]) -> Option<&'static str> {
    // Every platform can mount a file system that ignores case, and not each of
    // them then tells the real name.
    let inside = |path: &Path| Some(artifact_path(path.strip_prefix(root).ok()?)?.to_lowercase());
    let file = inside(file)?;
    if file.split('/').any(|part| part == ".git") {
        return Some(GIT);
    }
    let within = |dir: &Path| inside(dir).is_some_and(|dir| path_within(&dir, &file));
    places
        .iter()
        .find(|(dir, _)| within(dir))
        .map(|(_, why)| *why)
}
