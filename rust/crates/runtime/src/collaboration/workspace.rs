//! Opaque peer workspace binding. Never forward Git output or filesystem errors.
use std::path::Path;
use std::process::{Command, Stdio};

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
    // Inherited GIT_DIR, GIT_WORK_TREE and config overrides can redirect a
    // query to a different checkout. Keep discovery relative to the tool root.
    let git = |args: &[&str]| -> Result<String, String> {
        let mut cmd = Command::new("git");
        cmd.current_dir(root).env_clear();
        for key in ["PATH", "SystemRoot"] {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        let output = cmd
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_ALLOW_PROTOCOL", "")
            .args(args)
            .stderr(Stdio::null())
            .output()
            .map_err(|_| GIT_ERROR)?;
        if args[0] == "config" && output.status.code() == Some(1) {
            return Ok(String::new()); // No configured origin.
        }
        let line = String::from_utf8(output.stdout).map_err(|_| GIT_ERROR)?;
        let line = line.strip_suffix('\n').ok_or(GIT_ERROR)?;
        if !output.status.success() || line.chars().any(char::is_control) {
            return Err(GIT_ERROR.into());
        }
        Ok(line.to_owned())
    };
    let head = git(&["rev-parse", "--verify", "HEAD^{commit}"])?;
    let prefix = git(&["rev-parse", "--show-prefix"])?;
    let origin = git(&["config", "--local", "--get", "remote.origin.url"])?;
    if let Some((scheme, location)) = origin.split_once("://") {
        // Credentials and signed URL parameters are not repository identity.
        let location = location.split(['?', '#']).next().unwrap_or_default();
        if let Some((authority, path)) = location.split_once('/') {
            let host = authority.rsplit('@').next().unwrap_or_default();
            if !host.is_empty() && !path.is_empty() {
                return Ok(digest(&["origin", scheme, host, path, &head, &prefix]));
            }
        }
    } else if let Some((host, path)) = origin.split_once(':') {
        // SCP-style SSH origin. A drive letter denotes a local path.
        if host.len() > 1 && !host.contains(['/', '\\']) && !path.is_empty() {
            return Ok(digest(&["ssh-origin", host, path, &head, &prefix]));
        }
    }
    // Relative remotes can name unrelated repositories in different clones.
    let common = git(&["rev-parse", "--git-common-dir"])?;
    let common = root.join(common).canonicalize().map_err(|_| GIT_ERROR)?;
    directory_identity(&common, "git-common", &head, &prefix)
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
