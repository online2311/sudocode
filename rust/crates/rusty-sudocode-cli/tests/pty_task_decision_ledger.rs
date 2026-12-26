//! Verify the task decision ledger persists across `TodoWrite` updates, /compact, and --resume
//! without mutating the cached system prompt.
#[path = "support/capture_server.rs"]
mod capture_server;
mod common;

use capture_server::CaptureServer;
use common::TestEnv;
use runtime::{ContentBlock, ConversationMessage, Session};
use serde_json::{json, Value};
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(30);

fn tool_use(id: &str, name: &str, input: &Value) -> Value {
    json!({"type": "tool_use", "id": id, "name": name, "input": input})
}

fn text(s: &str) -> Value {
    json!({"type": "text", "text": s})
}

fn send_turn(cli: &mut pty_expect::PtySession, prompt: &str, expected: &str) {
    let before = common::turn_status_marker(cli);
    cli.send(&format!("{prompt}\r")).unwrap();
    cli.expect(expected)
        .unwrap_or_else(|e| panic!("{prompt}: {e:?}\n{}", cli.render(common::screen_contents)));
    common::expect_turn_complete_after(cli, &before, WAIT, prompt);
}

fn seed_session(env: &TestEnv, name: &str) -> std::path::PathBuf {
    let mut session = Session::new().with_workspace_root(env.workspace_root());
    for index in 0..16 {
        session
            .push_user_text(format!(
                "Decision {index}: {}",
                "preserve project requirements ".repeat(150)
            ))
            .unwrap();
        session
            .push_message(ConversationMessage::assistant(vec![ContentBlock::Text {
                text: format!("Recorded decision {index}."),
            }]))
            .unwrap();
    }
    let path = env.workspace_root().join(format!("{name}.jsonl"));
    session.save_to_path(&path).unwrap();
    path
}

fn decision_ledger_capture() -> CaptureServer {
    let oversized = "x".repeat(600);
    CaptureServer::new(Box::new(move |req, n| {
        if req.to_string().contains("Create a concise checkpoint") {
            return text("Checkpoint summary: investigating login case sensitivity.");
        }
        match n {
            1 => tool_use(
                "dec-1",
                "TodoWrite",
                &json!({
                    "decisions": {
                        "add_confirmed": ["DB connection pool is healthy"],
                        "add_rejected": [{
                            "hypothesis": "Whitespace causes login failure",
                            "evidence": "Trimmed and untrimmed inputs both failed"
                        }],
                        "add_unverified": ["SSO callback after patch"]
                    }
                }),
            ),
            2 => text("RECORDED_DECISION"),
            3 => tool_use(
                "todo-only",
                "TodoWrite",
                &json!({
                    "todos": [{"content": "Check auth normalizer", "status": "in_progress", "activeForm": "Checking auth normalizer"}]
                }),
            ),
            4 => text("TODOS_UPDATED"),
            5 => tool_use(
                "dec-big",
                "TodoWrite",
                &json!({
                    "decisions": {
                        "add_confirmed": [oversized.clone()]
                    }
                }),
            ),
            6 => text("BIG_REJECTED"),
            7 => tool_use(
                "dec-many",
                "TodoWrite",
                &json!({"decisions": {"add_confirmed":
                    (0..16).map(|i| format!("Extra fact {i}")).collect::<Vec<_>>()}}),
            ),
            8 => text("MANY_REJECTED"),
            _ => text("AFTER_RESUME"),
        }
    }))
}

#[test]
fn decision_ledger_survives_todo_replace_compact_and_resume() {
    let env = TestEnv::new_mock("decision-ledger");
    let path = seed_session(&env, "ledger-seed");
    let capture = decision_ledger_capture();
    capture.configure_env(env.config_home());

    let mut cli = env.spawn(&[
        "--resume",
        path.to_str().unwrap(),
        "--permission-mode",
        "workspace-write",
    ]);
    common::expect_input_line_cleared(&cli, WAIT, "seeded session ready");
    send_turn(&mut cli, "record findings", "RECORDED_DECISION");
    send_turn(&mut cli, "update todos", "TODOS_UPDATED");
    send_turn(&mut cli, "try big decision", "BIG_REJECTED");
    send_turn(&mut cli, "try many decisions", "MANY_REJECTED");
    cli.send("/compact\r").unwrap();
    common::expect_screen(
        &cli,
        |s| s.contains("Result           compacted"),
        WAIT,
        "compact finished",
    );
    common::expect_input_line_cleared(&cli, WAIT, "compact cleared");
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);

    let mut resumed = env.spawn(&[
        "--resume",
        path.to_str().unwrap(),
        "--permission-mode",
        "workspace-write",
    ]);
    common::expect_input_line_cleared(&resumed, WAIT, "resumed ready");
    send_turn(&mut resumed, "continue after resume", "AFTER_RESUME");
    resumed.send("/exit\r").unwrap();
    assert_eq!(resumed.expect_eof().unwrap(), 0);

    let bodies = capture.bodies();
    assert!(
        bodies.len() >= 8,
        "expected >= 8 requests, got {}",
        bodies.len()
    );
    // System prompt prefix remains byte-identical across the entire session & resume.
    assert_eq!(bodies[0]["system"], bodies[bodies.len() - 1]["system"]);

    // Oversized decision was rejected with invalid_input.
    let big_err = bodies[5]["messages"].to_string();
    assert!(
        big_err.contains("[failure_kind=invalid_input]") && big_err.contains("512 bytes"),
        "{big_err}"
    );

    // One fact is saved, so sixteen more pass the limit and none is kept.
    let many_err = bodies[7]["messages"].to_string();
    assert!(
        many_err.contains("[failure_kind=invalid_input] Decision confirmed list limit reached"),
        "{many_err}"
    );

    // After /compact + --resume, the decision ledger survived compaction and is present.
    let resumed_msgs = bodies.last().unwrap()["messages"].to_string();
    assert!(
        resumed_msgs.contains("Your decision ledger survived the compaction above"),
        "compaction continuity marker missing after resume: {resumed_msgs}"
    );
    assert!(
        resumed_msgs.contains("Whitespace causes login failure"),
        "rejected hypothesis missing after resume: {resumed_msgs}"
    );
    assert!(
        resumed_msgs.contains("Trimmed and untrimmed inputs both failed"),
        "evidence missing after resume: {resumed_msgs}"
    );
    assert!(!resumed_msgs.contains("- Extra fact"), "{resumed_msgs}");
    assert!(
        resumed_msgs.contains("DB connection pool is healthy"),
        "confirmed fact missing after resume: {resumed_msgs}"
    );
}

#[test]
fn an_unchanged_ledger_is_sent_once_and_a_first_goal_keeps_it() {
    let env = TestEnv::new_mock("decision-ledger-once");
    let capture = CaptureServer::new(Box::new(|_req, n| match n {
        1 => tool_use(
            "found",
            "TodoWrite",
            &json!({"decisions": {"add_confirmed": ["The cache is cold"]}}),
        ),
        2..=5 => text(&format!("REPLY_{n}")),
        6 => tool_use("done", "update_goal", &json!({"status": "complete"})),
        _ => text("GOAL_DONE"),
    }));
    capture.configure_env(env.config_home());
    let mut cli = env.spawn(&["--permission-mode", "workspace-write"]);
    common::expect_input_line_cleared(&cli, WAIT, "ready");
    for n in 2..=5 {
        send_turn(&mut cli, "go on", &format!("REPLY_{n}"));
    }
    let shown = |body: &Value| {
        let messages = body["messages"].to_string();
        messages.matches("Decision ledger (revision 1)").count()
    };
    let bodies = capture.bodies();
    assert_eq!(shown(&bodies[1]), 0, "the model just wrote it");
    assert_eq!(shown(&bodies[2]), 1);
    assert_eq!(shown(&bodies[4]), 1, "nothing changed since");

    send_turn(&mut cli, "/goal Warm the cache", "GOAL_DONE");
    cli.send("/goal\r").unwrap();
    cli.expect("- The cache is cold").unwrap();
    common::expect_input_line_cleared(&cli, WAIT, "goal status");
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
}

#[test]
fn clear_empties_the_ledger_without_a_goal() {
    let env = TestEnv::new_mock("decision-ledger-clear");
    let capture = CaptureServer::new(Box::new(|_req, n| match n {
        1 => tool_use(
            "found",
            "TodoWrite",
            &json!({"decisions": {"add_confirmed": ["The cache is cold"]}}),
        ),
        2 => text("SAVED"),
        _ => text("AFTER_CLEAR"),
    }));
    capture.configure_env(env.config_home());
    let mut cli = env.spawn(&["--permission-mode", "workspace-write"]);
    common::expect_input_line_cleared(&cli, WAIT, "ready");
    send_turn(&mut cli, "look", "SAVED");
    cli.send("/goal clear\r").unwrap();
    cli.expect("No goal").unwrap();
    common::expect_input_line_cleared(&cli, WAIT, "goal clear");
    send_turn(&mut cli, "go on", "AFTER_CLEAR");
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
    let last = capture.bodies().last().unwrap()["messages"].to_string();
    assert!(!last.contains("Decision ledger (revision"), "{last}");
}
