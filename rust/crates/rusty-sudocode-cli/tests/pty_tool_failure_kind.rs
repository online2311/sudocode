//! End-to-end verification of `ToolFailureKind` across model wire payloads and ACP.
#[path = "support/acp_pty.rs"]
mod acp_pty;
#[path = "support/capture_server.rs"]
mod capture_server;
mod common;
#[path = "support/team.rs"]
mod team;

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
fn tool_failure_kinds_reach_model_wire_and_acp_meta() {
    let env = TestEnv::new_mock("tool-failure-kind");
    let capture = CaptureServer::new(Box::new(|_req, n| match n {
        // 1: exit 127 -> environment
        1 => tool_use(
            "call-env",
            "bash",
            &json!({"command": "scode_nonexistent_cmd_xyz_12345"}),
        ),
        2 => text("ENV_DONE"),
        // 3: exit 1 -> execution_failure
        3 => tool_use("call-exec", "bash", &json!({"command": "exit 1"})),
        4 => text("EXEC_DONE"),
        // 5: invalid input -> invalid_input
        5 => tool_use("call-bad", "read_file", &json!({})),
        6 => text("BAD_DONE"),
        // 7: denied by a permission rule -> policy_denied
        7 => tool_use(
            "call-deny",
            "write_file",
            &json!({"path": "forbidden.txt", "content": "nope"}),
        ),
        _ => text("DENY_DONE"),
    }));
    capture.configure_env(env.config_home());
    std::fs::write(
        env.config_home().join("settings.json"),
        json!({"permissions": {"deny": ["write_file"]}}).to_string(),
    )
    .unwrap();

    let mut host = acp_pty::Host::with_options(
        &env,
        true,
        &[(
            "SCODE_LOG_PATH",
            env.workspace_root().join("acp.log").to_str().unwrap(),
        )],
    );
    let mut updates: Vec<Value> = Vec::new();
    for prompt in ["step1", "step2", "step3", "step4"] {
        let resp = host.request(
            "session/prompt",
            &json!({"sessionId": host.session, "prompt": [{"type": "text", "text": prompt}]}),
        );
        assert_eq!(resp["stopReason"], "end_turn", "{resp}");
        for line in host.last_read.lines() {
            if let Ok(value) = serde_json::from_str::<Value>(line.trim()) {
                if value["method"] == "session/update" {
                    updates.push(value);
                }
            }
        }
    }
    let find_kind = |call_id: &str| -> Option<Value> {
        updates.iter().find_map(|n| {
            let u = &n["params"]["update"];
            (u["sessionUpdate"] == "tool_call_update" && u["toolCallId"] == call_id)
                .then(|| u["_meta"]["sudocode"]["failureKind"].clone())
                .filter(|v| !v.is_null())
        })
    };
    assert_eq!(
        find_kind("call-env"),
        Some(json!("environment")),
        "{updates:?}"
    );
    assert_eq!(
        find_kind("call-exec"),
        Some(json!("execution_failure")),
        "{updates:?}"
    );
    assert_eq!(
        find_kind("call-bad"),
        Some(json!("invalid_input")),
        "{updates:?}"
    );
    assert_eq!(
        find_kind("call-deny"),
        Some(json!("policy_denied")),
        "{updates:?}"
    );
    host.close();

    // Verify wire payloads sent to the model.
    let bodies = capture.bodies();
    let req2 = bodies[1]["messages"].to_string();
    assert!(
        req2.contains("\"failure_kind\":\"environment\"")
            || req2.contains("\\\"failure_kind\\\": \\\"environment\\\""),
        "{req2}"
    );
    let req4 = bodies[3]["messages"].to_string();
    assert!(req4.contains("execution_failure"), "{req4}");
    let req6 = bodies[5]["messages"].to_string();
    assert!(req6.contains("[failure_kind=invalid_input]"), "{req6}");
}

#[test]
fn a_read_only_session_denies_a_write() {
    let env = TestEnv::new_mock("tool-failure-policy-denied");
    let capture = CaptureServer::new(Box::new(|_req, n| match n {
        1 => tool_use(
            "call-deny",
            "write_file",
            &json!({"path": "blocked.txt", "content": "x"}),
        ),
        _ => text("DENIED_DONE"),
    }));
    capture.configure_env(env.config_home());
    let timeout = env.timeout();
    let mut cli = env.spawn(&["--permission-mode", "read-only"]);
    common::expect_input_line_cleared(&cli, timeout, "ready");
    let before = common::turn_status_marker(&cli);
    cli.send("try write\r").unwrap();
    cli.expect("DENIED_DONE").unwrap();
    common::expect_turn_complete_after(&cli, &before, timeout, "try write");
    let screen = cli.render(common::screen_contents);
    assert!(screen.contains("[denied]"), "{screen}");
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
    let bodies = capture.bodies();
    let message = bodies[1]["messages"].to_string();
    assert!(
        message.contains("[failure_kind=policy_denied]"),
        "{message}"
    );
}

#[test]
fn acp_reports_why_a_goal_stopped() {
    let env = TestEnv::new_mock("acp-goal-stopped");
    let capture = CaptureServer::new(Box::new(|_req, n| match n {
        1 => tool_use(
            "start-goal",
            "create_goal",
            &json!({"objective": "One turn only", "budget": {"max_turns": 1}}),
        ),
        _ => text("GOAL_TURN_DONE"),
    }));
    capture.configure_env(env.config_home());
    let mut host = acp_pty::Host::with_options(&env, true, &[]);
    let response = host.request(
        "session/prompt",
        &json!({"sessionId": host.session, "prompt": [{"type": "text", "text": "start"}]}),
    );
    assert_eq!(response["stopReason"], "end_turn", "{response}");
    let goal = host
        .last_read
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line.trim()).ok())
        .map(|message| message["params"]["update"].clone())
        .find(|update| update["sessionUpdate"] == "session_info_update")
        .unwrap_or_default()["_meta"]["sudocode"]["goal"]
        .clone();
    assert_eq!(goal["status"], "budget_exhausted", "{}", host.last_read);
    assert_eq!(goal["usage"]["turns"], 1, "{goal}");
    assert!(goal["reason"].is_string(), "{goal}");
    host.close();
}

/// Make each call in its own turn. Returns the screen and the kinds that the
/// local record holds for them.
fn failure_kinds(env: &TestEnv, calls: Vec<Value>, vars: &[(&str, &str)]) -> (String, Vec<Value>) {
    let turns = calls.len();
    let capture = CaptureServer::new(Box::new(move |_req, n| {
        if n % 2 == 1 {
            calls[n / 2].clone()
        } else {
            text(&format!("TURN_{}_DONE", n / 2))
        }
    }));
    capture.configure_env(env.config_home());
    let timeout = env.timeout();
    let mut cli = env.spawn_with_env(&["--permission-mode", "danger-full-access"], vars);
    common::expect_input_line_cleared(&cli, timeout, "ready");
    for turn in 1..=turns {
        let before = common::turn_status_marker(&cli);
        cli.send("next\r").unwrap();
        cli.expect(&format!("TURN_{turn}_DONE"))
            .unwrap_or_else(|error| panic!("{error:?}\n{}", cli.render(common::screen_contents)));
        common::expect_turn_complete_after(&cli, &before, timeout, "failure kind turn");
    }
    let screen = cli.render(common::screen_contents);
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
    let ledger =
        std::fs::read_to_string(env.config_home().join("cache/run-stats/events.jsonl")).unwrap();
    let kinds = ledger
        .lines()
        .map(|row| serde_json::from_str::<Value>(row).unwrap()["failure_kind"].clone())
        .collect();
    (screen, kinds)
}

#[test]
fn a_timed_out_command_is_an_environment_failure() {
    let env = TestEnv::new_mock("tool-timeout-kind");
    let slow = json!({"command": "sleep 30", "timeout": 300});
    let (screen, kinds) = failure_kinds(&env, vec![tool_use("slow", "bash", &slow)], &[]);
    assert_eq!(kinds, ["environment"]);
    assert!(screen.contains("[env]"), "{screen}");
}

#[test]
#[cfg(unix)]
fn a_crash_is_the_program_and_a_kill_is_the_environment() {
    let env = TestEnv::new_mock("tool-signal-kind");
    // PID 1 inside Linux's `unshare --pid` sandbox ignores signals sent to `$$`.
    let signal = |name: &str| {
        let command = format!("kill -{name} $$");
        tool_use(
            name,
            "bash",
            &json!({"command": command, "dangerouslyDisableSandbox": true}),
        )
    };
    let calls = vec![signal("SEGV"), signal("KILL")];
    let (_, kinds) = failure_kinds(&env, calls, &[]);
    assert_eq!(kinds, ["execution_failure", "environment"]);
}

#[test]
fn a_lost_or_silent_mcp_server_is_an_environment_failure() {
    const SERVER: &str = r#"
import json, sys, time
for line in sys.stdin:
    request = json.loads(line)
    method = request.get("method")
    if "id" not in request:
        continue
    if method == "initialize":
        result = {"protocolVersion": request["params"]["protocolVersion"],
                  "capabilities": {"tools": {}}, "serverInfo": {"name": "t", "version": "1"}}
    elif method == "tools/list":
        result = {"tools": [{"name": "ask", "description": "ask", "inputSchema": {"type": "object"}}]}
    elif sys.argv[1] == "lost":
        sys.exit(1)
    else:
        time.sleep(60)
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)
"#;
    let env = TestEnv::new_mock("mcp-failure-kind");
    let script = env.workspace_root().join("server.py");
    std::fs::write(&script, SERVER).unwrap();
    let server = |mode: &str| {
        json!({
            "command": common::resolve_python(), "args": [script, mode], "toolCallTimeoutMs": 1500,
        })
    };
    std::fs::write(
        env.config_home().join("settings.json"),
        json!({"mcpServers": {"lost": server("lost"), "silent": server("silent")}}).to_string(),
    )
    .unwrap();
    let calls = ["lost", "silent"]
        .map(|name| tool_use(name, &format!("mcp__{name}__ask"), &json!({})))
        .to_vec();
    let (screen, kinds) = failure_kinds(&env, calls, &[("SUDOCODE_ENABLE_MCP", "1")]);
    assert_eq!(kinds, ["environment", "environment"], "{screen}");
    assert!(screen.contains("[env]"), "{screen}");
}

#[test]
fn a_shared_session_keeps_failure_kinds_after_resume() {
    let env = TestEnv::new_mock("shared-failure-kind");
    std::fs::write(
        env.config_home().join("settings.json"),
        json!({"experimental": {"sharedSessionHistory": true}}).to_string(),
    )
    .unwrap();
    let capture = CaptureServer::new(Box::new(|_req, n| match n {
        1 => tool_use("bad", "read_file", &json!({})),
        2 => text("FIRST_DONE"),
        _ => text("RESUMED_DONE"),
    }));
    capture.configure_env(env.config_home());
    for (args, reply) in [
        (&["--permission-mode", "read-only"][..], "FIRST_DONE"),
        (
            &["--permission-mode", "read-only", "--resume"],
            "RESUMED_DONE",
        ),
    ] {
        let mut cli = env.spawn(args);
        // A resumed screen shows old prompts before it takes input.
        let wait = std::time::Duration::from_secs(30);
        common::expect_input_line_cleared(&cli, wait, "ready");
        let before = common::turn_status_marker(&cli);
        cli.send("go on\r").unwrap();
        cli.expect(reply)
            .unwrap_or_else(|error| panic!("{error:?}\n{}", cli.render(common::screen_contents)));
        common::expect_turn_complete_after(&cli, &before, wait, reply);
        cli.send("/exit\r").unwrap();
        assert_eq!(cli.expect_eof().unwrap(), 0);
    }
    let bodies = capture.bodies();
    let result = |body: &Value| {
        let messages = body["messages"].as_array().unwrap();
        let blocks = messages.iter().filter_map(|m| m["content"].as_array());
        blocks
            .flatten()
            .find(|block| block["type"] == "tool_result")
            .map(|block| block["content"].to_string())
            .unwrap()
    };
    let before = result(&bodies[1]);
    assert!(before.contains("[failure_kind=invalid_input]"), "{before}");
    assert_eq!(before, result(&bodies[2]));
}

#[test]
fn coordinator_direct_tool_denial_records_policy_denied_in_run_stats() {
    let env = TestEnv::new_mock("coordinator-policy-denied-kind");
    let mut active = team::Team::start(env, "swarm", "PARITY_SCENARIO:single_turn_text start");
    let direct_write = active.env.tool_batch_prompt(&json!([
        {
            "id": "coord-write",
            "name": "write_file",
            "input": {"path": "forbidden_by_coordinator.txt", "content": "nope"}
        }
    ]));
    active.turn(&direct_write);
    let bodies = active.env.captured_message_bodies().join("\n");
    let test_env = active.env;
    team::exit(active.cli);

    assert!(
        bodies.contains("[failure_kind=policy_denied] Coordinator cannot use write_file"),
        "{bodies}"
    );

    let mut stats = test_env.spawn(&["run", "stats", "--json"]);
    stats.resize(120, 240).unwrap();
    stats.expect("\"schema_version\": 1").unwrap();
    assert_eq!(stats.expect_eof().unwrap(), 0);
    let screen = stats.render(common::screen_contents);
    let start = screen.find('{').expect("json start");
    let end = screen.rfind('}').expect("json end");
    let report: Value = serde_json::from_str(&screen[start..=end]).unwrap();
    assert_eq!(
        report["tool_failures"]["by_kind"]["policy_denied"], 1,
        "{report}"
    );
    assert!(
        report["tool_failures"]["by_kind"]["execution_failure"].is_null(),
        "{report}"
    );
}

#[test]
fn hooked_shell_failure_keeps_exit_code_and_capital_bash_post_hook_preserves_json() {
    const HOOK: &str = r#"
import json, os, sys
inp = json.loads(os.environ.get("HOOK_TOOL_INPUT", "{}"))
cmd = inp.get("command", "")
if "exit 7" in cmd:
    print("post-hook saw failing command")
    sys.exit(0)
if "CAPITAL_BASH_OK" in cmd:
    print("blocked by post hook")
    sys.exit(2)
"#;
    let env = TestEnv::new_mock("hooked-shell-failure-kind");
    let hook_script = env.workspace_root().join("post_hook.py");
    std::fs::write(&hook_script, HOOK).unwrap();
    let hook_cmd = format!("{} post_hook.py", common::resolve_python());
    std::fs::write(
        env.config_home().join("settings.json"),
        json!({"hooks": {"PostToolUse": [hook_cmd]}}).to_string(),
    )
    .unwrap();

    let capture = CaptureServer::new(Box::new(|_req, n| match n {
        1 => tool_use("fail-7", "bash", &json!({"command": "exit 7"})),
        2 => text("HOOK_EXIT_7_DONE"),
        3 => tool_use(
            "cap-bash",
            "Bash",
            &json!({"command": "echo CAPITAL_BASH_OK"}),
        ),
        _ => text("CAPITAL_BASH_DONE"),
    }));
    capture.configure_env(env.config_home());

    let timeout = env.timeout();
    let mut cli = env.spawn(&["--permission-mode", "danger-full-access"]);
    common::expect_input_line_cleared(&cli, timeout, "ready");
    for (prompt, expected) in [
        ("run exit 7", "HOOK_EXIT_7_DONE"),
        ("run capital Bash", "CAPITAL_BASH_DONE"),
    ] {
        let before = common::turn_status_marker(&cli);
        cli.send(&format!("{prompt}\r")).unwrap();
        cli.expect(expected)
            .unwrap_or_else(|error| panic!("{error:?}\n{}", cli.render(common::screen_contents)));
        common::expect_turn_complete_after(&cli, &before, timeout, expected);
    }
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);

    let ledger_raw =
        std::fs::read_to_string(env.config_home().join("cache/run-stats/events.jsonl")).unwrap();
    let entries: Vec<Value> = ledger_raw
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(entries.len(), 2, "{entries:?}");
    assert_eq!(
        entries[0]["failure_kind"], "execution_failure",
        "{entries:?}"
    );
    assert_eq!(
        entries[0]["exit_code"], 7,
        "hook feedback must not drop non-zero shell exit_code: {entries:?}"
    );
    assert_eq!(entries[1]["tool"], "bash", "{entries:?}");
    assert_eq!(entries[1]["failure_kind"], "policy_denied", "{entries:?}");
    assert_eq!(entries[1]["exit_code"], 0, "{entries:?}");

    let bodies = capture.bodies();
    let cap_result = bodies[3]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["content"].as_array())
        .flatten()
        .find(|block| block["type"] == "tool_result" && block["tool_use_id"] == "cap-bash")
        .expect("cap-bash tool_result");
    assert_eq!(cap_result["is_error"], true, "{cap_result}");
    let content = cap_result["content"]
        .as_str()
        .or_else(|| cap_result["content"][0]["text"].as_str())
        .unwrap_or_else(|| panic!("expected tool_result text: {cap_result}"));
    assert!(
        content.trim_start().starts_with('{') && !content.contains("[failure_kind="),
        "capital Bash JSON result must not get [failure_kind=...] prepended: {content}"
    );
    assert!(content.contains("blocked by post hook"), "{content}");
}

fn configure_broken_mcp_resource_server(env: &TestEnv) {
    const SERVER: &str = r#"
import json, sys
for line in sys.stdin:
    request = json.loads(line)
    method = request.get("method")
    if "id" not in request:
        continue
    if method == "initialize":
        result = {"protocolVersion": request["params"]["protocolVersion"],
                  "capabilities": {"tools": {}, "resources": {}},
                  "serverInfo": {"name": "t", "version": "1"}}
    elif method == "tools/list":
        result = {"tools": []}
    else:
        sys.exit(1)
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)
"#;
    let script = env.workspace_root().join("mcp_res.py");
    std::fs::write(&script, SERVER).unwrap();
    let cfg = json!({
        "mcpServers": {
            "broken": {"command": common::resolve_python(), "args": [script], "toolCallTimeoutMs": 1500}
        }
    });
    std::fs::write(env.config_home().join("settings.json"), cfg.to_string()).unwrap();
}

#[test]
fn interview_and_mcp_failures_classify_accurately_in_live_cli() {
    let env = TestEnv::new_mock("interview-and-mcp-failure-kinds");
    configure_broken_mcp_resource_server(&env);
    let capture = CaptureServer::new(Box::new(|_req, n| match n {
        1 => tool_use(
            "mcp-env",
            "ListMcpResourcesTool",
            &json!({"server": "broken"}),
        ),
        2 => tool_use("mcp-bad", "ReadMcpResourceTool", &json!({})),
        3 => text("MCP_KINDS_DONE"),
        4 => tool_use("grill-bad-q", "AskUserQuestion", &json!({})),
        5 => tool_use("grill-no-sum", runtime::interview::FINISH, &json!({})),
        6 => text("GRILL_FIRST_DONE"),
        7 => tool_use(
            "grill-bad-next",
            runtime::interview::FINISH,
            &json!({"summary": "agreed", "next": "bogus"}),
        ),
        _ => text("GRILL_SECOND_DONE"),
    }));
    capture.configure_env(env.config_home());

    let timeout = env.timeout();
    let mut cli = env.spawn_with_env(
        &["--permission-mode", "danger-full-access"],
        &[
            ("SUDOCODE_ENABLE_MCP", "1"),
            ("SUDOCODE_EXPERIMENT_GRILL_ME", "1"),
        ],
    );
    common::expect_input_line_cleared(&cli, timeout, "ready");

    for (prompt, marker) in [
        ("check mcp", "MCP_KINDS_DONE"),
        ("/grill-me plan sync", "GRILL_FIRST_DONE"),
        ("/grill-me plan sync next", "GRILL_SECOND_DONE"),
    ] {
        let before = common::turn_status_marker(&cli);
        cli.send(&format!("{prompt}\r")).unwrap();
        if prompt == "check mcp" {
            cli.expect("[env]").unwrap();
        }
        cli.expect(marker)
            .unwrap_or_else(|e| panic!("{marker}: {e:?}\n{}", cli.render(common::screen_contents)));
        common::expect_turn_complete_after(&cli, &before, timeout, marker);
    }

    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);

    let bodies = capture.bodies();
    let wire_payloads = bodies
        .iter()
        .map(|b| b["messages"].to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        wire_payloads.contains("[failure_kind=environment]"),
        "{wire_payloads}"
    );
    assert!(
        wire_payloads.contains("[failure_kind=invalid_input]"),
        "{wire_payloads}"
    );

    // Verify via the real `scode run stats --json` CLI output (no in-process unit calls).
    let mut stats_cli = env.spawn(&["run", "stats", "--json"]);
    stats_cli.expect("\"invalid_input\"").unwrap();
    assert_eq!(stats_cli.expect_eof().unwrap(), 0);

    let ledger =
        std::fs::read_to_string(env.config_home().join("cache/run-stats/events.jsonl")).unwrap();
    let kinds: Vec<Value> = ledger
        .lines()
        .map(|row| serde_json::from_str::<Value>(row).unwrap()["failure_kind"].clone())
        .collect();
    assert_eq!(
        kinds,
        [
            "environment",
            "invalid_input",
            "invalid_input",
            "invalid_input",
            "invalid_input",
        ],
        "{ledger}"
    );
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
fn subagent_tool_failure_emits_acp_failure_kind_and_subagent_meta() {
    let env = TestEnv::new_mock("acp-subagent-failure-kind");
    let parent_step = std::sync::atomic::AtomicUsize::new(0);
    let child_step = std::sync::atomic::AtomicUsize::new(0);
    let capture = CaptureServer::new(Box::new(move |req, _| {
        let is_parent = req["tools"].to_string().contains("\"agent_spawn\"");
        if is_parent {
            match parent_step.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                0 => tool_use(
                    "spawn-child",
                    "agent_spawn",
                    &json!({
                        "description": "failing child tool",
                        "prompt": "Try reading without a path",
                        "run_in_background": false
                    }),
                ),
                _ => text("PARENT_DONE"),
            }
        } else {
            match child_step.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                0 => tool_use("child-bad", "read_file", &json!({})),
                _ => text("CHILD_DONE"),
            }
        }
    }));
    capture.configure_env(env.config_home());

    let mut host = acp_pty::Host::with_client_capabilities(
        &env,
        true,
        &[],
        &json!({"_meta": {"sudocode": {"subagentEvents": {"version": 1}}}}),
    );
    let resp = host.request(
        "session/prompt",
        &json!({"sessionId": host.session, "prompt": [{"type": "text", "text": "spawn child"}]}),
    );
    assert_eq!(resp["stopReason"], "end_turn", "{resp}");
    let updates: Vec<Value> = host
        .last_read
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line.trim()).ok())
        .filter(|value| value["method"] == "session/update")
        .map(|value| value["params"]["update"].clone())
        .collect();
    let child_fail = updates
        .iter()
        .find(|u| {
            u["sessionUpdate"] == "tool_call_update"
                && u["toolCallId"]
                    .as_str()
                    .is_some_and(|id| id.ends_with(":child-bad"))
                && u["status"] == "failed"
        })
        .unwrap_or_else(|| panic!("missing failed child tool_call_update: {updates:?}"));
    assert_eq!(
        child_fail["_meta"]["sudocode"]["failureKind"], "invalid_input",
        "{child_fail}"
    );
    let subagent = &child_fail["_meta"]["sudocode"]["subagent"];
    assert_eq!(subagent["parentToolCallId"], "spawn-child", "{child_fail}");
    let agent_id = subagent["agentId"]
        .as_str()
        .unwrap_or_else(|| panic!("missing agentId: {child_fail}"));
    assert_eq!(
        child_fail["toolCallId"],
        json!(format!("{agent_id}:child-bad")),
        "{child_fail}"
    );
    assert!(subagent["seq"].is_u64(), "{child_fail}");
    host.close();
}

fn wait_for_goal_status(host: &mut acp_pty::Host, expected_status: &str) -> Value {
    let parse_goal = |chunk: &str| -> Option<Value> {
        chunk
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line.trim()).ok())
            .filter(|msg| msg["method"] == "session/update")
            .map(|msg| msg["params"]["update"].clone())
            .filter(|u| u["sessionUpdate"] == "session_info_update")
            .map(|u| u["_meta"]["sudocode"]["goal"].clone())
            .find(|g| g["status"] == expected_status)
    };
    let initial = host.last_read.clone();
    if let Some(goal) = parse_goal(&initial) {
        return goal;
    }
    for _ in 0..24 {
        let line = host.expect_line("session_info_update").unwrap_or_else(|e| {
            panic!("timed out waiting for goal status {expected_status}: {e:?}")
        });
        if let Some(goal) = parse_goal(&line) {
            return goal;
        }
    }
    panic!("did not observe goal status {expected_status}");
}

#[test]
fn acp_reports_blocked_and_stalled_goal_stops() {
    // 1. `blocked` via engine judge() RepeatedEnvironmentFailure.
    {
        let env = TestEnv::new_mock("acp-goal-blocked");
        let capture = CaptureServer::new(Box::new(|_req, n| match n {
            1 => tool_use(
                "start-blocked",
                "create_goal",
                &json!({"objective": "Env check"}),
            ),
            2 => tool_use(
                "env-fail-1",
                "bash",
                &json!({"command": "scode_missing_env_cmd_acp_1"}),
            ),
            3 => text("ENV_T1"),
            4 => tool_use(
                "env-fail-2",
                "bash",
                &json!({"command": "scode_missing_env_cmd_acp_1"}),
            ),
            _ => text("ENV_T2"),
        }));
        capture.configure_env(env.config_home());
        let mut host = acp_pty::Host::with_options(&env, true, &[]);
        let resp = host.request(
            "session/prompt",
            &json!({"sessionId": host.session, "prompt": [{"type": "text", "text": "start"}]}),
        );
        assert_eq!(resp["stopReason"], "end_turn", "{resp}");
        let resp = host.request(
            "session/prompt",
            &json!({"sessionId": host.session, "prompt": [{"type": "text", "text": "retry"}]}),
        );
        assert_eq!(resp["stopReason"], "end_turn", "{resp}");
        let goal = wait_for_goal_status(&mut host, "blocked");
        assert!(
            goal["reason"]
                .as_str()
                .is_some_and(|r| r.contains("Repeated environment failure")),
            "{goal}"
        );
        host.close();
    }

    // 2. `stalled` via engine judge() RepeatedFailure (4 ACP prompt turns with the
    // same failing tool call and no progress; ACP sets `state.native = false`).
    {
        let env = TestEnv::new_mock("acp-goal-stalled");
        let capture = CaptureServer::new(Box::new(|_req, n| match n {
            1 => tool_use(
                "start-stalled",
                "create_goal",
                &json!({"objective": "Repeated failure stall"}),
            ),
            2 => tool_use("fail-1", "read_file", &json!({})),
            3 => text("FAIL_T1"),
            4 => tool_use("fail-2", "read_file", &json!({})),
            5 => text("FAIL_T2"),
            6 => tool_use("fail-3", "read_file", &json!({})),
            7 => text("FAIL_T3"),
            8 => tool_use("fail-4", "read_file", &json!({})),
            _ => text("FAIL_T4"),
        }));
        capture.configure_env(env.config_home());
        let mut host = acp_pty::Host::with_options(&env, true, &[]);
        for turn in 1..=4 {
            let resp = host.request(
                "session/prompt",
                &json!({
                    "sessionId": host.session,
                    "prompt": [{"type": "text", "text": format!("turn {turn}")}]
                }),
            );
            assert_eq!(resp["stopReason"], "end_turn", "{resp}");
        }
        let goal = wait_for_goal_status(&mut host, "stalled");
        assert!(
            goal["reason"].as_str().is_some_and(|r| {
                r.contains("Four turns with repeated failures and no observable progress")
            }),
            "{goal}"
        );
        host.close();
    }
}
