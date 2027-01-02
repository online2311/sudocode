//! Drive the interview through the live CLI and check what the model receives.

#[path = "support/acp_pty.rs"]
mod acp_pty;
#[path = "support/capture_server.rs"]
mod capture_server;
mod common;
// Shared fixture module exposes helpers used by sibling integration test binaries.
#[allow(dead_code)]
#[path = "support/image_fixture.rs"]
mod image_fixture;
#[path = "support/wire_requests.rs"]
mod wire_requests;

use capture_server::CaptureServer;
use common::TestEnv;
use pty_expect::PtySession;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

const ENABLED: (&str, &str) = ("SUDOCODE_EXPERIMENT_GRILL_ME", "1");
const INSTRUCTIONS: &str = "For this turn, interview the user";
const DIRECTION: &str = "Which transfers should we support?";

fn start(env: &TestEnv, flags: &[(&str, &str)]) -> PtySession {
    let cli =
        env.spawn_with_env_at_size(&["--permission-mode", "danger-full-access"], flags, 60, 150);
    common::expect_input_line_cleared(&cli, env.timeout(), "initial prompt");
    cli
}

fn interview(env: &TestEnv, cli: &mut PtySession, scenario: &str) -> String {
    let turn = common::turn_status_marker(cli);
    let prompt = env.prompt("Design file sync", scenario);
    cli.send(&format!("/grill-me {prompt}\r")).unwrap();
    turn
}

/// Wait for `text` in the panel, and until the question there takes keys.
fn panel(env: &TestEnv, cli: &PtySession, text: &str) -> String {
    let screen = common::expect_screen(
        cli,
        |screen| {
            common::input_and_footer_of(screen).is_some_and(|area| {
                area.contains(text) && !area.lines().any(|line| line.trim() == "…")
            })
        },
        env.timeout(),
        text,
    );
    common::input_and_footer_of(&screen).unwrap()
}

fn finish(env: &TestEnv, cli: &mut PtySession, turn: &str, expected: &str) {
    cli.expect(expected).unwrap();
    common::expect_turn_complete_after(cli, turn, env.timeout(), expected);
}

fn exit(mut cli: PtySession) {
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
}

fn results(body: &str) -> Vec<Value> {
    let request = serde_json::from_str(body).unwrap();
    wire_requests::request_tool_blocks(&request)
        .into_iter()
        .filter(|block| block["type"] == "tool_result")
        .collect()
}

fn question_result(body: &str) -> Value {
    let result = results(body).pop().expect("question result");
    assert_ne!(result["is_error"], true, "{result}");
    serde_json::from_str(result["content"].as_str().unwrap()).unwrap()
}

#[test]
fn disabled_interview_stays_local() {
    let env = TestEnv::new_mock("grill-disabled");
    let mut cli = start(&env, &[("SUDOCODE_EXPERIMENT_GRILL_ME", "0")]);
    cli.send("/grill-me Design file sync\r").unwrap();
    cli.expect("Unknown slash command: /grill-me").unwrap();
    common::expect_input_line_cleared(&cli, env.timeout(), "disabled command");
    exit(cli);
    assert_eq!(env.captured_message_bodies(), Vec::<String>::new());
}

#[test]
fn interview_sends_one_question_at_a_time_and_preserves_multiple_answers() {
    let env = TestEnv::new_mock("grill-follow-up");
    let mut cli = start(&env, &[ENABLED]);
    let turn = interview(&env, &mut cli, "grill_me_follow_up");
    let first = panel(&env, &cli, DIRECTION);
    assert!(first.contains("Both directions (recommended)"), "{first}");
    assert!(
        first.contains("Keep uploads and downloads in sync."),
        "{first}"
    );
    assert!(first.contains("Upload only"), "{first}");
    assert!(first.contains("← Skip"), "{first}");
    let requests = env.captured_message_bodies();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].contains(INSTRUCTIONS));
    assert!(requests[0].contains("Design file sync"));
    cli.send("2").unwrap();

    panel(&env, &cli, "Which checks should run?");
    let requests = env.captured_message_bodies();
    assert_eq!(requests.len(), 2);
    let first = question_result(&requests[1]);
    assert_eq!(first["status"], "answered");
    assert_eq!(
        first["answers"],
        json!([{"id":"direction", "value":"upload", "label":"Upload only"}])
    );
    cli.send("12").unwrap();
    panel(&env, &cli, "(2 chosen)");
    cli.send("\x1b[B\x1b[B").unwrap();
    panel(&env, &cli, "> [Submit] (2 chosen)");
    cli.send("\r").unwrap();
    finish(&env, &mut cli, &turn, "Grill consensus: size, checksum");
    let requests = env.captured_message_bodies();
    assert_eq!(requests.len(), 3);
    assert_eq!(results(&requests[2]).len(), 2);
    assert_eq!(
        question_result(&requests[2])["answers"],
        json!([
            {"id":"checks", "value":"size", "label":"Size"},
            {"id":"checks", "value":"checksum", "label":"Checksum"}
        ])
    );
    exit(cli);
}

#[test]
fn nonblocking_interactions_still_wait_for_a_custom_interview_answer() {
    let env = TestEnv::new_mock("grill-custom");
    let mut cli = start(
        &env,
        &[
            ENABLED,
            ("SUDOCODE_EXPERIMENT_NONBLOCKING_INTERACTIONS", "1"),
        ],
    );
    let turn = interview(&env, &mut cli, "grill_me");
    panel(&env, &cli, DIRECTION);
    cli.send("download only").unwrap();
    panel(&env, &cli, "download only");
    assert_eq!(env.captured_message_bodies().len(), 1);
    cli.send("\r").unwrap();
    finish(&env, &mut cli, &turn, "Grill consensus: download only");
    let requests = env.captured_message_bodies();
    assert_eq!(requests.len(), 2);
    let answer = question_result(&requests[1]);
    assert_eq!(answer["status"], "answered");
    assert_eq!(answer["answers"][0]["value"], "download only");
    exit(cli);
}

#[test]
fn left_skips_and_a_new_interview_can_accept_the_recommendation() {
    let env = TestEnv::new_mock("grill-skip");
    let mut cli = start(&env, &[ENABLED]);
    let turn = interview(&env, &mut cli, "grill_me");
    panel(&env, &cli, DIRECTION);
    cli.send("\x1b[D").unwrap();
    finish(&env, &mut cli, &turn, "Grill consensus: skipped");
    let result = question_result(env.captured_message_bodies().last().unwrap());
    assert_eq!(result["status"], "skipped");
    assert_eq!(result["answers"], json!([]));

    let turn = interview(&env, &mut cli, "grill_me");
    panel(&env, &cli, DIRECTION);
    cli.send("\r").unwrap();
    finish(&env, &mut cli, &turn, "Grill consensus: both");
    let result = question_result(env.captured_message_bodies().last().unwrap());
    assert_eq!(result["status"], "answered");
    assert_eq!(result["answers"][0]["value"], "both");
    exit(cli);
}

#[test]
fn escape_cancels_the_interview_and_releases_the_editor() {
    let env = TestEnv::new_mock("grill-cancel");
    let mut cli = start(&env, &[ENABLED]);
    interview(&env, &mut cli, "grill_me");
    panel(&env, &cli, DIRECTION);
    cli.send("\x1b").unwrap();
    common::expect_screen(
        &cli,
        |s| s.to_lowercase().contains("cancelled"),
        env.timeout(),
        "cancelled interview",
    );
    common::expect_input_line_cleared(&cli, env.timeout(), "cancelled");
    assert_eq!(env.captured_message_bodies().len(), 1);
    exit(cli);
}

#[test]
fn unanswered_interview_times_out_and_releases_the_editor() {
    let env = TestEnv::new_mock("grill-timeout");
    let dir = env.workspace_root().join(".nexus/sudocode");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("settings.json"),
        json!({"hooks":{"PostToolUse":["echo hook-feedback"]}}).to_string(),
    )
    .unwrap();
    let mut cli = start(&env, &[ENABLED, ("SUDOCODE_GRILL_ME_TIMEOUT_SECONDS", "1")]);
    interview(&env, &mut cli, "grill_me");
    panel(&env, &cli, DIRECTION);
    cli.expect("Interview timed out").unwrap();
    common::expect_input_line_cleared(&cli, env.timeout(), "timed out");
    assert_eq!(env.captured_message_bodies().len(), 1);
    exit(cli);
}

/// The limit covers answering, not waiting behind a member's own prompt.
#[test]
fn a_question_queued_behind_a_permission_prompt_keeps_its_full_time() {
    let env = TestEnv::new_mock("grill-queued-timeout");
    let root = env.workspace_root();
    let mut cli = env.spawn_with_env_at_size(
        &["--permission-mode", "workspace-write"],
        &[ENABLED, ("SUDOCODE_GRILL_ME_TIMEOUT_SECONDS", "2")],
        60,
        150,
    );
    common::expect_input_line_cleared(&cli, env.timeout(), "initial prompt");
    let gate = |name: &str| root.join(name).display().to_string();
    let wait_for = |path: &str| {
        let deadline = std::time::Instant::now() + env.timeout();
        while !root.join(path).exists() {
            assert!(std::time::Instant::now() < deadline, "{path}");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    };
    let task = env.tool_batch_prompt(&json!([{
        "id":"write","name":"bash","stream_wait_for":gate("write"),
        "input":{"command":"echo approved > member.txt"}
    }]));
    let batch = env.tool_batch_prompt(&json!([{
        "id":"spawn","name":"agent_spawn","input":{
            "description":"member","prompt":task,"subagent_type":"general-purpose","run_in_background":true
        }
    }]));
    let turn = common::turn_status_marker(&cli);
    cli.send(&format!("{batch}\r")).unwrap();
    common::expect_turn_complete_after(&cli, &turn, env.timeout(), "member started");
    wait_for("write.ready");
    let batch = env.tool_batch_prompt(&json!([{
        "id":"ask","name":"AskUserQuestion","stream_wait_for":gate("ask"),
        "input":{"questions":[{
            "id":"direction","prompt":DIRECTION,"kind":"single_select","options":[
                {"label":"Both","value":"both","recommended":true,"description":"Keeps files in sync."},
                {"label":"Upload","value":"upload"}
            ]
        }]}
    }]));
    cli.send(&format!("/grill-me sync {batch}\r")).unwrap();
    wait_for("ask.ready");
    std::fs::write(gate("write"), "").unwrap();
    panel(&env, &cli, "Approve bash?");
    std::fs::write(gate("ask"), "").unwrap();
    panel(&env, &cli, "2 waiting on you");
    // Outlast the limit while the member's prompt owns the input.
    std::thread::sleep(std::time::Duration::from_secs(3));
    panel(&env, &cli, "2 waiting on you");
    let turn = common::turn_status_marker(&cli);
    cli.send("1").unwrap();
    panel(&env, &cli, DIRECTION);
    cli.send("2").unwrap();
    finish(&env, &mut cli, &turn, "Concurrency batch done.");
    // The member's completion can start another turn, which repeats this result.
    let answer = env
        .captured_message_bodies()
        .iter()
        .flat_map(|body| results(body))
        .find(|result| result["tool_use_id"] == "ask")
        .expect("interview answer");
    assert_ne!(answer["is_error"], true, "{answer}");
    let answer: Value = serde_json::from_str(answer["content"].as_str().unwrap()).unwrap();
    assert_eq!(answer["status"], "answered");
    assert_eq!(answer["answers"][0]["value"], "upload");
    wait_for("member.txt");
    exit(cli);
}

#[test]
fn three_invalid_recommendations_stop_the_interview() {
    let env = TestEnv::new_mock("grill-invalid");
    let mut cli = start(&env, &[ENABLED]);
    interview(&env, &mut cli, "grill_me_invalid");
    cli.expect("Interview stopped").unwrap();
    common::expect_input_line_cleared(&cli, env.timeout(), "invalid questions");
    let requests = env.captured_message_bodies();
    assert_eq!(requests.len(), 3, "exactly three model attempts");
    for (attempt, body) in requests.iter().enumerate().skip(1) {
        let errors = results(body);
        assert_eq!(errors.len(), attempt);
        let error = errors.last().unwrap();
        assert_eq!(error["is_error"], true, "{error}");
        // The text names the field to correct and shows a call that works.
        let field = ["recommended", "recommended", "description"][attempt - 1];
        let content = error["content"].as_str().unwrap();
        assert!(content.contains(&format!("`{field}`")), "{error}");
        assert!(content.contains("Valid example: {"), "{error}");
    }
    exit(cli);
}

#[test]
fn parallel_questions_in_one_batch_are_rejected() {
    let env = TestEnv::new_mock("grill-parallel");
    let mut cli = start(&env, &[ENABLED]);
    let calls = ["first", "second"].map(|id| json!({
        "id":id, "name":"AskUserQuestion", "input":{"questions":[{
            "id":id, "prompt":format!("Enable {id} sync?"), "kind":"single_select",
            "options":[
                {"label":"Yes", "value":"yes", "recommended":true, "description":"Keep both copies current."},
                {"label":"No", "value":"no", "description":"Save bandwidth."}
            ]
        }]}
    }));
    let turn = common::turn_status_marker(&cli);
    let batch = env.tool_batch_prompt(&json!(calls));
    cli.send(&format!("/grill-me {batch}\r")).unwrap();
    finish(&env, &mut cli, &turn, "Concurrency batch done.");
    let errors = results(env.captured_message_bodies().last().unwrap());
    assert_eq!(errors.len(), 2);
    for id in ["first", "second"] {
        let error = errors
            .iter()
            .find(|error| error["tool_use_id"] == id)
            .unwrap();
        assert_eq!(error["is_error"], true, "{error}");
        assert!(
            error["content"]
                .as_str()
                .unwrap()
                .contains("single question"),
            "{error}"
        );
    }
    exit(cli);
}

#[test]
fn interview_blocks_writes_only_for_its_own_turn() {
    let env = TestEnv::new_mock("grill-write");
    let mut cli = start(&env, &[ENABLED]);
    let turn = interview(&env, &mut cli, "write_file_denied");
    finish(&env, &mut cli, &turn, "write_file denied as expected");
    let blocked = results(env.captured_message_bodies().last().unwrap());
    assert_eq!(blocked[0]["tool_use_id"], "toolu_write_denied");
    assert_eq!(blocked[0]["is_error"], true);
    assert!(
        blocked[0]["content"]
            .as_str()
            .unwrap()
            .contains("Interview is read-only"),
        "{blocked:?}"
    );
    assert!(!env.workspace_root().join("generated/denied.txt").exists());

    let turn = common::turn_status_marker(&cli);
    let prompt = env.prompt("Write an example file", "write_file_allowed");
    cli.send(&format!("{prompt}\r")).unwrap();
    finish(&env, &mut cli, &turn, "write_file succeeded");
    assert_eq!(
        std::fs::read_to_string(env.workspace_root().join("generated/output.txt")).unwrap(),
        "created by mock service\n"
    );
    exit(cli);
}

// The mock emits repeated IDs in consecutive responses. This exercises the
// handoff at a response boundary, followed by an actual filesystem operation.
#[test]
fn implementation_handoff_restores_the_original_tool_policy() {
    let env = TestEnv::new_mock("grill-implement");
    let mut cli = start(&env, &[ENABLED]);
    let batch = env.tool_batch_prompt(&json!([
        {"id":"step","name":"finish_interview","stream_prelude":"Agreed: create the sync marker.","input":{"next":"implement","summary":"Create the sync marker."}},
        {"id":"step","name":"write_file","input":{"path":"marker.txt","content":"agreed"}}
    ]));
    let turn = common::turn_status_marker(&cli);
    cli.send(&format!("/grill-me decide then implement {batch}\r"))
        .unwrap();
    panel(&env, &cli, "Implement under session permissions");
    cli.send("2").unwrap();
    finish(&env, &mut cli, &turn, "Concurrency batch done.");
    assert_eq!(
        std::fs::read_to_string(env.workspace_root().join("marker.txt")).unwrap(),
        "agreed"
    );
    exit(cli);
}

#[test]
fn reusing_a_skipped_id_for_another_decision_keeps_handoff_blocked() {
    let env = TestEnv::new_mock("grill-skipped-id");
    let mut cli = start(&env, &[ENABLED]);
    let ask = |prompt: &str| {
        json!({
            "id":"step", "name":"AskUserQuestion", "input":{"questions":[{
                "id":"choice", "prompt":prompt,
                "options":[
                    {"value":"yes", "label":"Yes", "recommended":true, "description":"Use the project default."},
                    {"value":"no", "label":"No"}
                ]
            }]}
        })
    };
    let batch = env.tool_batch_prompt(&json!([
        ask("Sync both ways?"), ask("Keep logs?"),
        {"id":"step","name":"finish_interview","input":{"next":"implement","summary":"Start syncing."}}
    ]));
    let turn = common::turn_status_marker(&cli);
    cli.send(&format!("/grill-me discuss sync {batch}\r"))
        .unwrap();
    panel(&env, &cli, "Sync both ways?");
    cli.send("\x1b[D").unwrap();
    panel(&env, &cli, "Keep logs?");
    cli.send("1").unwrap();
    finish(&env, &mut cli, &turn, "Concurrency batch done.");
    let blocks = results(env.captured_message_bodies().last().unwrap());
    assert_eq!(blocks.last().unwrap()["is_error"], true);
    assert!(blocks.last().unwrap()["content"]
        .as_str()
        .unwrap()
        .contains("skipped decisions"));
    exit(cli);
}

#[test]
fn exiting_plan_review_keeps_the_interview_read_only() {
    cancel_review(false);
}

/// The interview is over, so the plan review opens like any other question.
#[test]
fn a_held_enter_does_not_execute_the_plan_after_an_interview() {
    let env = TestEnv::new_mock("grill-plan-enter");
    let mut cli = start(&env, &[ENABLED]);
    let batch = env.tool_batch_prompt(&json!([
        {"id":"step","name":"finish_interview","stream_prelude":"Agreed: one-way sync.","input":{"next":"plan","summary":"One-way sync."}},
        {"id":"step","name":"write_plan","input":{"content":"# Sync plan\n\nCreate the sync marker.","context":"sync", "constraints":"only a marker", "acceptance":"verify contents"}},
        {"id":"step","name":"write_file","input":{"path":"marker.txt","content":"unexpected"}}
    ]));
    let turn = common::turn_status_marker(&cli);
    cli.send(&format!("/grill-me decide then plan {batch}\r"))
        .unwrap();
    common::expect_question(&cli, "Prepare a plan for review", env.timeout());
    cli.send("2").unwrap();
    let mut shown = None;
    let deadline = Instant::now() + env.timeout();
    while shown.is_none_or(|at: Instant| at.elapsed() < Duration::from_secs(1)) {
        assert!(Instant::now() < deadline, "the plan review");
        cli.send("\r").unwrap();
        std::thread::sleep(Duration::from_millis(30));
        let is_shown = cli
            .render(common::screen_contents)
            .contains("Choose an action");
        if shown.is_none() && is_shown {
            shown = Some(Instant::now());
        }
    }
    common::expect_question(&cli, "Choose an action", env.timeout());
    assert!(!env.workspace_root().join("marker.txt").exists());
    cli.send("4").unwrap();
    finish(&env, &mut cli, &turn, "Plan review cancelled");
    exit(cli);
}

#[test]
fn text_that_the_user_types_does_not_answer_an_interview() {
    let env = TestEnv::new_mock("grill-typing");
    let mut cli = start(&env, &[ENABLED]);
    let gate = env.workspace_root().join("release-question");
    let batch = env.tool_batch_prompt(&json!([
        {"id":"step","name":"finish_interview","stream_prelude":"Agreed: one-way sync.","stream_wait_for":gate,"input":{"next":"plan","summary":"One-way sync."}}
    ]));
    cli.send(&format!("/grill-me decide {batch}\r")).unwrap();
    let ready = gate.with_extension("ready");
    common::expect_screen(&cli, |_| ready.exists(), env.timeout(), "the interview");
    std::fs::write(&gate, "release").unwrap();
    // The line is empty again before each of the last keys.
    let deadline = Instant::now() + env.timeout();
    while !cli
        .render(common::screen_contents)
        .contains("Prepare a plan for review")
    {
        assert!(Instant::now() < deadline, "the question");
        cli.send("2\x7f").unwrap();
        std::thread::sleep(Duration::from_millis(20));
    }
    cli.send("2 more things\r").unwrap();
    common::expect_question(&cli, "Prepare a plan for review", env.timeout());
    let screen = cli.render(common::screen_contents);
    assert!(screen.contains("2 more things"), "{screen}");
    cli.send("\x1b").unwrap();
    common::expect_input_line_cleared(&cli, env.timeout(), "the end");
    exit(cli);
}

#[test]
fn escape_cancels_interview_plan_review() {
    cancel_review(true);
}

fn cancel_review(escape: bool) {
    let env = TestEnv::new_mock("grill-plan");
    let mut cli = start(&env, &[ENABLED, ("SUDOCODE_INTERRUPT_QUEUE_MODE", "queue")]);
    let gate = env.workspace_root().join("release-review");
    let mut calls = json!([
        {"id":"step","name":"finish_interview","stream_prelude":"Agreed: one-way sync.","input":{"next":"plan","summary":"One-way sync."}},
        {"id":"step","name":"write_plan","input":{"content":"# Sync plan\n\nCreate the sync marker.","context":"sync", "constraints":"only a marker", "acceptance":"verify contents"}},
        {"id":"step","name":"write_file","input":{"path":"marker.txt","content":"unexpected"}}
    ]);
    if escape {
        calls[1]["stream_wait_for"] = json!(gate);
    }
    let batch = env.tool_batch_prompt(&calls);
    let turn = common::turn_status_marker(&cli);
    cli.send(&format!("/grill-me decide then plan {batch}\r"))
        .unwrap();
    panel(&env, &cli, "Prepare a plan for review");
    cli.send("2").unwrap();
    if escape {
        let ready = gate.with_extension("ready");
        // The panel takes the keys until the footer of the running turn is back.
        common::expect_screen(
            &cli,
            |s| ready.exists() && s.contains("Tab queue"),
            env.timeout(),
            "waiting for plan",
        );
        cli.send("NEXT_TASK\t").unwrap();
        common::expect_screen(
            &cli,
            |s| s.contains("queued: NEXT_TASK"),
            env.timeout(),
            "queued task",
        );
        std::fs::write(&gate, "release").unwrap();
    }
    panel(&env, &cli, "Choose an action");
    if escape {
        let footer = panel(&env, &cli, "Esc/Ctrl+C cancel");
        assert!(
            !footer.contains("Esc flush") && !footer.contains("Esc interrupt"),
            "{footer}"
        );
        cli.send("\x1b").unwrap();
        common::expect_screen(
            &cli,
            |s| s.to_lowercase().contains("cancelled") && s.contains("queued: NEXT_TASK"),
            env.timeout(),
            "review cancelled",
        );
        common::expect_input_line_cleared(&cli, env.timeout(), "review cancelled");
    } else {
        cli.send("4").unwrap();
        finish(&env, &mut cli, &turn, "Plan review cancelled");
    }
    assert!(!env.workspace_root().join("marker.txt").exists());
    assert_eq!(env.captured_message_bodies().len(), 2);
    exit(cli);
}

#[test]
fn handoff_requires_an_explicit_answer_even_when_a_model_requests_implementation() {
    let env = TestEnv::new_mock("grill-no-consent");
    let mut cli = start(&env, &[ENABLED]);
    let batch = env.tool_batch_prompt(&json!([
        {"id":"step","name":"finish_interview","input":{"next":"implement","summary":"Design one-way sync."}},
        {"id":"step","name":"write_file","input":{"path":"marker.txt","content":"unexpected"}}
    ]));
    let turn = common::turn_status_marker(&cli);
    cli.send(&format!("/grill-me design sync {batch}\r"))
        .unwrap();
    panel(&env, &cli, "Stop with this summary");
    cli.send("1").unwrap();
    common::expect_turn_complete_after(&cli, &turn, env.timeout(), "summary only");
    assert!(!env.workspace_root().join("marker.txt").exists());
    assert_eq!(env.captured_message_bodies().len(), 1);
    exit(cli);
}

#[test]
fn a_permission_rule_blocks_one_read_without_ending_the_interview() {
    let env = TestEnv::new_mock("grill-deny-rule");
    let dir = env.workspace_root().join(".nexus/sudocode");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("settings.json"),
        json!({"permissions":{"deny":["read_file(secret.txt)"]}}).to_string(),
    )
    .unwrap();
    std::fs::write(env.workspace_root().join("open.txt"), "public notes").unwrap();
    let batch = env.tool_batch_prompt(&json!([
        {"id":"denied","name":"read_file","input":{"path":"secret.txt"}},
        {"id":"allowed","name":"read_file","input":{"path":"open.txt"}}
    ]));
    let mut cli = start(&env, &[ENABLED]);
    let turn = common::turn_status_marker(&cli);
    cli.send(&format!("/grill-me {batch}\r")).unwrap();
    finish(&env, &mut cli, &turn, "Concurrency batch done.");
    let results = results(env.captured_message_bodies().last().unwrap());
    let text = |id: &str| {
        let result = results.iter().find(|r| r["tool_use_id"] == id).unwrap();
        result["content"].to_string()
    };
    assert!(text("denied").contains("denied by rule"), "{results:?}");
    assert!(text("allowed").contains("public notes"), "{results:?}");
    exit(cli);
}

#[test]
fn an_interview_hands_agreed_work_to_the_running_team() {
    let env = TestEnv::new_mock("grill-team");
    std::fs::write(env.workspace_root().join("notes.txt"), "sync notes").unwrap();
    let mut cli = start(&env, &[ENABLED, ("SUDOCODE_EXPERIMENT_TEAMWORK", "1")]);
    let turn = common::turn_status_marker(&cli);
    cli.send("/teamwork [skip-interview] PARITY_SCENARIO:single_turn_text report findings\r")
        .unwrap();
    common::expect_turn_complete_after(&cli, &turn, env.timeout(), "start team");
    let batch = env.tool_batch_prompt(&json!([
        {"id":"step","name":"read_file","input":{"path":"notes.txt"}},
        {"id":"step","name":"finish_interview","input":{"next":"plan","summary":"One-way sync."}},
        {"id":"step","name":"finish_interview","input":{"next":"implement","summary":"One-way sync."}},
        {"id":"step","name":"write_file","input":{"path":"marker.txt","content":"unexpected"}}
    ]));
    let turn = common::turn_status_marker(&cli);
    cli.send(&format!("/grill-me decide then plan {batch}\r"))
        .unwrap();
    panel(&env, &cli, "Implement under session permissions");
    let outputs = results(env.captured_message_bodies().last().unwrap());
    let [read, plan] = &outputs[outputs.len() - 2..] else {
        unreachable!()
    };
    assert!(read["content"].to_string().contains("sync notes"), "{read}");
    assert!(
        plan["content"]
            .to_string()
            .contains("A running team has no plan review"),
        "{plan}"
    );
    cli.send("2").unwrap();
    finish(&env, &mut cli, &turn, "Concurrency batch done.");
    // The confirmed work still goes through members, not the coordinator.
    let last = results(env.captured_message_bodies().last().unwrap())
        .pop()
        .unwrap();
    assert!(
        last["content"].to_string().contains("Delegate to a member"),
        "{last}"
    );
    assert!(!env.workspace_root().join("marker.txt").exists());
    exit(cli);
}

#[test]
fn a_team_task_cannot_start_an_interview() {
    let env = TestEnv::new_mock("grill-team-task");
    let mut cli = start(&env, &[ENABLED, ("SUDOCODE_EXPERIMENT_SWARM", "1")]);
    let turn = common::turn_status_marker(&cli);
    let task = env.prompt("/grill-me report findings", "single_turn_text");
    cli.send(&format!("/swarm {task}\r")).unwrap();
    common::expect_turn_complete_after(&cli, &turn, env.timeout(), "start swarm");
    let bodies = env.captured_message_bodies().concat();
    assert!(bodies.contains("Task: /grill-me report findings"));
    assert!(!bodies.contains(INSTRUCTIONS));
    exit(cli);
}

/// An older review the user never answered must not gate the plan approved
/// inside an interview.
#[test]
fn a_plan_approved_in_an_interview_replaces_an_unanswered_review() {
    let env = TestEnv::new_mock("grill-plan-journal");
    let mut cli = start(
        &env,
        &[
            ENABLED,
            ("SUDOCODE_EXPERIMENT_NONBLOCKING_INTERACTIONS", "1"),
        ],
    );
    let plan = |content: &str| {
        json!({"id":"step","name":"write_plan","input":{
            "content":content,"context":"sync","constraints":"only a marker","acceptance":"verify contents"
        }})
    };
    let turn = common::turn_status_marker(&cli);
    let batch = env.tool_batch_prompt(&json!([plan("Create the old marker.")]));
    cli.send(&format!("{batch}\r")).unwrap();
    common::expect_turn_complete_after(&cli, &turn, env.timeout(), "old review");

    let batch = env.tool_batch_prompt(&json!([
        {"id":"step","name":"finish_interview","input":{"next":"plan","summary":"One-way sync."}},
        plan("Create the sync marker."),
        {"id":"step","name":"write_file","input":{"path":"marker.txt","content":"approved"}}
    ]));
    let turn = common::turn_status_marker(&cli);
    cli.send(&format!("/grill-me decide then plan {batch}\r"))
        .unwrap();
    panel(&env, &cli, "Prepare a plan for review");
    cli.send("2").unwrap();
    panel(&env, &cli, "Keep context & execute");
    cli.send("2").unwrap();
    finish(&env, &mut cli, &turn, "Concurrency batch done.");
    assert_eq!(
        std::fs::read_to_string(env.workspace_root().join("marker.txt")).unwrap(),
        "approved"
    );
    exit(cli);
}

#[test]
fn a_plan_approved_in_an_interview_updates_the_active_goal() {
    let env = TestEnv::new_mock("grill-plan-goal");
    let mut cli = start(
        &env,
        &[
            ENABLED,
            ("SUDOCODE_EXPERIMENT_NONBLOCKING_INTERACTIONS", "1"),
        ],
    );
    // Queue the interview behind the turn that creates the goal, so it runs
    // before the goal's automatic continuation.
    let batch = env.tool_batch_prompt(&json!([
        {"id":"step","name":"create_goal","input":{"objective":"Sync files"}},
        {"id":"step","name":"bash","input":{"command":"touch waiting; until [ -e release ]; do sleep 0.1; done"}}
    ]));
    cli.send(&format!("{batch}\r")).unwrap();
    let deadline = std::time::Instant::now() + env.timeout();
    while !env.workspace_root().join("waiting").exists() {
        assert!(std::time::Instant::now() < deadline, "goal turn started");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let batch = env.tool_batch_prompt(&json!([
        {"id":"step","name":"finish_interview","input":{"next":"plan","summary":"One-way sync."}},
        {"id":"step","name":"write_plan","input":{
            "content":"Create the sync marker.","context":"sync","constraints":"only a marker","acceptance":"verify contents"
        }},
        {"id":"step","name":"write_file","input":{"path":"marker.txt","content":"approved"}},
        {"id":"step","name":"bash","input":{"command":"grep -q approved marker.txt"}},
        {"id":"step","name":"update_goal","input":{"status":"complete","checks":["grep -q approved marker.txt"]}}
    ]));
    cli.send(&format!("/grill-me decide then plan {batch}\r"))
        .unwrap();
    cli.expect("queued: /grill-me").unwrap();
    std::fs::write(env.workspace_root().join("release"), "").unwrap();
    panel(&env, &cli, "Prepare a plan for review");
    let turn = common::turn_status_marker(&cli);
    cli.send("2").unwrap();
    panel(&env, &cli, "Keep context & execute");
    cli.send("2").unwrap();
    finish(&env, &mut cli, &turn, "Concurrency batch done.");
    assert_eq!(
        std::fs::read_to_string(env.workspace_root().join("marker.txt")).unwrap(),
        "approved"
    );
    cli.send("/goal\r").unwrap();
    cli.expect("Goal · complete").unwrap();
    exit(cli);
}

#[test]
fn an_interview_that_cannot_start_returns_to_the_queue() {
    let env = TestEnv::new_mock("grill-requeue");
    let mut cli = start(&env, &[ENABLED]);
    let prompt = env.prompt("Design file sync from @sketch.png", "grill_me");
    cli.send(&format!("/grill-me {prompt}\r")).unwrap();
    common::expect_screen(
        &cli,
        |s| s.contains("queued: /grill-me"),
        env.timeout(),
        "interview kept",
    );
    assert_eq!(env.captured_message_bodies(), Vec::<String>::new());
    image_fixture::write_fixture_png(&env.workspace_root().join("sketch.png"));
    let turn = common::turn_status_marker(&cli);
    cli.send("\x1b").unwrap();
    panel(&env, &cli, DIRECTION);
    cli.send("1").unwrap();
    finish(&env, &mut cli, &turn, "Grill consensus: both");
    assert!(env.captured_message_bodies()[0].contains(INSTRUCTIONS));
    // Two starts are one entry in the input history.
    cli.send("/history\r").unwrap();
    common::expect_screen(
        &cli,
        |s| {
            s.lines()
                .any(|line| line.split_whitespace().eq(["Total", "1"]))
        },
        env.timeout(),
        "one history entry",
    );
    exit(cli);
}

#[test]
fn a_subagent_prompt_cannot_start_an_interview() {
    let env = TestEnv::new_mock("grill-subagent");
    let mut cli = start(&env, &[ENABLED]);
    let task = env.prompt("/grill-me Write an example file", "write_file_allowed");
    let batch = env.tool_batch_prompt(&json!([{
        "id":"spawn","name":"agent_spawn",
        "input":{"description":"write","prompt":task,"subagent_type":"general-purpose"}
    }]));
    cli.send(&format!("{batch}\r")).unwrap();
    cli.expect("Sub-agent write: completed").unwrap();
    assert!(env.workspace_root().join("generated/output.txt").exists());
    assert!(!env
        .captured_message_bodies()
        .concat()
        .contains(INSTRUCTIONS));
    exit(cli);
}

/// ACP saves no input views, so the REPL draws the turn from its saved blocks.
#[test]
fn resuming_an_acp_interview_shows_only_what_the_user_wrote() {
    let env = TestEnv::new_mock("grill-acp-resume");
    let mut host = acp_pty::Host::with_options(
        &env,
        true,
        &[ENABLED, ("SUDOCODE_GRILL_ME_TIMEOUT_SECONDS", "1")],
    );
    let command = format!("/grill-me {}", env.prompt("Plan transfers", "grill_me"));
    host.request(
        "session/prompt",
        &json!({"sessionId":host.session,"prompt":[{"type":"text","text":command}]}),
    );
    host.close();
    assert!(env.captured_message_bodies()[0].contains(INSTRUCTIONS));

    let cli = env.spawn_with_env_at_size(&["--resume", &host.session], &[ENABLED], 60, 150);
    let screen = common::expect_screen(
        &cli,
        |s| s.contains("Interview timed out") && s.contains("Plan transfers"),
        env.timeout(),
        "restored interview",
    );
    assert!(!screen.contains("interview the user"), "{screen}");
    common::expect_input_line_cleared(&cli, env.timeout(), "ready to exit");
    exit(cli);
}

#[test]
fn skipped_followup_in_plan_phase_blocks_write_plan_until_resolved() {
    let env = TestEnv::new_mock("grill-plan-skipped");
    let mut cli = start(&env, &[ENABLED]);
    let ask = json!({
        "id":"step",
        "name":"AskUserQuestion",
        "input":{"questions":[{
            "id":"retention",
            "prompt":"Keep conflict backups?",
            "kind":"single_select",
            "options":[
                {"label":"Yes", "value":"yes", "recommended":true, "description":"Preserve local copies on conflict."},
                {"label":"No", "value":"no"}
            ]
        }]}
    });
    let plan = json!({
        "id":"step",
        "name":"write_plan",
        "input":{
            "content":"Create the sync marker.",
            "context":"sync",
            "constraints":"only a marker",
            "acceptance":"verify contents"
        }
    });
    let batch = env.tool_batch_prompt(&json!([
        {"id":"step","name":"finish_interview","input":{"next":"plan","summary":"One-way sync."}},
        ask,
        plan,
        ask,
        plan,
        {"id":"step","name":"write_file","input":{"path":"marker.txt","content":"resolved"}}
    ]));
    let turn = common::turn_status_marker(&cli);
    cli.send(&format!("/grill-me decide then plan {batch}\r"))
        .unwrap();
    panel(&env, &cli, "Prepare a plan for review");
    cli.send("2").unwrap();
    panel(&env, &cli, "Keep conflict backups?");
    cli.send("\x1b[D").unwrap();
    // write_plan is denied while `retention` is skipped, so the model re-asks it.
    cli.expect("skipped decisions").unwrap();
    panel(&env, &cli, "Keep conflict backups?");
    cli.send("1").unwrap();
    panel(&env, &cli, "Keep context & execute");
    cli.send("2").unwrap();
    finish(&env, &mut cli, &turn, "Concurrency batch done.");
    assert_eq!(
        std::fs::read_to_string(env.workspace_root().join("marker.txt")).unwrap(),
        "resolved"
    );
    let denied_plan = env
        .captured_message_bodies()
        .iter()
        .flat_map(|body| results(body))
        .any(|block| {
            block["is_error"] == true
                && block["content"]
                    .as_str()
                    .is_some_and(|text| text.contains("skipped decisions"))
        });
    assert!(
        denied_plan,
        "expected rejected write_plan before resolution"
    );
    exit(cli);
}

#[test]
fn left_arrow_preserves_in_progress_free_text_and_summary_shows_stop_hint() {
    let env = TestEnv::new_mock("grill-left-free-text");
    let mut cli = start(&env, &[ENABLED]);
    let many_options: Vec<Value> = (1..=10)
        .map(|i| {
            let mut opt = json!({
                "label": format!("Option {i}"),
                "value": format!("opt{i}"),
            });
            if i == 1 {
                opt["recommended"] = json!(true);
                opt["description"] = json!("Default option.");
            }
            opt
        })
        .collect();
    let batch = env.tool_batch_prompt(&json!([
        {
            "id": "step",
            "name": "AskUserQuestion",
            "input": {"questions": [{
                "id": "direction",
                "prompt": DIRECTION,
                "kind": "single_select",
                "options": [
                    {"label": "Both directions", "value": "both", "recommended": true, "description": "Keep uploads and downloads in sync."},
                    {"label": "Upload only", "value": "upload"}
                ]
            }]}
        },
        {
            "id": "step",
            "name": "AskUserQuestion",
            "input": {"questions": [{
                "id": "region",
                "prompt": "Which region should sync first?",
                "kind": "single_select",
                "options": many_options
            }]}
        },
        {
            "id": "step",
            "name": "finish_interview",
            "input": {"next": "implement", "summary": "Custom sync summary."}
        }
    ]));
    let turn = common::turn_status_marker(&cli);
    cli.send(&format!("/grill-me custom input guard {batch}\r"))
        .unwrap();

    // 1. DialPad: move cursor to `[+]` row (empty text) and press Left -> must NOT skip.
    let first_panel = panel(&env, &cli, DIRECTION);
    assert!(first_panel.contains("← Skip"), "{first_panel}");
    cli.send("\x1b[B\x1b[B").unwrap();
    panel(&env, &cli, "> [+]");
    cli.send("\x1b[D").unwrap();
    assert_eq!(
        env.captured_message_bodies().len(),
        1,
        "Left on `[+]` custom row must not skip the interview question"
    );

    // Type custom text, press Left -> must NOT clear or skip; finish typing and press Enter.
    cli.send("delta sync").unwrap();
    panel(&env, &cli, "delta sync");
    cli.send("\x1b[D").unwrap();
    panel(&env, &cli, "delta sync");
    assert_eq!(
        env.captured_message_bodies().len(),
        1,
        "Left while typing custom DialPad answer must not skip"
    );
    cli.send(" only\r").unwrap();

    // 2. FuzzySelect (>9 options): type filter/custom text, press Left -> must NOT skip.
    let fuzzy_panel = panel(&env, &cli, "Which region should sync first?");
    assert!(fuzzy_panel.contains("← Skip"), "{fuzzy_panel}");
    cli.send("custom-region").unwrap();
    panel(&env, &cli, "custom-region");
    cli.send("\x1b[D").unwrap();
    panel(&env, &cli, "custom-region");
    assert_eq!(
        env.captured_message_bodies().len(),
        2,
        "Left while typing in FuzzySelect must not skip"
    );
    cli.send("\r").unwrap();

    // 3. Interview summary handoff prompt displays `← Stop`, not `← Skip`.
    let handoff = panel(&env, &cli, "Stop with this summary");
    assert!(
        handoff.contains("← Stop") && !handoff.contains("← Skip"),
        "Interview summary handoff should label Left as ← Stop:\n{handoff}"
    );
    cli.send("\x1b[D").unwrap();
    common::expect_turn_complete_after(&cli, &turn, env.timeout(), "stopped at summary");

    let bodies = env.captured_message_bodies();
    assert_eq!(bodies.len(), 3);
    let dialpad_ans = question_result(&bodies[1]);
    assert_eq!(dialpad_ans["status"], "answered");
    assert_eq!(dialpad_ans["answers"][0]["value"], "delta sync only");
    let fuzzy_ans = question_result(&bodies[2]);
    assert_eq!(fuzzy_ans["status"], "answered");
    assert_eq!(fuzzy_ans["answers"][0]["value"], "custom-region");
    exit(cli);
}

#[test]
fn interview_plan_transition_resets_failure_counter() {
    let tool_use = |id: &str, name: &str, input: &Value| json!({"type": "tool_use", "id": id, "name": name, "input": input});
    let text = |s: &str| json!({"type": "text", "text": s});
    let env = TestEnv::new_mock("grill-plan-resets-failures");
    let capture = CaptureServer::new(Box::new(move |_req, n| match n {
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

#[cfg(unix)]
#[test]
fn escape_cancels_running_turn_with_only_grill_me_queued() {
    struct ReleaseOnDrop(std::path::PathBuf);
    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            let _ = std::fs::write(self.0.join("release"), "");
        }
    }

    let env = TestEnv::new_mock("grill-esc-queued");
    let _release = ReleaseOnDrop(env.workspace_root().to_path_buf());
    let mut cli = start(&env, &[ENABLED, ("SUDOCODE_INTERRUPT_QUEUE_MODE", "queue")]);
    let batch = env.tool_batch_prompt(&json!([{
        "id": "hold",
        "name": "bash",
        "input": {"command": "touch waiting; until [ -e release ]; do sleep 0.05; done"}
    }]));
    let hold_before = common::turn_status_marker(&cli);
    cli.send(&format!("{batch}\r")).unwrap();
    let deadline = std::time::Instant::now() + env.timeout();
    while !env.workspace_root().join("waiting").exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "holding turn did not start"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }

    let prompt = env.prompt("Design file sync", "grill_me");
    cli.send(&format!("/grill-me {prompt}\r")).unwrap();
    common::expect_screen(
        &cli,
        |s| s.contains("queued: /grill-me"),
        env.timeout(),
        "queued grill-me",
    );

    // Single Esc while running with only /grill-me queued must cancel the turn (not no-op).
    cli.send("\x1b").unwrap();
    cli.expect("Cancelled")
        .unwrap_or_else(|e| panic!("{e:?}\n{}", cli.render(common::screen_contents)));
    common::expect_turn_complete_after(&cli, &hold_before, env.timeout(), "cancelled holding turn");
    let paused_screen = cli.render(common::screen_contents);
    assert!(
        paused_screen.contains("queued: /grill-me"),
        "queued /grill-me must remain paused after Esc cancellation:\n{paused_screen}"
    );
    assert_eq!(
        env.captured_message_bodies().len(),
        1,
        "queued /grill-me must not start while paused"
    );
    std::fs::write(env.workspace_root().join("release"), "").unwrap();

    // Esc while idle with paused command-only queue resumes the queued /grill-me.
    let turn = common::turn_status_marker(&cli);
    cli.send("\x1b").unwrap();
    panel(&env, &cli, DIRECTION);
    cli.send("1").unwrap();
    finish(&env, &mut cli, &turn, "Grill consensus: both");
    exit(cli);
}
