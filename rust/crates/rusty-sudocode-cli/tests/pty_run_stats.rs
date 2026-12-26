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
