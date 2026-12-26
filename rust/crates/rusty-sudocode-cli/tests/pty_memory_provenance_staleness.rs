//! Verify memory provenance frontmatter filters expired entries at startup,
//! flags missing paths as stale, and keeps the cached system prompt byte-identical.
#[path = "support/capture_server.rs"]
mod capture_server;
mod common;

use capture_server::CaptureServer;
use common::TestEnv;
use serde_json::json;
use std::fs;

#[test]
fn memory_expiry_and_missing_path_staleness_checked_once_at_startup() {
    let env = TestEnv::new_mock("memory-provenance");
    let mem_dir = env.workspace_root().join(".nexus/sudocode/memory");
    fs::create_dir_all(&mem_dir).unwrap();
    fs::create_dir_all(env.workspace_root().join("src")).unwrap();
    fs::write(
        env.workspace_root().join("src/live.rs"),
        "pub fn live() {}\n",
    )
    .unwrap();

    fs::write(
        mem_dir.join("expired.md"),
        "---\nname: expired-freeze\ndescription: Old merge freeze\ntype: project\nexpires_at: 2020-1-5 # release day\n---\n\nEXPIRED_MARKER_DO_NOT_INJECT\n",
    )
    .unwrap();
    fs::write(
        mem_dir.join("missing.md"),
        "---\nname: deleted-auth\ndescription: Legacy auth path\ntype: project\npaths:\n  - src/deleted_auth.rs\n  - src/live.rs\n---\n\nMISSING_PATH_MARKER\n",
    )
    .unwrap();
    fs::write(
        mem_dir.join("fresh.md"),
        "---\nname: active-rule\ndescription: Current rule\ntype: project\nexpires_at: 2099-12-31\npaths: [src/live.rs]\n---\n\nFRESH_MARKER_KEEP\n",
    )
    .unwrap();

    // `paths` items need no indent, and a later key ends the list.
    fs::write(
        mem_dir.join("flat.md"),
        "---\nname: flat-list\ndescription: Flat list\npaths:\n- src/gone.rs\ntype: project\n---\n\nFLAT_LIST_MARKER\n",
    )
    .unwrap();
    // The project store comes first, but its expired file must not hide the
    // current user memory of the same name.
    let user_dir = env.config_home().join("memory");
    fs::create_dir_all(&user_dir).unwrap();
    fs::write(
        user_dir.join("expired.md"),
        "---\nname: replacement\ndescription: Same file name\ntype: user\n---\n\nREPLACEMENT_MARKER\n",
    )
    .unwrap();

    fs::write(
        mem_dir.join("MEMORY.md"),
        "- [Freeze](expired.md) — EXPIRED_HOOK\n- [Rule](fresh.md) — FRESH_HOOK\n",
    )
    .unwrap();

    let capture = CaptureServer::new(Box::new(
        |_req, n| json!({"type": "text", "text": format!("MEM_REPLY_{n}")}),
    ));
    capture.configure_env(env.config_home());

    let timeout = env.timeout();
    let mut cli = env.spawn(&["--permission-mode", "read-only"]);
    common::expect_input_line_cleared(&cli, timeout, "ready");
    let before = common::turn_status_marker(&cli);
    cli.send("first turn\r").unwrap();
    cli.expect("MEM_REPLY_1").unwrap();
    common::expect_turn_complete_after(&cli, &before, timeout, "first turn");
    let before = common::turn_status_marker(&cli);
    cli.send("second turn\r").unwrap();
    cli.expect("MEM_REPLY_2").unwrap();
    common::expect_turn_complete_after(&cli, &before, timeout, "second turn");
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);

    let bodies = capture.bodies();
    assert_eq!(bodies.len(), 2);
    let sys1 = bodies[0]["system"].to_string();
    let sys2 = bodies[1]["system"].to_string();
    assert_eq!(
        sys1, sys2,
        "system prompt must stay byte-identical across turns"
    );
    assert!(
        !sys1.contains("EXPIRED_MARKER_DO_NOT_INJECT"),
        "expired entry must be omitted: {sys1}"
    );
    assert!(
        sys1.contains("MISSING_PATH_MARKER"),
        "missing-path entry should still inject with stale flag: {sys1}"
    );
    assert!(
        sys1.contains("[stale: missing path src/deleted_auth.rs"),
        "missing path must be flagged stale: {sys1}"
    );
    assert!(
        sys1.contains("FRESH_MARKER_KEEP") && !sys1.contains("src/live.rs — verify"),
        "fresh entry must not be flagged stale: {sys1}"
    );
    assert!(
        sys1.contains("[stale: missing path src/gone.rs") && sys1.contains("FLAT_LIST_MARKER"),
        "an unindented list must be read: {sys1}"
    );
    assert!(sys1.contains("REPLACEMENT_MARKER"), "{sys1}");
    assert!(
        sys1.contains("FRESH_HOOK") && !sys1.contains("EXPIRED_HOOK"),
        "the index must not keep an expired memory's line: {sys1}"
    );
}
