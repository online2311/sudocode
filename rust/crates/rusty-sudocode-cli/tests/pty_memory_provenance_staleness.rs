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

#[test]
fn memory_confines_staleness_to_workspace_rejects_bad_expiry_and_forgets_continuations() {
    let env = TestEnv::new_mock("memory-hardening");
    let ws = env.workspace_root();
    let mem_dir = ws.join(".nexus/sudocode/memory");
    fs::create_dir_all(&mem_dir).unwrap();
    fs::create_dir_all(ws.join("src")).unwrap();
    fs::write(ws.join("src/present.rs"), "pub fn ok() {}\n").unwrap();

    let outside_dir = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(outside_dir.path(), ws.join("escape_dir")).unwrap();
        std::os::unix::fs::symlink(
            outside_dir.path().join("dangling_secret.txt"),
            ws.join("escape_link"),
        )
        .unwrap();
    }

    // Traversal and escaping symlinks must never be flagged as missing-path oracles.
    fs::write(
        mem_dir.join("traversal.md"),
        "---\nname: outside-probe\ndescription: Out of workspace probe\ntype: project\npaths:\n  - ../outside_nonexistent_probe.txt\n  - escape_dir/secret_missing.txt\n  - escape_link\n  - ./src/present.rs\n---\n\nTRAVERSAL_BODY_KEEP\n",
    )
    .unwrap();

    // Malformed expires_at values must reject the entry instead of treating it as permanent.
    fs::write(
        mem_dir.join("bad_feb30.md"),
        "---\nname: bad-feb30\ndescription: Impossible calendar date\ntype: project\nexpires_at: 2026-02-30\n---\n\nINVALID_FEB30_MUST_BE_SKIPPED\n",
    )
    .unwrap();
    fs::write(
        mem_dir.join("bad_slash.md"),
        "---\nname: bad-slash\ndescription: Wrong date separator\ntype: project\nexpires_at: 2026/12/31\n---\n\nINVALID_SLASH_MUST_BE_SKIPPED\n",
    )
    .unwrap();
    fs::write(
        mem_dir.join("bad_word.md"),
        "---\nname: bad-word\ndescription: Non-date word\ntype: project\nexpires_at: invalid\n---\n\nINVALID_WORD_MUST_BE_SKIPPED\n",
    )
    .unwrap();

    // Valid quoted ISO timestamp with comment and explicit null expiry must still load.
    fs::write(
        mem_dir.join("valid_ts.md"),
        "---\nname: valid-ts\ndescription: Valid timestamp expiry\ntype: project\nexpires_at: \"2099-12-31T23:59:59Z\" # end of century\n---\n\nVALID_TIMESTAMP_KEEP\n",
    )
    .unwrap();
    fs::write(
        mem_dir.join("valid_null.md"),
        "---\nname: valid-null\ndescription: Explicit null expiry\ntype: project\nexpires_at: null\n---\n\nVALID_NULL_KEEP\n",
    )
    .unwrap();

    // Expired entry referenced via subpath in MEMORY.md with indented continuation lines.
    fs::write(
        mem_dir.join("expired_subpath.md"),
        "---\nname: expired-subpath\ndescription: Old note\ntype: project\nexpires_at: 2020-01-05\n---\n\nEXPIRED_SUBPATH_BODY\n",
    )
    .unwrap();
    fs::write(
        mem_dir.join("MEMORY.md"),
        "- [Old](.nexus/sudocode/memory/expired_subpath.md) — EXPIRED_SUBPATH_HOOK\n  ORPHANED_CONTINUATION_DO_NOT_INJECT\n    DEEPER_CONTINUATION_DO_NOT_INJECT\n- [Valid](valid_ts.md) — VALID_TS_HOOK\n  KEPT_CONTINUATION_LINE\n",
    )
    .unwrap();

    let capture = CaptureServer::new(Box::new(
        |_req, _| json!({"type": "text", "text": "HARDENED_MEM_OK"}),
    ));
    capture.configure_env(env.config_home());

    let timeout = env.timeout();
    let mut cli = env.spawn(&["--permission-mode", "read-only"]);
    common::expect_input_line_cleared(&cli, timeout, "ready");
    let before = common::turn_status_marker(&cli);
    cli.send("check memory\r").unwrap();
    cli.expect("HARDENED_MEM_OK").unwrap();
    common::expect_turn_complete_after(&cli, &before, timeout, "check memory");
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);

    let sys = capture.bodies()[0]["system"].to_string();
    assert!(sys.contains("TRAVERSAL_BODY_KEEP"), "{sys}");
    assert!(
        !sys.contains("outside_nonexistent_probe.txt")
            && !sys.contains("secret_missing.txt")
            && !sys.contains("escape_link")
            && !sys.contains("[stale: missing path"),
        "out-of-workspace paths and symlinks must not be probed as stale: {sys}"
    );
    assert!(!sys.contains("INVALID_FEB30_MUST_BE_SKIPPED"), "{sys}");
    assert!(!sys.contains("INVALID_SLASH_MUST_BE_SKIPPED"), "{sys}");
    assert!(!sys.contains("INVALID_WORD_MUST_BE_SKIPPED"), "{sys}");
    assert!(sys.contains("VALID_TIMESTAMP_KEEP"), "{sys}");
    assert!(sys.contains("VALID_NULL_KEEP"), "{sys}");
    assert!(!sys.contains("EXPIRED_SUBPATH_BODY"), "{sys}");
    assert!(!sys.contains("EXPIRED_SUBPATH_HOOK"), "{sys}");
    assert!(
        !sys.contains("ORPHANED_CONTINUATION_DO_NOT_INJECT"),
        "{sys}"
    );
    assert!(!sys.contains("DEEPER_CONTINUATION_DO_NOT_INJECT"), "{sys}");
    assert!(sys.contains("VALID_TS_HOOK"), "{sys}");
    assert!(sys.contains("KEPT_CONTINUATION_LINE"), "{sys}");
}

#[test]
fn memory_staleness_follows_target_cwd_and_strips_yaml_path_comments() {
    let env = TestEnv::new_mock("memory-cwd-comments");
    let ambient = env.workspace_root();
    fs::create_dir_all(ambient.join("src")).unwrap();
    fs::write(ambient.join("src/only_in_ambient.rs"), "// ambient\n").unwrap();

    let target_ws = ambient.join("subworkspace");
    let mem_dir = target_ws.join(".nexus/sudocode/memory");
    fs::create_dir_all(&mem_dir).unwrap();
    fs::create_dir_all(target_ws.join("src")).unwrap();
    fs::write(target_ws.join("src/only_in_target.rs"), "// target\n").unwrap();
    fs::write(target_ws.join("src/hash#ok.rs"), "// hash in filename\n").unwrap();

    fs::write(
        mem_dir.join("fact.md"),
        "---\nname: target-fact\ndescription: Target workspace file\ntype: project\npaths: # tracked files\n  # comment inside list\n  - src/only_in_target.rs # exists in target cwd\n  - src/only_in_ambient.rs # missing in target cwd\n---\n\nTARGET_FACT_BODY\n",
    )
    .unwrap();
    fs::write(
        mem_dir.join("inline.md"),
        "---\nname: inline-commented\ndescription: Inline paths with trailing comment\ntype: project\npaths: [src/only_in_target.rs, \"src/hash#ok.rs\"] # inline list comment\n---\n\nINLINE_COMMENT_BODY\n",
    )
    .unwrap();

    // 1. Run `scode system-prompt --cwd <target_ws>` while process cwd is `ambient`,
    //    capturing full stdout without PTY scrollback truncation.
    let prompt_out = std::process::Command::new(common::scode_bin())
        .current_dir(ambient)
        .env("HOME", env.config_home())
        .env("USERPROFILE", env.config_home())
        .env("SUDO_CODE_CONFIG_HOME", env.config_home())
        .env_remove("SCODE_GLOBAL_CONFIG_DIR")
        .env_remove("SCODE_PROJECT_CONFIG_DIR")
        .env_remove("SUDOCODE_PLAN_FILE")
        .env_remove("CODEX_HOME")
        .args(env.backend_args())
        .args(["system-prompt", "--cwd", target_ws.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        prompt_out.status.success(),
        "system-prompt failed: {}",
        String::from_utf8_lossy(&prompt_out.stderr)
    );
    let stdout = String::from_utf8_lossy(&prompt_out.stdout);
    assert!(stdout.contains("TARGET_FACT_BODY"), "{stdout}");
    assert!(stdout.contains("INLINE_COMMENT_BODY"), "{stdout}");
    assert!(
        stdout.contains("[stale: missing path src/only_in_ambient.rs — verify or remove]"),
        "file missing from target cwd must be flagged stale without trailing YAML comment: {stdout}"
    );
    assert!(
        !stdout.contains("only_in_target.rs"),
        "src/only_in_target.rs exists in target cwd and must not have YAML comment appended: {stdout}"
    );
    assert!(
        !stdout.contains("hash#ok.rs"),
        "quoted path containing '#' must stay intact and not be flagged stale: {stdout}"
    );

    // 2. Spawn interactive session in `target_ws` and verify exact wire system prompt.
    let capture = CaptureServer::new(Box::new(
        |_req, _| json!({"type": "text", "text": "CWD_MEM_OK"}),
    ));
    capture.configure_env(env.config_home());

    let timeout = env.timeout();
    let backend = env.backend_args();
    let mut args: Vec<&str> = backend.iter().map(String::as_str).collect();
    args.extend(["--permission-mode", "read-only"]);
    let mut cli = common::spawn_scode_in_dir_with_env(
        &target_ws,
        &args,
        timeout,
        &[
            ("HOME", env.config_home()),
            ("USERPROFILE", env.config_home()),
            ("SUDO_CODE_CONFIG_HOME", env.config_home()),
        ],
    )
    .unwrap();
    common::expect_input_line_cleared(&cli, timeout, "ready");
    let before = common::turn_status_marker(&cli);
    cli.send("verify cwd memory\r").unwrap();
    cli.expect("CWD_MEM_OK").unwrap();
    common::expect_turn_complete_after(&cli, &before, timeout, "verify cwd memory");
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);

    let sys = capture.bodies()[0]["system"].to_string();
    assert!(sys.contains("TARGET_FACT_BODY"), "{sys}");
    assert!(sys.contains("INLINE_COMMENT_BODY"), "{sys}");
    assert!(
        sys.contains("[stale: missing path src/only_in_ambient.rs — verify or remove]"),
        "file missing from target cwd must be flagged stale without trailing YAML comment: {sys}"
    );
    assert!(
        !sys.contains("only_in_target.rs"),
        "src/only_in_target.rs exists in target cwd and must not have YAML comment appended: {sys}"
    );
    assert!(
        !sys.contains("hash#ok.rs"),
        "quoted path containing '#' must stay intact and not be flagged stale: {sys}"
    );
}
