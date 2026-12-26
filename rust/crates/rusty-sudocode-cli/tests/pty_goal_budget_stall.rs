//! Verify `/goal` stall tracking across todo toggling/pruning (`SUDOCODE_TODO_STORE`
//! included), cancelled-turn `new_finding` cleanup, hook failure classifications,
//! and `/grill-me` plan-phase failure counter reset.
#[path = "support/capture_server.rs"]
mod capture_server;
mod common;

use capture_server::CaptureServer;
use common::TestEnv;
use serde_json::{json, Value};

fn tool_use(id: &str, name: &str, input: &Value) -> Value {
    json!({"type": "tool_use", "id": id, "name": name, "input": input})
}

fn text(s: &str) -> Value {
    json!({"type": "text", "text": s})
}

fn todo_item(content: &str, status: &str) -> Value {
    json!({
        "content": content,
        "status": status,
        "activeForm": content,
    })
}

#[test]
fn toggling_same_todo_does_not_bypass_stall() {
    // Toggling the same todo item Completed -> Pending -> Completed must stall after 4 non-progress turns
    // (Turn 1 completes `step-a` once, Turns 2..5 toggle `step-a` Pending/Completed with repeated `exit 1` -> stalls at Turn 5).
    for use_override in [false, true] {
        let env = TestEnv::new_mock(if use_override {
            "goal-todo-toggle-override"
        } else {
            "goal-todo-toggle-direct"
        });
        let override_file = env.workspace_root().join("override-todos.json");
        let next = std::sync::Mutex::new((0_usize, Vec::<Value>::new()));
        let capture = CaptureServer::new(Box::new(move |_req, _n| {
            let (turn, queue) = &mut *next.lock().unwrap();
            if queue.is_empty() {
                *turn += 1;
                let t = *turn;
                let status = if t % 2 == 1 { "completed" } else { "pending" };
                let calls = vec![
                    tool_use(
                        &format!("todo-{t}"),
                        "TodoWrite",
                        &json!({"todos": [todo_item("step-a", status)]}),
                    ),
                    tool_use(&format!("fail-{t}"), "bash", &json!({"command": "exit 1"})),
                ];
                queue.extend(calls.into_iter().rev());
                queue.insert(0, text(&format!("DIRECT_TOGGLE_{t}")));
            }
            queue.pop().unwrap()
        }));
        capture.configure_env(env.config_home());
        let timeout = env.timeout();
        let mut vars = vec![("SUDOCODE_INTERRUPT_QUEUE_MODE", "queue")];
        let override_str = override_file.to_str().unwrap().to_owned();
        if use_override {
            vars.push(("SUDOCODE_TODO_STORE", &override_str));
        }
        let mut cli = env.spawn_with_env(&["--permission-mode", "danger-full-access"], &vars);
        common::expect_input_line_cleared(&cli, timeout, "ready");
        let before = common::turn_status_marker(&cli);
        cli.send("/goal --max-turns 8 Toggle same item\r").unwrap();
        cli.expect("Goal · stalled · Four turns with repeated failures")
            .unwrap_or_else(|e| panic!("{e:?}\n{}", cli.render(common::screen_contents)));
        common::expect_turn_complete_after(&cli, &before, timeout, "direct toggle stalled");
        cli.send("/goal\r").unwrap();
        cli.expect("Goal · stalled · 5 turns").unwrap();
        common::expect_input_line_cleared(&cli, timeout, "stalled at 5 turns");
        cli.send("/exit\r").unwrap();
        assert_eq!(cli.expect_eof().unwrap(), 0);
    }
}

#[test]
fn pruning_completed_todo_while_completing_new_todo_counts_progress() {
    // Pruning an already-completed item while completing a genuinely new item MUST count as progress
    // (including when SUDOCODE_TODO_STORE is set): Turn 1 completes A, Turn 2 fails, Turn 3 fails,
    // Turn 4 prunes A and completes B (resetting counter), Turn 5 fails, Turn 6 hits max-turns 6.
    for use_override in [false, true] {
        let env = TestEnv::new_mock(if use_override {
            "goal-todo-prune-override"
        } else {
            "goal-todo-prune"
        });
        let override_file = env.workspace_root().join("prune-todos.json");
        let next = std::sync::Mutex::new((0_usize, Vec::<Value>::new()));
        let capture = CaptureServer::new(Box::new(move |_req, _n| {
            let (turn, queue) = &mut *next.lock().unwrap();
            if queue.is_empty() {
                *turn += 1;
                let t = *turn;
                let mut calls = Vec::new();
                if t == 1 {
                    calls.push(tool_use(
                        "todo-1",
                        "TodoWrite",
                        &json!({"todos": [todo_item("first-done", "completed")]}),
                    ));
                } else if t == 4 {
                    calls.push(tool_use(
                        "todo-4",
                        "TodoWrite",
                        &json!({"todos": [todo_item("second-done", "completed")]}),
                    ));
                }
                calls.push(tool_use(
                    &format!("fail-{t}"),
                    "bash",
                    &json!({"command": "exit 1"}),
                ));
                queue.extend(calls.into_iter().rev());
                queue.insert(0, text(&format!("PRUNE_TURN_{t}")));
            }
            queue.pop().unwrap()
        }));
        capture.configure_env(env.config_home());
        let timeout = env.timeout();
        let mut vars = vec![("SUDOCODE_INTERRUPT_QUEUE_MODE", "queue")];
        let override_str = override_file.to_str().unwrap().to_owned();
        if use_override {
            vars.push(("SUDOCODE_TODO_STORE", &override_str));
        }
        let mut cli = env.spawn_with_env(&["--permission-mode", "danger-full-access"], &vars);
        common::expect_input_line_cleared(&cli, timeout, "ready");
        let before = common::turn_status_marker(&cli);
        cli.send("/goal --max-turns 6 Prune completed todos\r")
            .unwrap();
        cli.expect("Goal · budget exhausted")
            .unwrap_or_else(|e| panic!("{e:?}\n{}", cli.render(common::screen_contents)));
        common::expect_turn_complete_after(&cli, &before, timeout, "prune budget exhausted");
        cli.send("/goal\r").unwrap();
        cli.expect("Goal · budget_exhausted · 6 turns").unwrap();
        common::expect_input_line_cleared(&cli, timeout, "6 turns completed");
        cli.send("/exit\r").unwrap();
        assert_eq!(cli.expect_eof().unwrap(), 0);
    }
}

#[cfg(unix)]
#[test]
fn cancelled_goal_turn_clears_new_finding_before_resume() {
    let env = TestEnv::new_mock("goal-cancel-finding-reset");
    let marker = env.workspace_root().join("in-slow-cmd");
    let slow_cmd = format!("touch '{}'; sleep 30", marker.display());
    let phase = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let phase_clone = phase.clone();
    let capture = CaptureServer::new(Box::new(move |_req, _n| {
        let step = phase_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        match step {
            0 => tool_use(
                "find-1",
                "TodoWrite",
                &json!({"decisions": {"add_confirmed": ["Cancelled turn finding"]}}),
            ),
            1 => tool_use("slow-1", "bash", &json!({"command": slow_cmd})),
            // After Esc cancels turn 1 and `/goal resume` starts, every turn fails `exit 1` without new progress.
            s if s % 2 == 0 => {
                tool_use(&format!("fail-{s}"), "bash", &json!({"command": "exit 1"}))
            }
            s => text(&format!("RESUMED_STEP_{s}")),
        }
    }));
    capture.configure_env(env.config_home());

    let timeout = env.timeout();
    let mut cli = env.spawn_with_env(
        &["--permission-mode", "danger-full-access"],
        &[("SUDOCODE_INTERRUPT_QUEUE_MODE", "queue")],
    );
    common::expect_input_line_cleared(&cli, timeout, "ready");
    cli.send("/goal --max-turns 8 Cancel after finding\r")
        .unwrap();

    let deadline = std::time::Instant::now() + timeout;
    while !marker.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for slow bash marker"
        );
        std::thread::sleep(std::time::Duration::from_millis(30));
    }
    // Interrupt the turn with Esc.
    cli.send("\x1b").unwrap();
    common::expect_input_line_cleared(&cli, timeout, "cancelled turn");

    // Ensure subsequent responses pair cleanly (tool_use on even offset from current step).
    let cur = phase.load(std::sync::atomic::Ordering::SeqCst);
    if cur % 2 == 1 {
        phase.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    let before = common::turn_status_marker(&cli);
    cli.send("/goal resume\r").unwrap();
    // Must stall after 4 resumed turns (5 total turns counting the interrupted turn), NOT 5 resumed turns!
    cli.expect("Goal · stalled · Four turns with repeated failures")
        .unwrap_or_else(|e| panic!("{e:?}\n{}", cli.render(common::screen_contents)));
    common::expect_turn_complete_after(&cli, &before, timeout, "resumed goal stalled");
    cli.send("/goal\r").unwrap();
    cli.expect("Goal · stalled · 5 turns").unwrap();
    common::expect_input_line_cleared(&cli, timeout, "5 total turns");
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
}

fn write_hook_fixtures(env: &TestEnv) {
    const PRE_HOOK: &str = r#"
import json, os, sys
inp = json.loads(os.environ.get("HOOK_TOOL_INPUT", "{}"))
cmd = inp.get("command", "")
if "CRASH_PRE_HOOK" in cmd:
    print("hook script crashed", file=sys.stderr)
    sys.exit(1)
if "DENY_PRE_HOOK" in cmd:
    print("explicit policy block", file=sys.stderr)
    sys.exit(2)
"#;
    const POST_FAIL_HOOK: &str =
        "import sys\nprint('post-failure hook diagnostics')\nsys.exit(0)\n";
    std::fs::write(env.workspace_root().join("pre_hook.py"), PRE_HOOK).unwrap();
    std::fs::write(
        env.workspace_root().join("post_fail_hook.py"),
        POST_FAIL_HOOK,
    )
    .unwrap();
    let py = common::resolve_python();
    std::fs::write(
        env.config_home().join("settings.json"),
        json!({
            "hooks": {
                "PreToolUse": [format!("{py} pre_hook.py")],
                "PostToolUseFailure": [format!("{py} post_fail_hook.py")],
            }
        })
        .to_string(),
    )
    .unwrap();
}

#[test]
fn pre_hook_crash_and_post_hook_feedback_classify_and_report_cleanly() {
    let env = TestEnv::new_mock("hook-failure-kinds-and-detail");
    write_hook_fixtures(&env);

    let capture = CaptureServer::new(Box::new(|_req, n| match n {
        1 => tool_use(
            "pre-crash",
            "bash",
            &json!({"command": "echo CRASH_PRE_HOOK"}),
        ),
        2 => text("PRE_CRASH_DONE"),
        3 => tool_use(
            "pre-deny",
            "bash",
            &json!({"command": "echo DENY_PRE_HOOK"}),
        ),
        4 => text("PRE_DENY_DONE"),
        5 => tool_use(
            "env-1",
            "bash",
            &json!({"command": "scode_missing_binary_for_detail_88888"}),
        ),
        6 => text("GOAL_ENV_1"),
        7 => tool_use(
            "env-2",
            "bash",
            &json!({"command": "scode_missing_binary_for_detail_88888"}),
        ),
        _ => text("GOAL_ENV_2"),
    }));
    capture.configure_env(env.config_home());

    let timeout = env.timeout();
    let mut cli = env.spawn_with_env(
        &["--permission-mode", "danger-full-access"],
        &[("SUDOCODE_INTERRUPT_QUEUE_MODE", "queue")],
    );
    common::expect_input_line_cleared(&cli, timeout, "ready");

    for (prompt, expected) in [
        ("trigger pre crash", "PRE_CRASH_DONE"),
        ("trigger pre deny", "PRE_DENY_DONE"),
    ] {
        let before = common::turn_status_marker(&cli);
        cli.send(&format!("{prompt}\r")).unwrap();
        cli.expect(expected).unwrap();
        common::expect_turn_complete_after(&cli, &before, timeout, expected);
    }

    let before = common::turn_status_marker(&cli);
    cli.send("/goal Trigger hooked env detail\r").unwrap();
    cli.expect("GOAL_ENV_2").unwrap();
    common::expect_turn_complete_after(&cli, &before, timeout, "goal blocked");

    cli.send("/goal\r").unwrap();
    cli.expect("scode_missing_binary_for_detail_88888")
        .unwrap_or_else(|e| {
            panic!(
                "failure_detail lost stderr behind trailing hook feedback: {e:?}\n{}",
                cli.render(common::screen_contents)
            )
        });
    common::expect_input_line_cleared(&cli, timeout, "goal detail");
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);

    let ledger_raw =
        std::fs::read_to_string(env.config_home().join("cache/run-stats/events.jsonl")).unwrap();
    let tool_failures: Vec<Value> = ledger_raw
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .filter(|v| v["type"] == "tool_failure")
        .collect();
    assert_eq!(
        tool_failures[0]["failure_kind"], "environment",
        "crashed PreToolUse hook must classify as environment, not policy_denied: {tool_failures:?}"
    );
    assert_eq!(
        tool_failures[1]["failure_kind"], "policy_denied",
        "explicit PreToolUse exit 2 must classify as policy_denied: {tool_failures:?}"
    );
}

#[test]
fn interview_plan_transition_resets_failure_counter() {
    let env = TestEnv::new_mock("grill-plan-resets-failures");
    let capture = CaptureServer::new(Box::new(|_req, n| match n {
        // Two invalid requests in Phase::Interview (failures = 2).
        1 => tool_use(
            "bad-1",
            "write_file",
            &json!({"path": "nope.txt", "content": "x"}),
        ),
        2 => tool_use(
            "bad-2",
            "write_file",
            &json!({"path": "nope.txt", "content": "x"}),
        ),
        // Valid handoff to Phase::Plan -> must reset failures to 0!
        3 => tool_use(
            "handoff",
            "finish_interview",
            &json!({"summary": "Agreed on plan.", "next": "plan"}),
        ),
        // One invalid request in Phase::Plan -> must NOT stop the interview at 3!
        4 => tool_use(
            "bad-in-plan",
            "write_file",
            &json!({"path": "nope.txt", "content": "x"}),
        ),
        _ => text("PLAN_PHASE_SURVIVED"),
    }));
    capture.configure_env(env.config_home());

    let timeout = env.timeout();
    let mut cli = env.spawn_with_env_at_size(
        &["--permission-mode", "danger-full-access"],
        &[("SUDOCODE_EXPERIMENT_GRILL_ME", "1")],
        60,
        150,
    );
    common::expect_input_line_cleared(&cli, timeout, "ready");
    let before = common::turn_status_marker(&cli);
    cli.send("/grill-me Plan the sync module\r").unwrap();
    common::expect_screen(
        &cli,
        |screen| screen.contains("Interview summary"),
        timeout,
        "Interview summary",
    );
    // Select option 2 to transition into Phase::Plan.
    cli.send("2").unwrap();
    cli.expect("PLAN_PHASE_SURVIVED").unwrap_or_else(|e| {
        panic!(
            "interview stopped prematurely in Plan phase: {e:?}\n{}",
            cli.render(common::screen_contents)
        )
    });
    common::expect_turn_complete_after(&cli, &before, timeout, "plan phase survived");
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
}
