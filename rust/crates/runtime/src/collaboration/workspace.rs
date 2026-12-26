//! Opaque peer workspace binding. Never forward Git output or filesystem errors.
use std::path::Path;

use crate::fs_backend::FsBackend;
use sha2::{Digest, Sha256};

const UNKNOWN: &str = "Cannot identify the local workspace for peer verification";
const GIT_ERROR: &str = "Cannot verify Git workspace. Check the repository and committed HEAD";

pub(super) fn identity(fs: &dyn FsBackend) -> Result<String, String> {
    // A virtual root can look exactly like a host path.
    let host = fs.host_workspace_root().ok_or(UNKNOWN)?;
    let root = host.canonicalize().map_err(|_| UNKNOWN)?;
    for parent in root.ancestors() {
        match parent.join(".git").symlink_metadata() {
            Ok(_) => return git_identity(&root),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(UNKNOWN.into()),
        }
    }
    directory_identity(&root, "workspace", "", "")
}

fn git_identity(root: &Path) -> Result<String, String> {
    let git = |args: &[&str]| -> Result<String, String> {
        let mut command = crate::workspace_mark::git(root);
        command.args(args);
        let output = crate::workspace_mark::git_output(&mut command).ok_or(GIT_ERROR)?;
        if args[0] == "config" && output.status.code() == Some(1) {
            return Ok(String::new()); // No configured origin.
        }
        let line = String::from_utf8(output.stdout).map_err(|_| GIT_ERROR)?;
        let line = line
            .strip_suffix("\r\n")
            .or_else(|| line.strip_suffix('\n'))
            .ok_or(GIT_ERROR)?;
        if !output.status.success() || line.chars().any(char::is_control) {
            return Err(GIT_ERROR.into());
        }
        Ok(line.to_owned())
    };
    let head = git(&["rev-parse", "--verify", "HEAD^{commit}"])?;
    let prefix = git(&["rev-parse", "--show-prefix"])?;
    let origin = git(&["config", "--local", "--get", "remote.origin.url"])?;
    if let Some((host, path)) = normalize_git_origin(&origin) {
        return Ok(digest(&["git-origin", &host, path, &head, &prefix]));
    }
    // Relative remotes can name unrelated repositories in different clones.
    let common = git(&["rev-parse", "--git-common-dir"])?;
    let common = root.join(common).canonicalize().map_err(|_| GIT_ERROR)?;
    directory_identity(&common, "git-common", &head, &prefix)
}

fn normalize_repo_path(raw: &str) -> Option<&str> {
    let trimmed = raw.trim_matches('/');
    let stripped = trimmed
        .strip_suffix(".git")
        .unwrap_or(trimmed)
        .trim_matches('/');
    (!stripped.is_empty()).then_some(stripped)
}

fn normalize_git_origin(origin: &str) -> Option<(String, &str)> {
    if let Some((scheme, location)) = origin.split_once("://") {
        if !matches!(
            scheme.to_ascii_lowercase().as_str(),
            "https" | "http" | "ssh" | "git"
        ) {
            return None;
        }
        // Credentials and signed URL parameters are not repository identity.
        let location = location.split(['?', '#']).next().unwrap_or_default();
        let (authority, path) = location.split_once('/')?;
        let host_port = authority.rsplit('@').next().unwrap_or_default();
        let host = if let Some(rest) = host_port.strip_prefix('[') {
            let (ipv6, tail) = rest.split_once(']')?;
            if !tail.is_empty() && !tail.starts_with(':') {
                return None;
            }
            format!("[{}]", ipv6.to_ascii_lowercase())
        } else {
            host_port
                .split(':')
                .next()
                .unwrap_or_default()
                .to_ascii_lowercase()
        };
        let norm_path = normalize_repo_path(path)?;
        return (!host.is_empty()).then_some((host, norm_path));
    }
    let (host_part, path_part) = origin.split_once(':')?;
    // SCP-style SSH origin. A drive letter denotes a local path.
    if host_part.len() <= 1 || host_part.contains(['/', '\\']) || path_part.contains('\\') {
        return None;
    }
    let host = host_part
        .rsplit('@')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let norm_path = normalize_repo_path(path_part)?;
    (!host.is_empty()).then_some((host, norm_path))
}

fn directory_identity(dir: &Path, kind: &str, head: &str, prefix: &str) -> Result<String, String> {
    let metadata = dir.metadata().map_err(|_| UNKNOWN)?;
    if !metadata.is_dir() {
        return Err(UNKNOWN.into());
    }
    #[cfg(unix)]
    let physical = {
        use std::os::unix::fs::MetadataExt;
        format!("{}:{}", metadata.dev(), metadata.ino())
    };
    #[cfg(not(unix))]
    let physical = format!("{:?}", metadata.created().map_err(|_| UNKNOWN)?);
    Ok(digest(&[
        kind,
        dir.to_str().ok_or(UNKNOWN)?,
        &physical,
        head,
        prefix,
    ]))
}

fn digest(parts: &[&str]) -> String {
    let mut hash = Sha256::new();
    hash.update(b"teamwork-workspace-v1");
    for part in parts {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part.as_bytes());
    }
    format!("{:x}", hash.finalize())
}
