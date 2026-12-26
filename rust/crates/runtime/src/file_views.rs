//! What this session last saw of each file, so that a whole-file write cannot
//! replace content that someone else changed.
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use sha2::{Digest, Sha256};

use crate::file_ops::read_text;
use crate::fs_backend::{native_path_for_matching, FsBackend};

type Version = [u8; 32];

/// Shared by the concurrent tools of one agent. It is never saved: a resumed
/// session has to read a file again before it replaces it.
#[derive(Clone, Debug, Default)]
pub struct FileViews(Arc<Mutex<BTreeMap<String, Version>>>);

/// A file before a tool ran on it.
pub struct Seen {
    key: String,
    path: String,
    version: Option<Version>,
}

/// `None` when there is nothing to lose or `read_file` could not show it, so
/// that a refusal always has a way out.
fn version(fs: &dyn FsBackend, path: &str) -> Option<Version> {
    if crate::image_input::is_image_path(path) {
        crate::image_input::read_image(fs, path).ok()?;
        let bytes = fs.read(path).ok()?;
        return (!bytes.is_empty()).then(|| Sha256::digest(&bytes).into());
    }
    let text = read_text(fs, path).ok()?;
    (!text.is_empty()).then(|| Sha256::digest(text.as_bytes()).into())
}

/// Unify host aliases (symlinks, uncanonicalized missing subdirectories,
/// Windows verbatim prefixes, and case-insensitive spellings) without touching
/// the host disk for virtual VFS backends.
fn canonical_key(fs: &dyn FsBackend, normalized: &str) -> String {
    let Some(workspace_root) = fs.host_workspace_root() else {
        return normalized.to_owned();
    };
    let candidate = if Path::new(normalized).is_absolute() {
        PathBuf::from(normalized)
    } else {
        workspace_root.join(normalized)
    };
    let components: Vec<Component<'_>> = candidate.components().collect();
    let mut resolved = None;
    for split in (1..=components.len()).rev() {
        let prefix: PathBuf = components[..split].iter().collect();
        if let Ok(canonical) = std::fs::canonicalize(&prefix) {
            let mut path = native_path_for_matching(&canonical).into_owned();
            let mut saw_parent = false;
            for component in &components[split..] {
                match component {
                    Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
                    Component::ParentDir => {
                        let _ = path.pop();
                        saw_parent = true;
                    }
                    Component::Normal(name) => path.push(name),
                }
            }
            if saw_parent {
                if let Ok(recanon) = std::fs::canonicalize(&path) {
                    path = native_path_for_matching(&recanon).into_owned();
                }
            }
            resolved = Some(path);
            break;
        }
    }
    let path = resolved.unwrap_or_else(|| {
        let mut out = PathBuf::new();
        for component in components {
            match component {
                Component::CurDir => {}
                Component::ParentDir => {
                    let _ = out.pop();
                }
                other => out.push(other.as_os_str()),
            }
        }
        native_path_for_matching(&out).into_owned()
    });
    let text = path.to_string_lossy();
    if cfg!(any(windows, target_os = "macos")) {
        text.to_lowercase()
    } else {
        text.into_owned()
    }
}

impl FileViews {
    fn views(&self) -> MutexGuard<'_, BTreeMap<String, Version>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Take the version before the tool runs. A change made while it runs then
    /// leaves an old version behind, which refuses a write instead of losing it.
    #[must_use]
    pub fn before(fs: &dyn FsBackend, path: &str) -> Option<Seen> {
        let path = fs.normalize_allow_missing(path).ok()?;
        let key = canonical_key(fs, &path);
        let version = version(fs, &path);
        Some(Seen { key, path, version })
    }

    /// The model read the file. A partial read counts, because the version is
    /// always that of the whole file.
    pub fn read(&self, seen: Seen) {
        if let Some(version) = seen.version {
            self.views().insert(seen.key, version);
        }
    }

    /// An edit keeps a current view current. It does not show the model the
    /// rest of a file that changed.
    pub fn edited(&self, fs: &dyn FsBackend, seen: &Seen) {
        let mut views = self.views();
        if views.get(&seen.key) == seen.version.as_ref() {
            if let Some(version) = version(fs, &seen.path) {
                views.insert(seen.key.clone(), version);
            } else {
                views.remove(&seen.key);
            }
        }
    }

    /// Refuse to replace content that the model has not seen.
    pub fn check_write(&self, seen: &Seen) -> Result<(), String> {
        let views = self.views();
        let known = views.get(&seen.key);
        if seen.version.is_none() || known == seen.version.as_ref() {
            return Ok(());
        }
        let state = if known.is_some() {
            "has changed since you last read it"
        } else {
            "already exists and you have not read it in this session"
        };
        Err(format!(
            "{} {state}. Use read_file on it, keep the changes that are not yours, then write again.",
            seen.path
        ))
    }

    /// The model wrote the whole file, so it knows the content.
    pub fn wrote(&self, fs: &dyn FsBackend, seen: &Seen, content: &str) {
        let digest: Version = Sha256::digest(content.as_bytes()).into();
        let post_key = canonical_key(fs, &seen.path);
        let mut views = self.views();
        if post_key != seen.key {
            views.remove(&seen.key);
        }
        views.insert(post_key, digest);
    }
}
