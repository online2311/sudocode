//! Verify the local operational failure ledger and `scode run stats [--json]`.
#[path = "support/capture_server.rs"]
mod capture_server;
mod common;

use capture_server::CaptureServer;
use common::TestEnv;
use serde_json::{json, Value};

#[test]
fn run_stats_reports_recorded_failures_goals_and_survives_malformed_rows() {
    let env = TestEnv::new_mock("run-stats");
    let capture = CaptureServer::new(Box::new(|_req, n| match n {
        1 => json!({
            "type": "tool_use",
            "id": "rs-env",
            "name": "bash",
            "input": {"command": "scode_missing_stats_cmd_77777"}
        }),
        _ => json!({"type": "text", "text": "STATS_GOAL_DONE"}),
    }));
    capture.configure_env(env.config_home());

    let timeout = env.timeout();
    let mut cli = env.spawn_with_env(
        &["--permission-mode", "danger-full-access"],
        &[("SUDOCODE_INTERRUPT_QUEUE_MODE", "queue")],
    );
    common::expect_input_line_cleared(&cli, timeout, "ready");
    let before = common::turn_status_marker(&cli);
    cli.send("/goal --max-turns 1 Trigger stats\r").unwrap();
    cli.expect("STATS_GOAL_DONE").unwrap();
    common::expect_turn_complete_after(&cli, &before, timeout, "goal turn");
    cli.send("/goal\r").unwrap();
    cli.expect("Goal · budget_exhausted · 1 turns").unwrap();
    common::expect_input_line_cleared(&cli, timeout, "goal status");
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);

    let ledger = env.config_home().join("cache/run-stats/events.jsonl");
    seed_ledger_events(&ledger);

    // JSON output.
    let mut json_cmd = env.spawn(&["run", "stats", "--json"]);
    json_cmd.resize(120, 240).unwrap();
    json_cmd.expect("\"schema_version\": 1").unwrap();
    assert_eq!(json_cmd.expect_eof().unwrap(), 0);
    let screen = json_cmd.render(common::screen_contents);
    let json_start = screen.find('{').expect("json payload");
    let json_end = screen.rfind('}').expect("json end");
    let report: Value = serde_json::from_str(&screen[json_start..=json_end]).unwrap();
    assert_eq!(report["malformed_rows"], 1, "{report}");
    assert_eq!(
        report["tool_failures"]["by_kind"]["environment"], 1,
        "{report}"
    );
    assert_eq!(
        report["goals"]["by_status"]["budget_exhausted"], 1,
        "{report}"
    );

    assert_eq!(
        report["tool_failures"]["by_kind"]["invalid_input"], 1,
        "{report}"
    );
    assert_eq!(report["goals"]["total"], 2, "{report}");
    assert_eq!(report["goals"]["by_status"]["complete"], 1, "{report}");
    assert_eq!(report["goals"]["total_turns"], 7, "{report}");
    let runs = &report["collaborations"];
    assert_eq!(runs["runs"], 4, "{report}");
    let percent = |name: &str| runs[name].as_f64().unwrap().round();
    assert!(
        (percent("first_pass_rate_pct") - 67.0).abs() < 0.1,
        "{runs}"
    );
    assert!(
        (percent("environment_blocked_share_pct") - 25.0).abs() < 0.1,
        "{runs}"
    );

    // Human-readable output.
    let mut text_cmd = env.spawn(&["run", "stats"]);
    text_cmd.expect("run stats").unwrap();
    text_cmd.expect("environment").unwrap();
    text_cmd.expect("budget_exhausted").unwrap();
    text_cmd.expect("first-pass rate    66.7%").unwrap();
    assert_eq!(text_cmd.expect_eof().unwrap(), 0);
}

fn seed_ledger_events(ledger: &std::path::Path) {
    // One malformed row, one verified run without rework, one with a return and
    // one stopped by its environment. A rotated file holds the older events.
    assert!(ledger.exists(), "expected ledger at {}", ledger.display());
    let mut existing = std::fs::read_to_string(ledger).unwrap();
    existing.push_str("{corrupt row\n");
    for (run, kind) in [
        (1, "verified"),
        (2, "return"),
        (2, "verified"),
        (3, "environment_blocked"),
        (3, "verified"),
        (4, "check_failed"),
    ] {
        let row = json!({
            "at_unix_secs": 1, "sid": "s", "type": "collaboration_event",
            "run": format!("00000000-0000-4000-8000-{run:012}"), "mode": "teamwork", "kind": kind,
        });
        existing.push_str(&row.to_string());
        existing.push('\n');
    }
    // A resumed goal: only its last outcome counts, with the usage up to then.
    for (status, turns) in [("stalled", 4), ("complete", 6)] {
        let row = json!({
            "at_unix_secs": 1, "sid": "s", "type": "goal_outcome",
            "goal": "00000000-0000-4000-8000-0000000000aa",
            "status": status, "turns": turns, "tokens": 0, "elapsed_ms": 0,
        });
        existing.push_str(&row.to_string());
        existing.push('\n');
    }
    std::fs::write(ledger, existing).unwrap();
    let old = json!({
        "at_unix_secs": 1, "sid": "s", "type": "tool_failure",
        "tool": "read_file", "failure_kind": "invalid_input",
    });
    std::fs::write(ledger.with_extension("jsonl.1"), format!("{old}\n")).unwrap();
}

fn run_stats_json(env: &TestEnv, extra_args: &[&str]) -> Value {
    let mut args = vec!["run", "stats", "--json"];
    args.extend_from_slice(extra_args);
    let mut cmd = env.spawn(&args);
    cmd.resize(120, 240).unwrap();
    cmd.expect("\"schema_version\": 1").unwrap();
    assert_eq!(cmd.expect_eof().unwrap(), 0);
    let screen = cmd.render(common::screen_contents);
    let start = screen.find('{').expect("json start");
    let end = screen.rfind('}').expect("json end");
    serde_json::from_str(&screen[start..=end]).unwrap()
}

#[test]
fn run_stats_limit_scopes_malformed_rows_and_reads_canonical_rotated_path() {
    // Missing ledger directory returns an empty report without creating directories or lock files.
    let empty_env = TestEnv::new_mock("run-stats-empty");
    let empty_ledger_dir = empty_env.config_home().join("cache/run-stats");
    let empty_report = run_stats_json(&empty_env, &[]);
    assert_eq!(empty_report["total_events"], 0, "{empty_report}");
    assert_eq!(empty_report["malformed_rows"], 0, "{empty_report}");
    assert!(!empty_ledger_dir.exists());

    let env = TestEnv::new_mock("run-stats-limit");
    let ledger_dir = env.config_home().join("cache/run-stats");
    std::fs::create_dir_all(&ledger_dir).unwrap();
    let ledger = ledger_dir.join("events.jsonl");
    let rotated = ledger_dir.join("events.jsonl.1");

    let row = |tool: &str, kind: &str| {
        json!({
            "at_unix_secs": 1,
            "sid": "s",
            "type": "tool_failure",
            "tool": tool,
            "failure_kind": kind,
        })
        .to_string()
    };
    std::fs::write(
        &rotated,
        format!(
            "{{historical corrupt in rotated\n{}\n",
            row("read_file", "invalid_input")
        ),
    )
    .unwrap();
    std::fs::write(
        &ledger,
        format!(
            "{{historical corrupt before window\n{}\n{{recent corrupt in window\n{}\n",
            row("bash", "environment"),
            row("write_file", "policy_denied"),
        ),
    )
    .unwrap();

    let report = run_stats_json(&env, &["--limit", "2"]);
    assert_eq!(report["total_events"], 2, "{report}");
    assert_eq!(
        report["malformed_rows"], 1,
        "historical malformed rows before the --limit 2 window must be excluded: {report}"
    );
    assert!(
        report["tool_failures"]["by_kind"]["invalid_input"].is_null(),
        "{report}"
    );
    assert_eq!(
        report["tool_failures"]["by_kind"]["environment"], 1,
        "{report}"
    );
    assert_eq!(
        report["tool_failures"]["by_kind"]["policy_denied"], 1,
        "{report}"
    );

    let full = run_stats_json(&env, &[]);
    assert_eq!(full["total_events"], 3, "{full}");
    assert_eq!(full["malformed_rows"], 3, "{full}");
    assert_eq!(
        full["tool_failures"]["by_kind"]["invalid_input"], 1,
        "{full}"
    );

    let zero = run_stats_json(&env, &["--limit", "0"]);
    assert_eq!(zero["total_events"], 0, "{zero}");
    assert_eq!(zero["malformed_rows"], 0, "{zero}");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        struct RestoreDirMode<'a>(&'a std::path::Path);
        impl Drop for RestoreDirMode<'_> {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(self.0, std::fs::Permissions::from_mode(0o755));
            }
        }
        let ro_env = TestEnv::new_mock("run-stats-readonly");
        let ro_dir = ro_env.config_home().join("cache/run-stats");
        std::fs::create_dir_all(&ro_dir).unwrap();
        std::fs::write(
            ro_dir.join("events.jsonl"),
            format!("{}\n", row("bash", "execution_failure")),
        )
        .unwrap();
        std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let restore = RestoreDirMode(&ro_dir);
        let enforced = {
            let probe = ro_dir.join(".perm-probe");
            let wrote = std::fs::write(&probe, b"x").is_ok();
            if wrote {
                let _ = std::fs::remove_file(&probe);
            }
            !wrote
        };
        let ro_report = run_stats_json(&ro_env, &[]);
        drop(restore);
        assert_eq!(ro_report["total_events"], 1, "{ro_report}");
        if enforced {
            assert!(!ro_dir.join("events.jsonl.lock").exists());
        }
    }
}

#[test]
fn run_stats_waits_for_active_ledger_rotation_lock() {
    use std::fs::OpenOptions;
    use std::process::Command;
    use std::sync::mpsc;
    use std::time::Duration;

    struct UnlockOnDrop(std::fs::File);
    impl Drop for UnlockOnDrop {
        fn drop(&mut self) {
            let _ = self.0.unlock();
        }
    }

    let env = TestEnv::new_mock("run-stats-rotation-lock");
    let ledger_dir = env.config_home().join("cache/run-stats");
    std::fs::create_dir_all(&ledger_dir).unwrap();
    let active = ledger_dir.join("events.jsonl");
    let rotated = ledger_dir.join("events.jsonl.1");
    let lock_path = ledger_dir.join("events.jsonl.lock");
    let row = |tool: &str, kind: &str| {
        json!({
            "at_unix_secs": 1,
            "sid": "s",
            "type": "tool_failure",
            "tool": tool,
            "failure_kind": kind,
        })
        .to_string()
    };
    std::fs::write(&active, format!("{}\n", row("bash", "environment"))).unwrap();

    let lock_file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .unwrap();
    lock_file.lock().unwrap();
    let lock_guard = UnlockOnDrop(lock_file);

    let bin = common::scode_bin();
    let cwd = env.workspace_root().to_path_buf();
    let config_home = env.config_home().to_path_buf();
    let backend_args = env.backend_args();
    let (started_tx, started_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        started_tx.send(()).unwrap();
        let output = Command::new(&bin)
            .current_dir(&cwd)
            .env("HOME", &config_home)
            .env("USERPROFILE", &config_home)
            .env("SUDO_CODE_CONFIG_HOME", &config_home)
            .env_remove("SCODE_GLOBAL_CONFIG_DIR")
            .env_remove("SCODE_PROJECT_CONFIG_DIR")
            .env_remove("SUDOCODE_PLAN_FILE")
            .env_remove("CODEX_HOME")
            .args(&backend_args)
            .args(["run", "stats", "--json"])
            .output()
            .unwrap();
        done_tx.send(()).unwrap();
        output
    });

    started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        done_rx.try_recv().is_err(),
        "run stats must wait while exclusive rotation lock is held"
    );
    std::fs::rename(&active, &rotated).unwrap();
    std::fs::write(&active, format!("{}\n", row("read_file", "invalid_input"))).unwrap();
    drop(lock_guard);

    let output = reader.join().unwrap();
    assert!(
        output.status.success(),
        "run stats failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["total_events"], 2, "{report}");
    assert_eq!(
        report["tool_failures"]["by_kind"]["environment"], 1,
        "{report}"
    );
    assert_eq!(
        report["tool_failures"]["by_kind"]["invalid_input"], 1,
        "{report}"
    );
}
