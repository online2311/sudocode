//! The config-sourced branch of `runtime::experiments`, isolated in
//! its own test binary: the first workspace installed answers for callers
//! outside any workspace, so a truthy flag would leak into the default-off
//! assertions in `experiments_flags.rs` if they shared a process.

use std::collections::BTreeMap;

use runtime::experiments::{init_workspace_flags, is_enabled, is_enabled_in, Experiment};
use runtime::WorkspaceRootScope;

struct EnvGuard(&'static str, Option<String>);
impl EnvGuard {
    fn set(key: &'static str, value: &str) -> Self {
        let prior = std::env::var(key).ok();
        std::env::set_var(key, value);
        Self(key, prior)
    }
    fn clear(key: &'static str) -> Self {
        let prior = std::env::var(key).ok();
        std::env::remove_var(key);
        Self(key, prior)
    }
}
impl Drop for EnvGuard {
    fn drop(&mut self) {
        match &self.1 {
            Some(v) => std::env::set_var(self.0, v),
            None => std::env::remove_var(self.0),
        }
    }
}

#[test]
fn config_flags_apply_when_env_is_silent_and_env_still_overrides() {
    let _a = EnvGuard::clear("SUDOCODE_ENABLE_MCP");
    let _b = EnvGuard::clear("SUDOCODE_EXPERIMENT_MCP_CONFIG_SERVERS");
    let _c = EnvGuard::clear("SUDOCODE_COORDINATOR_MODE");
    let _d = EnvGuard::clear("SUDOCODE_EXPERIMENT_COORDINATOR_MODE");

    let dir = tempfile::tempdir().unwrap();
    let on = dir.path().join("on");
    let off = dir.path().join("off");
    let worktree = on.join("trees/agent");
    for path in [&off, &worktree] {
        std::fs::create_dir_all(path).unwrap();
    }
    let enabled = BTreeMap::from([(String::from("mcpConfigServers"), true)]);
    init_workspace_flags(&on, enabled.clone());

    // Config truthy enables when env is silent.
    assert!(is_enabled(Experiment::McpConfigServers));
    // A flag absent from the installed map stays off.
    assert!(!is_enabled(Experiment::CoordinatorMode));

    // A second workspace neither changes the first nor inherits from it.
    init_workspace_flags(&off, BTreeMap::new());
    assert!(is_enabled(Experiment::McpConfigServers));
    assert!(is_enabled_in(Some(&on), Experiment::McpConfigServers));
    assert!(!is_enabled_in(Some(&off), Experiment::McpConfigServers));
    {
        let _scope = WorkspaceRootScope::enter(&off);
        assert!(!is_enabled(Experiment::McpConfigServers));
        // The named workspace wins over the thread's.
        assert!(is_enabled_in(Some(&on), Experiment::McpConfigServers));
    }
    // A directory inside a workspace uses the settings of that workspace,
    // including an uncreated child subpath queried through a symlinked root.
    assert!(is_enabled_in(Some(&worktree), Experiment::McpConfigServers));
    #[cfg(unix)]
    {
        let symlink_on = dir.path().join("symlink-on");
        std::os::unix::fs::symlink(&on, &symlink_on).unwrap();
        let future_subpath = symlink_on.join("uncreated/future/worktree");
        assert!(is_enabled_in(
            Some(&future_subpath),
            Experiment::McpConfigServers
        ));
    }

    // An uninstalled workspace must never inherit from `first` or from the
    // thread's scoped workspace, and scoping to an uninstalled workspace must
    // not fall back to `first` either.
    let uninstalled = dir.path().join("uninstalled");
    std::fs::create_dir_all(&uninstalled).unwrap();
    assert!(!is_enabled_in(
        Some(&uninstalled),
        Experiment::McpConfigServers
    ));
    {
        let _scope = WorkspaceRootScope::enter(&on);
        assert!(!is_enabled_in(
            Some(&uninstalled),
            Experiment::McpConfigServers
        ));
    }
    {
        let _scope = WorkspaceRootScope::enter(&uninstalled);
        assert!(!is_enabled(Experiment::McpConfigServers));
    }

    // Virtual / non-host workspace roots (not present on host disk) must also
    // isolate from `first` and match their virtual subdirectories via lexical
    // ancestor walk before canonicalize fallback.
    let vfs_a = std::path::Path::new("/vfs/sudocode-nonexistent-ws-a");
    let vfs_a_sub = vfs_a.join("packages/worker");
    let vfs_b = std::path::Path::new("/vfs/sudocode-nonexistent-ws-b");
    init_workspace_flags(
        vfs_a,
        BTreeMap::from([(String::from("coordinatorMode"), true)]),
    );
    assert!(is_enabled_in(Some(vfs_a), Experiment::CoordinatorMode));
    assert!(is_enabled_in(Some(&vfs_a_sub), Experiment::CoordinatorMode));
    assert!(!is_enabled_in(Some(vfs_b), Experiment::CoordinatorMode));
    assert!(!is_enabled_in(Some(vfs_b), Experiment::McpConfigServers));

    // Reloading a workspace replaces its own flags only.
    init_workspace_flags(&on, BTreeMap::new());
    init_workspace_flags(&off, enabled);
    assert!(!is_enabled_in(Some(&on), Experiment::McpConfigServers));
    assert!(is_enabled_in(Some(&off), Experiment::McpConfigServers));

    // Env falsy beats config truthy.
    let _off = EnvGuard::set("SUDOCODE_ENABLE_MCP", "0");
    assert!(!is_enabled_in(Some(&off), Experiment::McpConfigServers));
}
