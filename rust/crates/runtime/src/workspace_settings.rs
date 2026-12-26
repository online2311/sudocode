//! Settings values kept per workspace.
//!
//! One process can serve sessions in several workspaces (ACP, the daemon), and
//! each workspace has its own `settings.json`. A single process-wide value would
//! let the session that loaded its settings last decide for all of them.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{PoisonError, RwLock};

use crate::workspace_root::scoped_workspace_root;

pub(crate) struct WorkspaceSettings<T>(RwLock<State<T>>);

struct State<T> {
    /// The first workspace installed answers for code outside any workspace,
    /// such as the REPL's own rendering.
    first: Option<PathBuf>,
    values: BTreeMap<PathBuf, T>,
}

impl<T: Clone> WorkspaceSettings<T> {
    pub(crate) const fn new() -> Self {
        Self(RwLock::new(State {
            first: None,
            values: BTreeMap::new(),
        }))
    }

    pub(crate) fn install(&self, root: &Path, value: T) {
        let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let mut state = self.0.write().unwrap_or_else(PoisonError::into_inner);
        state.values.insert(root.clone(), value);
        state.first.get_or_insert(root);
    }

    /// The value of `root`, else of the workspace the calling thread is scoped
    /// to, else of the first workspace installed.
    pub(crate) fn get(&self, root: Option<&Path>) -> Option<T> {
        let state = self.0.read().unwrap_or_else(PoisonError::into_inner);
        match root {
            Some(root) => state.nearest(root),
            None => match scoped_workspace_root() {
                Some(scoped) => state.nearest(&scoped),
                None => state.values.get(state.first.as_ref()?),
            },
        }
        .cloned()
    }
}

impl<T> State<T> {
    /// A directory without its own settings belongs to the workspace around it,
    /// as a sub-agent's worktree does.
    fn nearest(&self, root: &Path) -> Option<&T> {
        root.ancestors()
            .find_map(|parent| self.values.get(parent))
            .or_else(|| {
                let canonical = root
                    .ancestors()
                    .find_map(|ancestor| std::fs::canonicalize(ancestor).ok())?;
                canonical
                    .ancestors()
                    .find_map(|parent| self.values.get(parent))
            })
    }
}
