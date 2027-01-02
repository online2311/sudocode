//! File path redirection for draft files.
//!
//! This module handles redirecting draft files to the `.drafts/` directory
//! and managing naming conflicts.

use std::path::{Path, PathBuf};

use crate::fs_backend::FsBackend;
use std::time::{SystemTime, UNIX_EPOCH};

/// Default drafts directory name.
pub const DRAFTS_DIR_NAME: &str = ".drafts";

/// Redirect a draft file to the `.drafts/` directory.
///
/// If the file already exists in `.drafts/`, append a timestamp to avoid collision.
///
/// The directory is created through `fs`, the same filesystem the draft itself is
/// then written to. Creating it with `std::fs` put the directory on the host and
/// the file in the VFS for a co-hosted agent — the collision check below then
/// asked the host about a file that was never going to be there.
pub fn redirect_to_drafts(
    requested_path: &Path,
    workspace_root: &Path,
    fs: &dyn FsBackend,
) -> PathBuf {
    let drafts_dir = workspace_root.join(DRAFTS_DIR_NAME);

    // Ensure .drafts/ directory exists
    if !fs.exists(&drafts_dir.to_string_lossy()).unwrap_or(false)
        && fs.create_dir_all(&drafts_dir.to_string_lossy()).is_err()
    {
        // Fallback: return original path
        return requested_path.to_path_buf();
    }

    // Extract file name
    let file_name = requested_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("draft");

    let mut dest_path = drafts_dir.join(file_name);

    // Handle naming collision through the active filesystem backend only.
    if fs.exists(&dest_path.to_string_lossy()).unwrap_or(false) {
        let stem = requested_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("draft");
        let ext = requested_path
            .extension()
            .and_then(|e| e.to_str())
            .map_or_default(|e| format!(".{e}"));

        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());

        dest_path = drafts_dir.join(format!("{stem}_{timestamp}{ext}"));
    }

    dest_path
}

fn lexical_clean(path: &Path) -> PathBuf {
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

fn is_in_drafts_inner(path: &Path, workspace_root: &Path, allow_host_canonicalize: bool) -> bool {
    let full = if path.is_absolute() {
        path.to_path_buf()
    } else {
        workspace_root.join(path)
    };
    let cleaned = lexical_clean(&full);
    let drafts_dir = lexical_clean(&workspace_root.join(DRAFTS_DIR_NAME));
    if cleaned.starts_with(&drafts_dir) {
        return true;
    }
    if allow_host_canonicalize {
        if let Ok(canon_root) = workspace_root.canonicalize() {
            let canon_drafts = canon_root.join(DRAFTS_DIR_NAME);
            for ancestor in cleaned.ancestors() {
                if let Ok(canon_anc) = ancestor.canonicalize() {
                    if let Ok(rest) = cleaned.strip_prefix(ancestor) {
                        return canon_anc.join(rest).starts_with(&canon_drafts);
                    }
                }
            }
        }
    }
    false
}

/// Check if a path is inside the `.drafts/` directory.
#[must_use]
pub fn is_in_drafts(path: &Path, workspace_root: &Path) -> bool {
    is_in_drafts_inner(path, workspace_root, true)
}

/// Check if a path is inside the `.drafts/` directory without consulting the
/// host filesystem when `fs` is backed by a virtual VFS.
#[must_use]
pub fn is_in_drafts_with(path: &Path, workspace_root: &Path, fs: &dyn FsBackend) -> bool {
    is_in_drafts_inner(path, workspace_root, fs.host_workspace_root().is_some())
}

/// Get the drafts directory path for a workspace.
#[must_use]
pub fn get_drafts_dir(workspace_root: &Path) -> PathBuf {
    workspace_root.join(DRAFTS_DIR_NAME)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn test_redirect_to_drafts() {
        let tmp_dir = std::env::temp_dir().join(format!("scode-test-{}", std::process::id()));
        fs::create_dir_all(&tmp_dir).expect("create temp dir");

        let requested = tmp_dir.join("temp_script.py");
        let result = redirect_to_drafts(&requested, &tmp_dir, &crate::fs_backend::StdFsBackend);

        assert!(result.starts_with(tmp_dir.join(DRAFTS_DIR_NAME)));
        assert_eq!(result.file_name().unwrap(), "temp_script.py");

        // Cleanup
        fs::remove_dir_all(&tmp_dir).expect("cleanup");
    }

    #[test]
    fn test_redirect_with_collision() {
        let dir_name = format!("scode-test-collision-{}", std::process::id());
        let tmp_dir = std::env::temp_dir().join(dir_name);
        fs::create_dir_all(&tmp_dir).expect("create temp dir");

        // Create existing file in drafts
        let drafts_dir = tmp_dir.join(DRAFTS_DIR_NAME);
        fs::create_dir_all(&drafts_dir).expect("create drafts dir");
        fs::write(drafts_dir.join("temp.py"), "").expect("write existing file");

        let requested = tmp_dir.join("temp.py");
        let result = redirect_to_drafts(&requested, &tmp_dir, &crate::fs_backend::StdFsBackend);

        // Should have timestamp suffix
        assert!(result.starts_with(&drafts_dir));
        let name = result.file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with("temp_"));
        assert_eq!(
            std::path::Path::new(&name).extension(),
            Some(std::ffi::OsStr::new("py"))
        );

        // Cleanup
        fs::remove_dir_all(&tmp_dir).expect("cleanup");
    }

    #[test]
    fn test_is_in_drafts() {
        let workspace = Path::new("/workspace");
        let drafts_file = workspace.join(".drafts/temp.py");
        let root_file = workspace.join("report.md");

        assert!(is_in_drafts(&drafts_file, workspace));
        assert!(!is_in_drafts(&root_file, workspace));
    }

    #[test]
    fn test_get_drafts_dir() {
        let workspace = Path::new("/workspace");
        let drafts = get_drafts_dir(workspace);
        assert_eq!(drafts, workspace.join(".drafts"));
    }
}
