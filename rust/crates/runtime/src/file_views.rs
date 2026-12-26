//! What this session last saw of each file, so that a whole-file write cannot
//! replace content that someone else changed.
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use sha2::{Digest, Sha256};

use crate::file_ops::read_text;
use crate::fs_backend::FsBackend;

type Version = [u8; 32];

/// Shared by the concurrent tools of one agent. It is never saved: a resumed
/// session has to read a file again before it replaces it.
#[derive(Clone, Debug, Default)]
pub struct FileViews(Arc<Mutex<BTreeMap<String, Version>>>);

/// A file before a tool ran on it.
pub struct Seen {
    path: String,
    version: Option<Version>,
}

/// `None` when there is nothing to lose or `read_file` could not show it, so
/// that a refusal always has a way out.
fn version(fs: &dyn FsBackend, path: &str) -> Option<Version> {
    let text = read_text(fs, path).ok()?;
    (!text.is_empty()).then(|| Sha256::digest(text.as_bytes()).into())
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
        let version = version(fs, &path);
        Some(Seen { path, version })
    }

    /// The model read the file. A partial read counts, because the version is
    /// always that of the whole file.
    pub fn read(&self, seen: Seen) {
        if let Some(version) = seen.version {
            self.views().insert(seen.path, version);
        }
    }

    /// An edit keeps a current view current. It does not show the model the
    /// rest of a file that changed.
    pub fn edited(&self, fs: &dyn FsBackend, seen: &Seen) {
        let mut views = self.views();
        if views.get(&seen.path) == seen.version.as_ref() {
            if let Some(version) = version(fs, &seen.path) {
                views.insert(seen.path.clone(), version);
            }
        }
    }

    /// Refuse to replace content that the model has not seen.
    pub fn check_write(&self, seen: &Seen) -> Result<(), String> {
        let views = self.views();
        let known = views.get(&seen.path);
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
    pub fn wrote(&self, seen: Seen, content: &str) {
        self.views()
            .insert(seen.path, Sha256::digest(content.as_bytes()).into());
    }
}
