//! Verify `/goal` budgets (`budget_exhausted`), evidence-based stall detection (`stalled`
//! with escalation nudge), and fast `Environment` blocking (`blocked`).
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

#[test]
fn goal_budget_exhausted_then_resume_and_complete() {
    let env = TestEnv::new_mock("goal-budget");
    let capture = CaptureServer::new(Box::new(|_req, n| match n {
        1 => tool_use("b1", "get_goal", &json!({})),
        2 => text("BUDGET_TURN_1"),
        3 => tool_use("b2", "get_goal", &json!({})),
        4 => text("BUDGET_TURN_2"),
        5 => tool_use("b3", "update_goal", &json!({"status": "complete"})),
        _ => text("BUDGET_COMPLETE"),
    }));
    capture.configure_env(env.config_home());

    let timeout = env.timeout();
    let mut cli = env.spawn_with_env(
        &["--permission-mode", "workspace-write"],
        &[("SUDOCODE_INTERRUPT_QUEUE_MODE", "queue")],
    );
    common::expect_input_line_cleared(&cli, timeout, "ready");
    let before = common::turn_status_marker(&cli);
    cli.send("/goal --max-turns 2 Fix budget issue\r").unwrap();
    cli.expect("BUDGET_TURN_2").unwrap();
    common::expect_turn_complete_after(&cli, &before, timeout, "budget exhausted");
    cli.send("/goal\r").unwrap();
    cli.expect("Goal · budget_exhausted · 2 turns").unwrap();
    cli.expect("turns 2/2").unwrap();
    common::expect_input_line_cleared(&cli, timeout, "goal status");
    assert_eq!(capture.bodies().len(), 4);

    let before = common::turn_status_marker(&cli);
    cli.send("/goal resume --max-turns 4\r").unwrap();
    cli.expect("BUDGET_COMPLETE").unwrap();
    common::expect_turn_complete_after(&cli, &before, timeout, "budget complete");
    cli.send("/goal\r").unwrap();
    cli.expect("Goal · complete · 3 turns").unwrap();
    common::expect_input_line_cleared(&cli, timeout, "goal final status");
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
}

#[test]
fn goal_repeated_failures_nudge_then_stall() {
    let env = TestEnv::new_mock("goal-evidence-stall");
    let capture = CaptureServer::new(Box::new(|_req, n| {
        if n % 2 == 1 {
            tool_use(&format!("fail-{n}"), "bash", &json!({"command": "exit 1"}))
        } else {
            text(&format!("STALL_REPLY_{n}"))
        }
    }));
    capture.configure_env(env.config_home());

    let timeout = env.timeout();
    let mut cli = env.spawn_with_env(
        &["--permission-mode", "danger-full-access"],
        &[("SUDOCODE_INTERRUPT_QUEUE_MODE", "queue")],
    );
    common::expect_input_line_cleared(&cli, timeout, "ready");
    let before = common::turn_status_marker(&cli);
    cli.send("/goal Fix failing check\r").unwrap();
    cli.expect("STALL_REPLY_8").unwrap();
    cli.expect("Goal · stalled · Four turns with repeated failures")
        .unwrap();
    common::expect_turn_complete_after(&cli, &before, timeout, "goal stalled");
    cli.send("/goal\r").unwrap();
    cli.expect("Goal · stalled · 4 turns").unwrap();
    common::expect_input_line_cleared(&cli, timeout, "goal status");
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);

    let bodies = capture.bodies();
    assert_eq!(bodies.len(), 8);
    // Turn 3 (index 4) must carry the escalation warning reminder.
    let turn3 = bodies[4]["messages"].to_string();
    assert!(
        turn3.contains("Stall warning"),
        "expected stall warning on turn 3: {turn3}"
    );
}

#[test]
fn goal_repeated_environment_failure_blocks_immediately() {
    let env = TestEnv::new_mock("goal-env-block");
    let capture = CaptureServer::new(Box::new(|_req, n| {
        if n % 2 == 1 {
            tool_use(
                &format!("env-{n}"),
                "bash",
                &json!({"command": "scode_missing_env_tool_99999"}),
            )
        } else {
            text(&format!("ENV_REPLY_{n}"))
        }
    }));
    capture.configure_env(env.config_home());

    let timeout = env.timeout();
    let mut cli = env.spawn_with_env(
        &["--permission-mode", "danger-full-access"],
        &[("SUDOCODE_INTERRUPT_QUEUE_MODE", "queue")],
    );
    common::expect_input_line_cleared(&cli, timeout, "ready");
    let before = common::turn_status_marker(&cli);
    cli.send("/goal Run missing tool\r").unwrap();
    cli.expect("ENV_REPLY_4").unwrap();
    common::expect_turn_complete_after(&cli, &before, timeout, "goal blocked");
    cli.send("/goal\r").unwrap();
    cli.expect("Goal · blocked · 2 turns").unwrap();
    cli.expect("Repeated environment failure").unwrap();
    common::expect_input_line_cleared(&cli, timeout, "goal status");
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
    assert_eq!(capture.bodies().len(), 4);
}

/// Run a goal whose turns each make the calls that `calls` returns, and return
/// the notice that ends it with the saved ledger.
fn run_until_stopped(
    label: &str,
    args: &str,
    calls: impl Fn(usize) -> Vec<Value> + Send + Sync + 'static,
) -> (String, String) {
    let env = TestEnv::new_mock(label);
    let next = std::sync::Mutex::new((0_usize, Vec::<Value>::new()));
    let capture = CaptureServer::new(Box::new(move |_req, _n| {
        let (turn, queue) = &mut *next.lock().unwrap();
        if queue.is_empty() {
            *turn += 1;
            queue.extend(calls(*turn).into_iter().rev());
            queue.insert(0, text(&format!("TURN_{turn}_DONE")));
        }
        queue.pop().unwrap()
    }));
    capture.configure_env(env.config_home());
    let timeout = env.timeout();
    let mut cli = env.spawn_with_env(
        &["--permission-mode", "danger-full-access"],
        &[("SUDOCODE_INTERRUPT_QUEUE_MODE", "queue")],
    );
    common::expect_input_line_cleared(&cli, timeout, "ready");
    let before = common::turn_status_marker(&cli);
    cli.send(&format!("/goal {args} Investigate\r")).unwrap();
    cli.expect(r"Goal · (budget exhausted|stalled|blocked) · ")
        .unwrap_or_else(|error| panic!("{error:?}\n{}", cli.render(common::screen_contents)));
    common::expect_turn_complete_after(&cli, &before, timeout, "goal stopped");
    cli.send("/goal\r").unwrap();
    cli.expect(r"Goal · \w+ · \d+ turns").unwrap();
    common::expect_input_line_cleared(&cli, timeout, "goal status");
    let screen = cli.render(common::screen_contents);
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
    let ledger =
        std::fs::read_to_string(env.config_home().join("cache/run-stats/events.jsonl")).unwrap();
    (screen, ledger)
}

fn shell(id: &str, command: &str) -> Value {
    tool_use(id, "bash", &json!({"command": command}))
}

#[test]
fn different_failures_are_progress_through_the_search_not_a_stall() {
    let (screen, _) = run_until_stopped("goal-distinct-failures", "--max-turns 5", |turn| {
        vec![shell(
            &format!("call-{turn}"),
            &format!("echo attempt {turn}; exit 1"),
        )]
    });
    assert!(
        screen.contains("Goal · budget_exhausted · 5 turns"),
        "{screen}"
    );

    let (screen, _) = run_until_stopped("goal-distinct-missing", "--max-turns 3", |turn| {
        vec![shell(
            &format!("call-{turn}"),
            &format!("scode_missing_tool_{turn}"),
        )]
    });
    assert!(
        screen.contains("Goal · budget_exhausted · 3 turns"),
        "{screen}"
    );
}

#[test]
fn an_unrelated_success_does_not_hide_a_stall() {
    let (screen, ledger) = run_until_stopped("goal-masked-stall", "--max-turns 9", |turn| {
        vec![
            shell(&format!("fail-{turn}"), "exit 1"),
            shell(&format!("ok-{turn}"), "true"),
        ]
    });
    assert!(screen.contains("Goal · stalled · 4 turns"), "{screen}");

    let rows: Vec<Value> = ledger
        .lines()
        .map(|row| serde_json::from_str(row).unwrap())
        .collect();
    let goals: Vec<_> = rows
        .iter()
        .filter(|row| row["type"] == "goal_outcome")
        .collect();
    assert_eq!(goals.len(), 1, "one row for one goal: {ledger}");
    assert_eq!(goals[0]["status"], "stalled");
    assert_eq!(goals[0]["turns"], 4);
    assert!(goals[0]["cause"].is_string());
    assert!(rows.iter().all(|row| row["sid"].is_string()), "{ledger}");
}

#[test]
fn the_model_reason_stays_out_of_the_ledger() {
    let (screen, ledger) = run_until_stopped("goal-blocked-reason", "", |turn| {
        vec![tool_use(
            &format!("block-{turn}"),
            "update_goal",
            &json!({"status": "blocked", "reason": "PRIVATE_REASON_TEXT"}),
        )]
    });
    assert!(screen.contains("PRIVATE_REASON_TEXT"), "{screen}");
    assert!(!ledger.contains("PRIVATE_REASON_TEXT"), "{ledger}");
    assert_eq!(ledger.matches("goal_outcome").count(), 1, "{ledger}");
}

#[test]
fn resume_extends_a_spent_budget_by_its_first_step_or_as_asked() {
    let env = TestEnv::new_mock("goal-resume-steps");
    let capture = CaptureServer::new(Box::new(|_req, n| {
        if n % 2 == 1 {
            tool_use(&format!("get-{n}"), "get_goal", &json!({}))
        } else {
            text(&format!("STEP_REPLY_{n}"))
        }
    }));
    capture.configure_env(env.config_home());
    let timeout = env.timeout();
    let mut cli = env.spawn_with_env(
        &["--permission-mode", "workspace-write"],
        &[("SUDOCODE_INTERRUPT_QUEUE_MODE", "queue")],
    );
    common::expect_input_line_cleared(&cli, timeout, "ready");
    for (command, turns) in [
        ("/goal --max-turns 2 Keep going", 2),
        ("/goal resume", 4),
        ("/goal resume", 6),
        ("/goal resume --max-turns +3", 9),
        ("/goal resume --max-turns 10", 10),
    ] {
        let before = common::turn_status_marker(&cli);
        cli.send(&format!("{command}\r")).unwrap();
        cli.expect("Goal · budget exhausted · ").unwrap();
        common::expect_turn_complete_after(&cli, &before, timeout, command);
        cli.send("/goal\r").unwrap();
        cli.expect(&format!("turns {turns}/{turns}"))
            .unwrap_or_else(|error| {
                panic!(
                    "{command}: {error:?}\n{}",
                    cli.render(common::screen_contents)
                )
            });
        common::expect_input_line_cleared(&cli, timeout, "goal status");
    }
    // A limit that is already spent cannot start another turn.
    cli.send("/goal resume --max-turns 10\r").unwrap();
    cli.expect("already used|must exceed|at least").unwrap();
    common::expect_input_line_cleared(&cli, timeout, "spent limit");
    assert_eq!(capture.bodies().len(), 20);
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
}

#[test]
fn a_provider_that_repeats_call_ids_still_stalls() {
    let (screen, _) = run_until_stopped("goal-repeated-ids", "--max-turns 9", |turn| {
        vec![
            shell("gemini_call_0", "exit 1"),
            shell("gemini_call_0", &format!("echo {turn}")),
        ]
    });
    assert!(screen.contains("Goal · stalled · 4 turns"), "{screen}");
}

#[test]
fn only_new_findings_in_the_decision_ledger_are_progress() {
    let decide = |id: String, decisions: &Value| {
        tool_use(&id, "TodoWrite", &json!({ "decisions": decisions }))
    };
    let (screen, _) = run_until_stopped("goal-open-questions", "--max-turns 9", move |turn| {
        let question = json!({"add_unverified": [format!("Question {turn}")]});
        vec![
            shell(&format!("fail-{turn}"), "exit 1"),
            decide(format!("ask-{turn}"), &question),
        ]
    });
    assert!(screen.contains("Goal · stalled · 4 turns"), "{screen}");

    let (screen, _) = run_until_stopped("goal-findings", "--max-turns 5", move |turn| {
        let finding = json!({"add_confirmed": [format!("Fact {turn}")]});
        vec![
            shell(&format!("fail-{turn}"), "exit 1"),
            decide(format!("know-{turn}"), &finding),
        ]
    });
    assert!(
        screen.contains("Goal · budget_exhausted · 5 turns"),
        "{screen}"
    );

    let (screen, _) = run_until_stopped("goal-noop-clear-reset", "--max-turns 9", move |turn| {
        let patch = json!({
            "clear": turn > 1,
            "add_confirmed": ["Same fact"],
            "add_rejected": [{"hypothesis": "Same hypothesis", "evidence": "Same evidence"}]
        });
        vec![
            shell(&format!("fail-{turn}"), "exit 1"),
            decide(format!("reset-{turn}"), &patch),
        ]
    });
    assert!(
        screen.contains("Goal · stalled · 5 turns"),
        "clearing and re-adding identical ledger entries must not reset stall detection: {screen}"
    );
}

#[test]
fn token_and_time_limits_end_a_goal() {
    for (args, reason, cause) in [
        ("--max-tokens 1", "Token budget exhausted", "tokens"),
        ("--max-time 1ms", "Time budget exhausted", "time"),
    ] {
        let (screen, ledger) = run_until_stopped(&format!("goal-{cause}"), args, move |turn| {
            if cause == "time" {
                std::thread::sleep(std::time::Duration::from_millis(3));
            }
            vec![tool_use(&format!("get-{turn}"), "get_goal", &json!({}))]
        });
        assert!(
            screen.contains("Goal · budget_exhausted · 1 turns"),
            "{screen}"
        );
        assert!(screen.contains(reason), "{screen}");
        if cause == "time" {
            assert!(
                screen.contains("ms/1ms)") && !screen.contains("0s/0s"),
                "sub-second budget must format in ms: {screen}"
            );
        }
        assert!(
            ledger.contains(&format!(r#""cause":"{cause}""#)),
            "{ledger}"
        );
    }
}

#[test]
fn the_default_budget_applies_in_a_session_and_to_a_resumed_command() {
    let env = TestEnv::new_mock("goal-default-budget");
    let capture = CaptureServer::new(Box::new(|_req, n| match n {
        1 | 3 => tool_use(&format!("get-{n}"), "get_goal", &json!({})),
        _ => text(&format!("DEFAULT_REPLY_{n}")),
    }));
    capture.configure_env(env.config_home());
    let settings = env.config_home().join("settings.json");
    std::fs::write(
        &settings,
        json!({"goal": {"defaultBudget": {"maxTurns": 1, "maxTokens": 987_654}}}).to_string(),
    )
    .unwrap();
    let timeout = env.timeout();
    let mut cli = env.spawn_with_env(
        &["--permission-mode", "workspace-write"],
        &[("SUDOCODE_INTERRUPT_QUEUE_MODE", "queue")],
    );
    common::expect_input_line_cleared(&cli, timeout, "ready");
    // The command's own limit replaces only the same default.
    let before = common::turn_status_marker(&cli);
    cli.send("/goal --max-turns 2 Use the defaults\r").unwrap();
    cli.expect("Goal · budget exhausted").unwrap();
    common::expect_turn_complete_after(&cli, &before, timeout, "default budget");
    cli.send("/goal\r").unwrap();
    cli.expect("turns 2/2").unwrap();
    common::expect_input_line_cleared(&cli, timeout, "goal status");
    let screen = cli.render(common::screen_contents);
    assert!(screen.contains("987654"), "{screen}");
    cli.send("/goal clear\r").unwrap();
    cli.expect("No goal").unwrap();
    common::expect_input_line_cleared(&cli, timeout, "goal clear");
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);

    let mut resumed = env.spawn(&["--resume", "latest", "/goal Resumed objective"]);
    resumed.expect("turns 0/1").unwrap();
    assert_eq!(resumed.expect_eof().unwrap(), 0);

    std::fs::write(&settings, r#"{"goal": {"defaultBudget": 5}}"#).unwrap();
    let mut broken = env.spawn(&["--resume", "latest", "/goal"]);
    broken.expect("defaultBudget").unwrap();
    assert_ne!(broken.expect_eof().unwrap(), 0);
}

#[test]
fn create_goal_refuses_a_zero_limit() {
    let env = TestEnv::new_mock("goal-zero-budget");
    let capture = CaptureServer::new(Box::new(|_req, n| match n {
        1 => tool_use(
            "zero",
            "create_goal",
            &json!({"objective": "Never starts", "budget": {"max_turns": 0}}),
        ),
        _ => text("ZERO_REFUSED"),
    }));
    capture.configure_env(env.config_home());
    let timeout = env.timeout();
    let mut cli = env.spawn(&["--permission-mode", "workspace-write"]);
    common::expect_input_line_cleared(&cli, timeout, "ready");
    let before = common::turn_status_marker(&cli);
    cli.send("make a goal\r").unwrap();
    cli.expect("ZERO_REFUSED").unwrap();
    common::expect_turn_complete_after(&cli, &before, timeout, "zero refused");
    cli.send("/goal\r").unwrap();
    cli.expect("No goal").unwrap();
    common::expect_input_line_cleared(&cli, timeout, "no goal");
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
    let result = capture.bodies()[1]["messages"].to_string();
    assert!(
        result.contains("[failure_kind=invalid_input] A budget limit must be at least 1"),
        "{result}"
    );
}

/// A turn can both finish a todo and save a finding. Neither may count again.
#[test]
fn progress_of_one_turn_does_not_excuse_the_next() {
    let (screen, _) = run_until_stopped("goal-progress-once", "--max-turns 5", |turn| {
        let mut calls = vec![shell(&format!("env-{turn}"), "scode_missing_tool_once")];
        if turn == 1 {
            calls.push(tool_use(
                "both",
                "TodoWrite",
                &json!({
                    "todos": [{"content": "Look", "status": "completed", "activeForm": "Looking"}],
                    "decisions": {"add_confirmed": ["The tool is missing"]}
                }),
            ));
        }
        calls
    });
    assert!(screen.contains("Goal · blocked · 2 turns"), "{screen}");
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
    let cancel_before = common::turn_status_marker(&cli);
    cli.send("\x1b").unwrap();
    cli.expect("Cancelled")
        .unwrap_or_else(|e| panic!("{e:?}\n{}", cli.render(common::screen_contents)));
    common::expect_turn_complete_after(&cli, &cancel_before, timeout, "cancelled turn");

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
