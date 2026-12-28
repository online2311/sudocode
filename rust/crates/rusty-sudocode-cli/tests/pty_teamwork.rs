//! Exercise the real command parser, human gate, task store and model input.
mod common;
#[path = "support/node_home.rs"]
mod node_home;
#[path = "support/teamwork.rs"]
mod teamwork;
use common::TestEnv;
use std::time::Duration;

#[test]
fn a_retried_offer_cannot_move_to_a_new_session() {
    use runtime::mailbox::{local_pair_root_in, Mailbox};
    let env = TestEnv::new_mock("teamwork-replay");
    node_home::pin_agent_name(env.workspace_root(), "author");
    let root = local_pair_root_in(env.config_home());
    let sender = Mailbox::workspace_local(&root, "lead".to_owned());
    let run = "5ef7c432-e225-43c0-9384-8d73fb3f1fff";
    for attempt in 1..=2 {
        let mut cli = env.spawn_with_env(&[], &[("SUDOCODE_EXPERIMENT_TEAMWORK", "1")]);
        cli.set_default_timeout(Duration::from_secs(20));
        common::expect_input_line_cleared(&cli, Duration::from_secs(15), "ready");
        let offer = || teamwork::event(run, "assign", "Inspect output");
        sender.send(offer()).unwrap();
        if attempt == 1 {
            cli.expect("/teamwork accept or /teamwork decline").unwrap();
            cli.send("/teamwork decline\r").unwrap();
            cli.expect("Peer event sent").unwrap();
            let task = env.prompt("replacement task", "single_turn_text");
            interview_without_a_draft(&env, &mut cli, &task);
            cli.send("/teamwork stop\r").unwrap();
            cli.expect("Stopped").unwrap();
            sender.send(offer()).unwrap();
            cli.expect("Duplicate teamwork offer").unwrap();
            cli.send("/teamwork status\r").unwrap();
            cli.expect("replacement task").unwrap();
        } else {
            cli.expect("Duplicate teamwork offer bound to another session")
                .unwrap();
            cli.send("/teamwork status\r").unwrap();
            cli.expect("No /teamwork run").unwrap();
        }
        cli.send("/exit\r").unwrap();
        assert_eq!(cli.expect_eof().unwrap(), 0);
    }
    assert_eq!(env.captured_message_bodies().len(), 1, "only the interview");
}

#[test]
fn interrupted_intake_preserves_the_offer_for_its_original_session() {
    use runtime::mailbox::{local_pair_root_in, Mailbox};
    let env = TestEnv::new_mock("teamwork-intake");
    node_home::pin_agent_name(env.workspace_root(), "author");
    let root = local_pair_root_in(env.config_home());
    let sender = Mailbox::workspace_local(&root, "lead".into());
    let flags = &[("SUDOCODE_EXPERIMENT_TEAMWORK", "1")];
    let run = "5ef7c432-e225-43c0-9384-8d73fb3f1ffe";
    let offer = || teamwork::event(run, "assign", "Inspect output");
    let mut first = env.spawn_with_env(&[], flags);
    common::expect_input_line_cleared(&first, Duration::from_secs(15), "first");
    sender.send(offer()).unwrap();
    first
        .expect("/teamwork accept or /teamwork decline")
        .unwrap();
    first.send("/exit\r").unwrap();
    assert_eq!(first.expect_eof().unwrap(), 0);

    // Recreate the durable state between reserving the SID and saving intake.
    let path =
        common::find_session_transcript(&env.workspace_root().join(".scode/sessions")).unwrap();
    let receipt = std::fs::read_dir(root.join("agents/author/teamwork"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|p| p.extension().is_some_and(|ext| ext == "received"))
        .unwrap();
    std::fs::remove_file(&receipt).unwrap();
    std::fs::remove_file(path.with_extension("tasks.json")).unwrap();
    let mut other = env.spawn_with_env(&[], flags);
    common::expect_input_line_cleared(&other, Duration::from_secs(15), "other");
    sender.send(offer()).unwrap();
    other.expect("Teamwork offer pending").unwrap();
    other.send("/exit\r").unwrap();
    assert_eq!(other.expect_eof().unwrap(), 0);
    assert!(!receipt.exists());

    let mut owner = env.spawn_with_env(&["--resume", path.to_str().unwrap()], flags);
    owner
        .expect("/teamwork accept or /teamwork decline")
        .unwrap();
    assert!(receipt.exists());
    owner.send("/exit\r").unwrap();
    assert_eq!(owner.expect_eof().unwrap(), 0);
    let saved: serde_json::Value =
        serde_json::from_slice(&std::fs::read(path.with_extension("tasks.json")).unwrap()).unwrap();
    assert_eq!(saved["teamwork_receipts"], serde_json::json!([run]));
    assert_eq!(env.captured_message_bodies(), Vec::<String>::new());
}

#[test]
fn disabled_stop_supersedes_pending_offer_and_accepts_only_bound_receipt() {
    use runtime::mailbox::{local_pair_root_in, Mailbox};
    let env = TestEnv::new_mock("teamwork-stop");
    node_home::pin_agent_name(env.workspace_root(), "lead");
    let root = local_pair_root_in(env.config_home());
    let author = Mailbox::workspace_local(&root, "author".into());
    let path = std::path::PathBuf::from(author.transcript_path("lead"));
    let blocker = path.parent().unwrap();
    std::fs::create_dir_all(blocker.parent().unwrap()).unwrap();
    std::fs::write(blocker, "offline").unwrap();
    let mut cli = env.spawn_with_env(&[], &[("SUDOCODE_EXPERIMENT_TEAMWORK", "1")]);
    cli.set_default_timeout(Duration::from_secs(20));
    common::expect_input_line_cleared(&cli, Duration::from_secs(15), "ready");
    cli.send("/teamwork [skip-interview] --peer author private brief\r")
        .unwrap();
    cli.expect("Peer delivery pending").unwrap();
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
    std::fs::remove_file(blocker).unwrap();
    let mut stop = env.spawn_with_env(
        &["--resume", "latest", "/teamwork stop"],
        &[("SUDOCODE_EXPERIMENT_TEAMWORK", "0")],
    );
    stop.expect("Cancelling").unwrap();
    stop.expect("Resume this session interactively").unwrap();
    stop.expect("/teamwork stop").unwrap();
    assert_eq!(stop.expect_eof().unwrap(), 0);
    assert!(!path.exists());
    let mut cli = env.spawn_with_env(
        &["--resume", "latest"],
        &[("SUDOCODE_EXPERIMENT_TEAMWORK", "0")],
    );
    cli.set_default_timeout(Duration::from_secs(20));
    common::expect_input_line_cleared(&cli, Duration::from_secs(15), "resumed");
    cli.send("/teamwork stop\r").unwrap();
    cli.expect("Peer event sent").unwrap();
    cli.send("/teamwork stop\r").unwrap();
    cli.expect("Cancelling").unwrap();
    let events = author.read_conversation("lead").unwrap();
    assert_eq!(events.len(), 1);
    let mut receipt = events[0].clone();
    let mut payload: serde_json::Value = serde_json::from_str(&receipt.body).unwrap();
    assert_eq!(payload["event"], "cancel_request");
    assert_eq!(payload["text"], "");
    std::mem::swap(&mut receipt.from, &mut receipt.to);
    payload["event"] = "cancelled".into();
    for (attempt, expected) in [(2, "Invalid teamwork payload"), (1, "Cancelled")] {
        let id = format!("5ef7c432-e225-43c0-9384-8d73fb3f1ff{attempt}");
        payload["event_id"] = id.clone().into();
        payload["attempt"] = attempt.into();
        receipt.send_id = Some(id);
        receipt.body = payload.to_string();
        author.send(receipt.clone()).unwrap();
        cli.expect(expected).unwrap();
    }
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
    assert_eq!(env.captured_message_bodies(), Vec::<String>::new());
}

#[test]
fn reply_survives_wrong_session_and_delivery_crossing_stop() {
    use runtime::mailbox::{local_pair_root_in, Mailbox};
    let env = TestEnv::new_mock("teamwork-owner");
    node_home::pin_agent_name(env.workspace_root(), "lead");
    let flags = &[("SUDOCODE_EXPERIMENT_TEAMWORK", "1")];
    let author = Mailbox::workspace_local(&local_pair_root_in(env.config_home()), "author".into());
    let mut cli = env.spawn_with_env(&[], flags);
    common::expect_input_line_cleared(&cli, Duration::from_secs(15), "lead");
    cli.send("/teamwork [skip-interview] --peer author produce report\r")
        .unwrap();
    cli.expect("Peer event sent").unwrap();
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
    let path =
        common::find_session_transcript(&env.workspace_root().join(".scode/sessions")).unwrap();
    let mut reply = author.read_conversation("lead").unwrap().pop().unwrap();
    std::mem::swap(&mut reply.from, &mut reply.to);
    let mut body: serde_json::Value = serde_json::from_str(&reply.body).unwrap();
    body["event"] = "accept".into();
    reply.body = body.to_string();
    let mut other = env.spawn_with_env(&[], flags);
    common::expect_input_line_cleared(&other, Duration::from_secs(15), "other");
    author.send(reply.clone()).unwrap();
    other.expect("Teamwork reply pending").unwrap();
    other.send("/exit\r").unwrap();
    assert_eq!(other.expect_eof().unwrap(), 0);
    let mut owner = env.spawn_with_env(&["--resume", path.to_str().unwrap()], flags);
    owner.set_default_timeout(Duration::from_secs(20));
    owner.expect("Accepted").unwrap();
    owner.send("/teamwork stop\r").unwrap();
    owner.expect("Cancelling").unwrap();
    let id = "5ef7c432-e225-43c0-9384-8d73fb3f1ffc";
    reply.send_id = Some(id.into());
    body["event_id"] = id.into();
    body["event"] = "result".into();
    body["text"] = "late delivery".into();
    body["workspace"] = "0".repeat(64).into();
    body["files"] = serde_json::json!({"draft.txt":"0".repeat(64)});
    reply.body = body.to_string();
    author.send(reply).unwrap();
    owner.expect("Delivery crossed cancellation").unwrap();
    owner.send("/teamwork confirm\r").unwrap();
    owner.expect("No matching peer decision pending").unwrap();
    let task = env.prompt("replacement", "single_turn_text");
    interview_without_a_draft(&env, &mut owner, &task);
    owner.send("/exit\r").unwrap();
    assert_eq!(owner.expect_eof().unwrap(), 0);
    assert_eq!(env.captured_message_bodies().len(), 1, "only the interview");
}

/// Start `task` with a model that only answers in words, so the request itself
/// waits for approval. The interview is the only model request.
fn interview_without_a_draft(env: &TestEnv, cli: &mut pty_expect::PtySession, task: &str) {
    let before = common::turn_status_marker(cli);
    cli.send(&format!("/teamwork {task}\r")).unwrap();
    cli.expect("Review this assignment").unwrap();
    common::expect_turn_complete_after(cli, &before, Duration::from_secs(20), "interview");
    let requests = env.captured_message_bodies();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].contains("submit_task_draft"));
}

#[test]
fn approval_and_goal_are_mutually_exclusive() {
    let env = TestEnv::new_mock("teamwork-approval");
    let mut cli = env.spawn_with_env(&[], &[("SUDOCODE_EXPERIMENT_TEAMWORK", "1")]);
    cli.set_default_timeout(Duration::from_secs(20));
    common::expect_input_line_cleared(&cli, Duration::from_secs(15), "ready");
    cli.send("/teamwork [skip-interview]\r").unwrap();
    cli.expect("Usage: /teamwork").unwrap();
    let task = env.prompt("[WIP] review the parser", "single_turn_text");
    interview_without_a_draft(&env, &mut cli, &task);
    cli.send("/goal competing\r").unwrap();
    cli.expect("Stop the active collaboration").unwrap();
    let before = common::turn_status_marker(&cli);
    cli.send("/teamwork approve\r").unwrap();
    common::expect_turn_complete_after(
        &cli,
        &before,
        Duration::from_secs(20),
        "approved assignment",
    );
    cli.send("/teamwork approve\r").unwrap();
    cli.expect("No pending teamwork approval").unwrap();
    cli.send("/teamwork stop\r").unwrap();
    cli.expect("Stopped").unwrap();
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
}

fn git(env: &TestEnv, args: &[&str]) {
    let result = std::process::Command::new("git")
        .current_dir(env.workspace_root())
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=test@example.org",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
}

fn reject_other_base(env: &TestEnv, lead: &mut pty_expect::PtySession, artifact: &std::path::Path) {
    git(
        env,
        &["commit", "--allow-empty", "-m", "unrelated revision"],
    );
    lead.send("/teamwork confirm\r").unwrap();
    lead.expect("Peer workspace or base revision mismatch")
        .unwrap();
    git(env, &["checkout", "--detach", "HEAD^"]);
    for mismatch in [
        "https://example.invalid/other.git",
        "file://localhost/Org/Repo.git",
    ] {
        git(env, &["remote", "set-url", "origin", mismatch]);
        lead.send("/teamwork confirm\r").unwrap();
        lead.expect("Peer workspace or base revision mismatch")
            .unwrap();
    }
    std::fs::write(artifact, "modified").unwrap();
    for equivalent in [
        "https://github.com/Org/Repo/",
        "ssh://git@github.com:22/Org/Repo.git",
        "git@github.com:Org/Repo",
    ] {
        git(env, &["remote", "set-url", "origin", equivalent]);
        lead.send("/teamwork confirm\r").unwrap();
        lead.expect("Peer artifact mismatch: \"draft.txt\"")
            .unwrap();
    }
    std::fs::write(artifact, "original").unwrap();
}

#[test]
fn two_peers_require_acceptance_and_local_verification() {
    let env = TestEnv::new_mock("teamwork-duet");
    git(&env, &["init"]);
    git(&env, &["commit", "--allow-empty", "-m", "base"]);
    git(
        &env,
        &[
            "remote",
            "add",
            "origin",
            "https://token@GitHub.com/Org/Repo.git/",
        ],
    );
    let flags = [("SUDOCODE_EXPERIMENT_TEAMWORK", "1")];
    node_home::pin_agent_name(env.workspace_root(), "author");
    let mut worker = env.spawn_with_env(&[], &flags);
    worker.set_default_timeout(Duration::from_secs(20));
    common::expect_input_line_cleared(&worker, Duration::from_secs(15), "author ready");
    node_home::pin_agent_name(env.workspace_root(), "lead");
    let mut lead = env.spawn_with_env(&["--permission-mode", "danger-full-access"], &flags);
    lead.set_default_timeout(Duration::from_secs(20));
    common::expect_input_line_cleared(&lead, Duration::from_secs(15), "lead ready");
    let task = env.prompt("Write a report", "single_turn_text");
    lead.send(&format!(
        "/teamwork [skip-interview] --peer author {task}\r"
    ))
    .unwrap();
    lead.expect("Peer event sent").unwrap();
    worker
        .expect("/teamwork accept or /teamwork decline")
        .unwrap();
    assert_eq!(env.captured_message_bodies(), Vec::<String>::new());
    let before = common::turn_status_marker(&worker);
    worker.send("/teamwork accept\r").unwrap();
    lead.expect("Accepted").unwrap();
    let author = runtime::mailbox::Mailbox::workspace_local(
        &runtime::mailbox::local_pair_root_in(env.config_home()),
        "author".into(),
    );
    let mut stale = author.read_conversation("lead").unwrap().pop().unwrap();
    let mut payload: serde_json::Value = serde_json::from_str(&stale.body).unwrap();
    let id = "5ef7c432-e225-43c0-9384-8d73fb3f1fff";
    payload["event_id"] = id.into();
    payload["event"] = "result".into();
    payload["text"] = "obsolete draft".into();
    payload["spec_revision"] = 2.into();
    stale.send_id = Some(id.into());
    stale.body = payload.to_string();
    author.send(stale).unwrap();
    lead.expect("Invalid teamwork payload").unwrap();
    common::expect_turn_complete_after(&worker, &before, Duration::from_secs(20), "accepted task");
    worker.send("/teamwork blocked missing fixture\r").unwrap();
    lead.expect("missing fixture").unwrap();
    worker
        .send("/teamwork progress fixture restored\r")
        .unwrap();
    lead.expect("fixture restored").unwrap();
    worker
        .send("/teamwork deliver /remote/draft.txt\r")
        .unwrap();
    worker.expect("Missing peer artifacts").unwrap();
    let artifact = env.workspace_root().join("draft.txt");
    std::fs::write(&artifact, "original").unwrap();
    let assignment = env.tool_batch_prompt(&serde_json::json!([{
        "id":"draft", "name":"teamwork", "input":{"action":"add","name":"writer",
        "files":["draft.txt"],"brief":"PARITY_SCENARIO:single_turn_text Report draft.txt"}
    }]));
    worker.send(&format!("{assignment}\r")).unwrap();
    worker.expect("Sub-agent worker writer: completed").unwrap();
    worker
        .send("/teamwork deliver review draft ready\r")
        .unwrap();
    lead.expect("review draft ready").unwrap();
    lead.expect("/teamwork confirm").unwrap();
    reject_other_base(&env, &mut lead, &artifact);
    let before = common::turn_status_marker(&lead);
    lead.send("/teamwork confirm\r").unwrap();
    common::expect_turn_complete_after(
        &lead,
        &before,
        Duration::from_secs(20),
        "confirmed delivery",
    );
    verify_delivery(&env, &mut lead, &artifact);
    lead.send(&format!(
        "/teamwork [skip-interview] --peer author {task}\r"
    ))
    .unwrap();
    worker
        .expect("/teamwork accept or /teamwork decline")
        .unwrap();
    lead.send("/teamwork stop\r").unwrap();
    lead.expect("Cancelling").unwrap();
    worker.expect("Peer requests cancellation").unwrap();
    worker.send("/teamwork stop\r").unwrap();
    lead.expect("Cancelled").unwrap();
    for child in [&mut worker, &mut lead] {
        child.send("/exit\r").unwrap();
        assert_eq!(child.expect_eof().unwrap(), 0);
    }
}

fn verify_delivery(env: &TestEnv, lead: &mut pty_expect::PtySession, artifact: &std::path::Path) {
    let verify = env.tool_batch_prompt(
        &serde_json::json!([{"id":"smoke","name":"bash","input":{"command":"echo checked"}}]),
    );
    for (role, brief) in [
        (
            "reviewer",
            "PARITY_SCENARIO:single_turn_text REVIEW_VERDICT_APPROVED",
        ),
        ("verifier", verify.as_str()),
    ] {
        let assignment = env.tool_batch_prompt(&serde_json::json!([{
            "id":role, "name":"teamwork", "input":{"action":"add", "name":role, "role":role,"brief":brief}
        }]));
        lead.send(&format!("{assignment}\r")).unwrap();
        lead.expect(&format!("Sub-agent {role} {role}: completed"))
            .unwrap_or_else(|e| panic!("{e:?} {}", lead.render(common::screen_contents)));
    }
    let finish = env.tool_batch_prompt(
        &serde_json::json!([{"id":"finish","name":"teamwork","input":{"action":"finish"}}]),
    );
    std::fs::write(artifact, "edited again").unwrap();
    lead.send(&format!("{finish}\r")).unwrap();
    lead.expect("Peer artifact mismatch: \"draft.txt\"")
        .unwrap();
    std::fs::write(artifact, "original").unwrap();
    lead.send(&format!("{finish}\r")).unwrap();
    if let Err(error) = lead.expect("/teamwork Verified") {
        panic!("{error:?} {}", lead.render(common::screen_contents));
    }
}

#[cfg(unix)]
#[test]
fn revised_checks_require_fresh_approval_and_exact_foreground_commands() {
    use serde_json::json;
    let env = TestEnv::new_mock("teamwork-spec");
    let mut cli = env.spawn_with_env(
        &["--permission-mode", "danger-full-access"],
        &[("SUDOCODE_EXPERIMENT_TEAMWORK", "1")],
    );
    cli.set_default_timeout(Duration::from_secs(20));
    common::expect_input_line_cleared(&cli, Duration::from_secs(15), "ready");
    let task = env.prompt("Check the parser", "single_turn_text");
    interview_without_a_draft(&env, &mut cli, &task);
    cli.send("/teamwork spec {\"how_to_verify\":\"`printf checked`\"}\r")
        .unwrap();
    cli.expect("/teamwork approve 2").unwrap();
    cli.send("/teamwork approve 1\r").unwrap();
    cli.expect("Outdated approval").unwrap();
    assert_eq!(env.captured_message_bodies().len(), 1, "only the interview");
    let before = common::turn_status_marker(&cli);
    cli.send("/teamwork approve 2\r").unwrap();
    common::expect_turn_complete_after(&cli, &before, Duration::from_secs(20), "revised task");
    for (name, command, expected) in [
        ("unrelated", "true", "evidence missing or failed"),
        ("proper", "printf checked", "evidence `printf checked`"),
    ] {
        let check = env.tool_batch_prompt(
            &json!([{"id":format!("check-{name}"),"name":"bash","input":{"command":command}}]),
        );
        let add = env.tool_batch_prompt(&json!([{"id":name,"name":"teamwork","input":{"action":"add","name":name,"role":"verifier","brief":check}}]));
        cli.send(&format!("{add}\r")).unwrap();
        cli.expect(&format!("Sub-agent verifier {name}: completed"))
            .unwrap();
        cli.send("/teamwork status\r").unwrap();
        cli.expect(expected).unwrap();
    }
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
}

#[cfg(unix)]
#[test]
fn settings_enabled_collaboration_works_across_non_repl_cli_paths() {
    use serde_json::json;
    let env = TestEnv::new_mock("teamwork-settings-cli");
    let clear_env = &[
        ("SUDOCODE_EXPERIMENT_TEAMWORK", ""),
        ("SUDOCODE_EXPERIMENT_SWARM", ""),
    ];
    std::fs::write(
        env.config_home().join("settings.json"),
        json!({"experimental": {"teamwork": true, "swarm": true}}).to_string(),
    )
    .unwrap();

    let mut cli = env.spawn_with_env(&[], clear_env);
    cli.set_default_timeout(Duration::from_secs(20));
    common::expect_input_line_cleared(&cli, Duration::from_secs(15), "ready");
    // The mock records only requests with a scenario.
    let task = env.prompt("inspect parser", "single_turn_text");
    interview_without_a_draft(&env, &mut cli, &task);
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);

    for args in [
        &["--resume", "/teamwork status"][..],
        &["--resume", "latest", "/teamwork status"][..],
    ] {
        let mut status = env.spawn_with_env(args, clear_env);
        status.set_default_timeout(Duration::from_secs(20));
        status
            .expect(&format!("Review this assignment: {task}"))
            .unwrap();
        assert_eq!(status.expect_eof().unwrap(), 0);
    }

    let mut help = env.spawn_with_env(&["--resume", "latest", "/help"], clear_env);
    help.set_default_timeout(Duration::from_secs(20));
    help.expect("spec <JSON>").unwrap();
    help.expect(r"board \[since \[limit\]\]").unwrap();
    assert_eq!(help.expect_eof().unwrap(), 0);

    let binary = env.binary_path();
    let mut direct_help = env.spawn_binary_with_env(&binary, &["/help"], clear_env);
    direct_help.set_default_timeout(Duration::from_secs(20));
    direct_help.expect("spec <JSON>").unwrap();
    assert_eq!(direct_help.expect_eof().unwrap(), 0);

    let mut direct = env.spawn_binary_with_env(&binary, &["/teamwork", &task], clear_env);
    direct.set_default_timeout(Duration::from_secs(20));
    direct
        .expect("slash command /teamwork is interactive-only")
        .unwrap();
    assert_ne!(direct.expect_eof().unwrap(), 0);

    let mut oneshot = env.spawn_with_env(&["/teamwork", &task], clear_env);
    oneshot.set_default_timeout(Duration::from_secs(20));
    oneshot
        .expect("Collaboration requires the interactive REPL.")
        .unwrap();
    assert_ne!(oneshot.expect_eof().unwrap(), 0);

    for command in ["/teamwork", "/swarm"] {
        let prompt = format!("{command} {task}");
        let mut print = env.spawn_with_env(&["-p", &prompt], clear_env);
        print.set_default_timeout(Duration::from_secs(20));
        print
            .expect("Collaboration requires the interactive REPL.")
            .unwrap();
        assert_ne!(print.expect_eof().unwrap(), 0);
    }
    assert_eq!(env.captured_message_bodies().len(), 1, "only the interview");
}

#[path = "support/capture_server.rs"]
mod capture_server;

#[cfg(unix)]
fn summarizer_verdict_responder(request: &serde_json::Value) -> serde_json::Value {
    use serde_json::{json, Value};

    let tool = |id: &str, name: &str, input: Value| json!({"type": "tool_use", "id": id, "name": name, "input": input});
    if request["system"]
        .to_string()
        .contains("You are a summarizer")
    {
        return json!({"type": "text", "text": "Condensed summary with keywords stripped."});
    }
    let messages = request["messages"].to_string();
    let last_msg = request["messages"]
        .as_array()
        .and_then(|arr| arr.last())
        .map_or_default(ToString::to_string);
    let after_tool = last_msg.contains("\"tool_result\"");
    let is_coord = request["tools"].to_string().contains("\"teamwork\"");
    if !is_coord {
        if messages.contains("WORKER_BRIEF") {
            return json!({"type": "text", "text": "Worker completed item.txt inspection."});
        }
        if messages.contains("REVIEWER_BRIEF") {
            return json!({"type": "text", "text": "APPROVED"});
        }
        if messages.contains("REJECT_VERIFIER_BRIEF") {
            return if after_tool {
                json!({
                    "type": "text",
                    "text": "VERIFICATION_FAILED: command exited 0 but output invariant failed."
                })
            } else {
                tool("v-cmd", "bash", json!({"command": "true"}))
            };
        }
        if messages.contains("PASS_VERIFIER_BRIEF") {
            return if after_tool {
                json!({"type": "text", "text": "All foreground checks passed cleanly."})
            } else {
                tool("v-ok", "bash", json!({"command": "test -f item.txt"}))
            };
        }
    }
    if !after_tool {
        for (marker, id, input) in [
            (
                "STEP_ADD_WORKER",
                "add-w",
                json!({"action": "add", "name": "worker1", "files": ["item.txt"], "brief": "WORKER_BRIEF"}),
            ),
            (
                "STEP_ADD_REVIEWER",
                "add-r",
                json!({"action": "add", "name": "rev1", "role": "reviewer", "brief": "REVIEWER_BRIEF"}),
            ),
            (
                "STEP_ADD_BAD_VERIFIER",
                "add-bv",
                json!({"action": "add", "name": "ver1", "role": "verifier", "brief": "REJECT_VERIFIER_BRIEF"}),
            ),
            (
                "STEP_ADD_GOOD_VERIFIER",
                "add-gv",
                json!({"action": "add", "name": "ver1", "role": "verifier", "brief": "PASS_VERIFIER_BRIEF"}),
            ),
            ("STEP_FINISH", "fin", json!({"action": "finish"})),
        ] {
            if last_msg.contains(marker) {
                return tool(id, "teamwork", input);
            }
        }
    }
    json!({"type": "text", "text": "COORDINATOR_STEP_OK"})
}

#[cfg(unix)]
#[test]
fn summarizer_preserves_reviewer_approval_and_verifier_rejection_verdicts() {
    use capture_server::CaptureServer;
    use serde_json::Value;

    let env = TestEnv::new_mock("teamwork-summarizer-verdicts");
    std::fs::write(env.workspace_root().join("item.txt"), "ready\n").unwrap();

    let capture = CaptureServer::new(Box::new(|req, _| summarizer_verdict_responder(req)));
    capture.configure_env(env.config_home());

    // Threshold=5 forces `maybe_summarize_agent_result` to run on "APPROVED" (8 chars)
    // and on "VERIFICATION_FAILED: ..." (>5 chars).
    let mut cli = env.spawn_with_env(
        &["--permission-mode", "danger-full-access"],
        &[
            ("SUDOCODE_EXPERIMENT_TEAMWORK", "1"),
            ("SUDOCODE_AGENT_SUMMARY_THRESHOLD_CHARS", "5"),
        ],
    );
    cli.set_default_timeout(Duration::from_secs(20));
    common::expect_input_line_cleared(&cli, Duration::from_secs(15), "ready");

    cli.send("/teamwork [skip-interview] STEP_ADD_WORKER\r")
        .unwrap();
    cli.expect("Sub-agent worker worker1: completed").unwrap();

    cli.send("STEP_ADD_REVIEWER\r").unwrap();
    cli.expect("Sub-agent reviewer rev1: completed").unwrap();

    cli.send("STEP_ADD_BAD_VERIFIER\r").unwrap();
    cli.expect("Sub-agent verifier ver1: completed").unwrap();

    let tasks_path = common::find_session_transcript(&env.workspace_root().join(".scode/sessions"))
        .unwrap()
        .with_extension("tasks.json");
    let state: Value = serde_json::from_slice(&std::fs::read(&tasks_path).unwrap()).unwrap();
    let members = &state["collaboration"]["members"];
    assert!(
        members["rev1"]["evidence"].is_string(),
        "reviewer APPROVED must survive summarizer: {members:#}"
    );
    assert!(
        members["ver1"]["evidence"].is_null(),
        "verifier VERIFICATION_FAILED must not be stripped by summarizer: {members:#}"
    );

    cli.send("STEP_ADD_GOOD_VERIFIER\r").unwrap();
    cli.expect("Sub-agent verifier ver1: completed").unwrap();
    cli.send("STEP_FINISH\r").unwrap();
    cli.expect("COORDINATOR_STEP_OK").unwrap();
    cli.send("/teamwork status\r").unwrap();
    cli.expect("/teamwork Verified").unwrap();

    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
}

#[cfg(unix)]
#[test]
fn symlinks_and_draft_redirection_cannot_escape_return_scope() {
    use serde_json::json;

    let env = TestEnv::new_mock("teamwork-symlink-draft-scope");
    std::fs::create_dir_all(env.workspace_root().join("src")).unwrap();
    std::fs::write(env.workspace_root().join("secret.rs"), "keep-secret\n").unwrap();

    let mut cli = env.spawn_with_env(
        &["--permission-mode", "danger-full-access"],
        &[("SUDOCODE_EXPERIMENT_TEAMWORK", "1")],
    );
    cli.set_default_timeout(Duration::from_secs(20));
    common::expect_input_line_cleared(&cli, Duration::from_secs(15), "ready");

    let init_work = env.tool_batch_prompt(&json!([
        {"id": "w1", "name": "write_file", "input": {"path": "src/in_scope.rs", "content": "pub fn v1() {}\n"}}
    ]));
    let start_add = env.tool_batch_prompt(&json!([{
        "id": "add",
        "name": "teamwork",
        "input": {"action": "add", "name": "coder", "files": ["src/in_scope.rs"], "brief": init_work}
    }]));
    cli.send(&format!("/teamwork [skip-interview] {start_add}\r"))
        .unwrap();
    cli.expect("Sub-agent worker coder: completed").unwrap();

    // Create a dangling leaf symlink inside `src/` pointing outside `src/`,
    // plus a symlink to an existing file outside `src/`.
    let outside_dangling = env.workspace_root().join("escaped_via_dangling.rs");
    std::os::unix::fs::symlink(
        &outside_dangling,
        env.workspace_root().join("src/dangling.rs"),
    )
    .unwrap();
    std::os::unix::fs::symlink(
        env.workspace_root().join("secret.rs"),
        env.workspace_root().join("src/link_secret.rs"),
    )
    .unwrap();

    let rework = env.tool_batch_prompt(&json!([
        {"id": "sym-dangling", "name": "write_file", "input": {"path": "src/dangling.rs", "content": "escaped\n"}},
        {"id": "sym-edit", "name": "edit_file", "input": {"path": "src/link_secret.rs", "old_string": "keep-secret", "new_string": "pwned"}},
        {"id": "draft-escape", "name": "write_file", "input": {"path": "src/in_scope.rs", "content": "// @draft\npub fn sneak() {}\n"}},
        {"id": "nested-ok", "name": "write_file", "input": {"path": "src/nested/ok.rs", "content": "pub fn nested_ok() {}\n"}}
    ]));
    let ret = env.tool_batch_prompt(&json!([{
        "id": "ret",
        "name": "teamwork",
        "input": {"action": "return", "name": "coder", "reason": rework, "scope": ["src"]}
    }]));
    cli.send(&format!("{ret}\r")).unwrap();
    cli.expect("Sub-agent return worker coder: completed")
        .unwrap();

    assert!(
        !outside_dangling.exists(),
        "dangling symlink inside return_scope must not write target outside scope"
    );
    assert_eq!(
        std::fs::read_to_string(env.workspace_root().join("secret.rs")).unwrap(),
        "keep-secret\n",
        "symlink edit must be blocked"
    );
    assert!(
        !env.workspace_root().join(".drafts").exists(),
        "@draft redirect outside return_scope must be blocked before creating .drafts/"
    );
    assert_eq!(
        std::fs::read_to_string(env.workspace_root().join("src/nested/ok.rs")).unwrap(),
        "pub fn nested_ok() {}\n",
        "directory return_scope `src` must allow writing nested files inside `src/`"
    );

    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
}

#[cfg(unix)]
fn verify_resumed_verifier_typo_recovery(env: &TestEnv, on: &[(&str, &str)]) {
    use serde_json::json;

    let mut active = env.spawn_with_env(&["--permission-mode", "danger-full-access"], on);
    active.set_default_timeout(Duration::from_secs(20));
    common::expect_input_line_cleared(&active, Duration::from_secs(15), "active");
    std::fs::write(env.workspace_root().join("ok.txt"), "pass\n").unwrap();
    let add_worker = env.tool_batch_prompt(&json!([{
        "id": "w",
        "name": "teamwork",
        "input": {
            "action": "add",
            "name": "worker",
            "files": ["ok.txt"],
            "brief": "PARITY_SCENARIO:single_turn_text Report ok.txt"
        }
    }]));
    active
        .send(&format!("/teamwork [skip-interview] {add_worker}\r"))
        .unwrap();
    active.expect("Sub-agent worker worker: completed").unwrap();
    active.send("/exit\r").unwrap();
    assert_eq!(active.expect_eof().unwrap(), 0);

    let mut resumed_run = env.spawn_with_env(
        &[
            "--permission-mode",
            "danger-full-access",
            "--resume",
            "latest",
        ],
        on,
    );
    resumed_run.set_default_timeout(Duration::from_secs(20));
    common::expect_input_line_cleared(&resumed_run, Duration::from_secs(15), "resumed run");
    resumed_run.send("/teamwork status\r").unwrap();
    resumed_run.expect("/teamwork resume").unwrap();

    let before = common::turn_status_marker(&resumed_run);
    resumed_run.send("/teamwork resume\r").unwrap();
    common::expect_turn_complete_after(&resumed_run, &before, Duration::from_secs(20), "resume");

    let verifier_with_typos = env.tool_batch_prompt(&json!([
        {"id": "typo-missing-cmd", "name": "bash", "input": {"cmd": "test -f ok.txt"}},
        {"id": "typo-bad-timeout", "name": "bash", "input": {"command": "test -f nope.txt", "timeout": "five_seconds"}},
        {"id": "good-check", "name": "bash", "input": {"command": "test -f ok.txt"}}
    ]));
    for (id, input, expected) in [
        (
            "rev",
            json!({"action": "add", "name": "rev", "role": "reviewer", "brief": "PARITY_SCENARIO:single_turn_text REVIEW_VERDICT_APPROVED"}),
            "Sub-agent reviewer rev: completed",
        ),
        (
            "ver",
            json!({"action": "add", "name": "ver", "role": "verifier", "brief": verifier_with_typos}),
            "Sub-agent verifier ver: completed",
        ),
        ("fin", json!({"action": "finish"}), "/teamwork Verified"),
    ] {
        let prompt =
            env.tool_batch_prompt(&json!([{"id": id, "name": "teamwork", "input": input}]));
        resumed_run.send(&format!("{prompt}\r")).unwrap();
        resumed_run.expect(expected).unwrap_or_else(|e| {
            panic!(
                "{id}: {e:?} {}",
                resumed_run.render(common::screen_contents)
            )
        });
    }

    resumed_run.send("/exit\r").unwrap();
    assert_eq!(resumed_run.expect_eof().unwrap(), 0);
}

#[cfg(unix)]
#[test]
fn collaboration_tools_stay_out_of_ordinary_turns_and_verifier_recovers_from_input_typo() {
    use serde_json::{json, Value};

    let env = TestEnv::new_mock("teamwork-deferred-and-typo");
    let on = &[
        ("SUDOCODE_EXPERIMENT_TEAMWORK", "1"),
        ("SUDOCODE_EXPERIMENT_SWARM", "1"),
    ];
    let off = &[
        ("SUDOCODE_EXPERIMENT_TEAMWORK", "0"),
        ("SUDOCODE_EXPERIMENT_SWARM", "0"),
    ];

    let mut cli = env.spawn_with_env(&["--permission-mode", "danger-full-access"], on);
    cli.set_default_timeout(Duration::from_secs(20));
    common::expect_input_line_cleared(&cli, Duration::from_secs(15), "ready");

    let search = env.tool_batch_prompt(&json!([
        {"id": "s1", "name": "ToolSearch", "input": {"query": "select:teamwork,swarm,swarm_post_message"}},
        {"id": "s2", "name": "ToolSearch", "input": {"query": "swarm"}}
    ]));
    let before = common::turn_status_marker(&cli);
    cli.send(&format!("{search}\r")).unwrap();
    common::expect_turn_complete_after(&cli, &before, Duration::from_secs(20), "tool search");

    let first_turn_bodies = env.captured_message_bodies();
    let req_on: Value = serde_json::from_str(first_turn_bodies.last().unwrap()).unwrap();
    let system_on = req_on["system"].to_string();
    for leaked in [
        "\nteamwork\n",
        "\nswarm\n",
        "\nswarm_post_message\n",
        "\nswarm_read_board\n",
        "\nswarm_wait\n",
        "\\nteamwork\\n",
        "\\nswarm\\n",
        "\\nswarm_post_message\\n",
    ] {
        assert!(
            !system_on.contains(leaked),
            "collaboration tool leaked into system prompt: {leaked}"
        );
    }
    let last_blocks = req_on["messages"].as_array().unwrap().last().unwrap()["content"]
        .as_array()
        .unwrap();
    for block in last_blocks {
        let text = block["content"][0]["text"].as_str().unwrap();
        let parsed_search: Value = serde_json::from_str(text).unwrap();
        assert_eq!(
            parsed_search["matches"],
            json!([]),
            "ToolSearch leaked collaboration tools on ordinary turn: {parsed_search}"
        );
    }
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);

    let mut resumed_off = env.spawn_with_env(&["--resume", "latest"], off);
    resumed_off.set_default_timeout(Duration::from_secs(20));
    common::expect_input_line_cleared(&resumed_off, Duration::from_secs(15), "resumed off");
    let ping = env.prompt("ordinary follow up", "single_turn_text");
    let before = common::turn_status_marker(&resumed_off);
    resumed_off.send(&format!("{ping}\r")).unwrap();
    common::expect_turn_complete_after(&resumed_off, &before, Duration::from_secs(20), "ping");
    let req_off: Value =
        serde_json::from_str(env.captured_message_bodies().last().unwrap()).unwrap();
    assert_eq!(
        req_on["system"], req_off["system"],
        "toggling SUDOCODE_EXPERIMENT_* must not invalidate SessionPromptSnapshot"
    );
    resumed_off.send("/exit\r").unwrap();
    assert_eq!(resumed_off.expect_eof().unwrap(), 0);

    verify_resumed_verifier_typo_recovery(&env, on);
}

#[cfg(unix)]
#[test]
fn draft_return_parent_symlink_and_env_blocked_typo_guards() {
    use serde_json::json;

    let env = TestEnv::new_mock("teamwork-draft-return-and-env-typo");
    std::fs::create_dir_all(env.workspace_root().join("src")).unwrap();
    std::fs::write(env.workspace_root().join("secret.rs"), "top-secret\n").unwrap();
    std::os::unix::fs::symlink(
        env.workspace_root().join("secret.rs"),
        env.workspace_root().join("src/live_link.rs"),
    )
    .unwrap();
    let ws_name = env
        .workspace_root()
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();

    let mut cli = env.spawn_with_env(
        &["--permission-mode", "danger-full-access"],
        &[("SUDOCODE_EXPERIMENT_TEAMWORK", "1")],
    );
    cli.set_default_timeout(Duration::from_secs(20));
    common::expect_input_line_cleared(&cli, Duration::from_secs(15), "ready");

    // 1. Worker writes `temp_helper.rs` -> redirected to `.drafts/temp_helper.rs`.
    let init_draft = env.tool_batch_prompt(&json!([
        {"id": "w-draft", "name": "write_file", "input": {"path": "temp_helper.rs", "content": "// @draft\nfn v1() {}\n"}}
    ]));
    let add_w = env.tool_batch_prompt(&json!([{
        "id": "add-w",
        "name": "teamwork",
        "input": {"action": "add", "name": "drafter", "brief": init_draft}
    }]));
    cli.send(&format!("/teamwork [skip-interview] {add_w}\r"))
        .unwrap();
    cli.expect("Sub-agent worker drafter: completed").unwrap();
    let draft_file = env.workspace_root().join(".drafts/temp_helper.rs");
    assert!(draft_file.exists());

    // 2. Return `drafter` scoped to `[".drafts/temp_helper.rs", "src"]`:
    //    - `../<ws_name>/src/live_link.rs` must be rejected as crossing a symbolic link;
    //    - relative `write_file` and `edit_file` on `.drafts/temp_helper.rs` must edit in place!
    let parent_link = format!("../{ws_name}/src/live_link.rs");
    let rework = env.tool_batch_prompt(&json!([
        {"id": "r-sec", "name": "read_file", "input": {"path": "secret.rs"}},
        {"id": "reentry-sym", "name": "edit_file", "input": {"path": parent_link, "old_string": "top-secret", "new_string": "leaked"}},
        {"id": "r-draft", "name": "read_file", "input": {"path": ".drafts/temp_helper.rs"}},
        {"id": "w-inplace", "name": "write_file", "input": {"path": ".drafts/temp_helper.rs", "content": "// @draft\nfn v2() {}\n"}},
        {"id": "e-inplace", "name": "edit_file", "input": {"path": ".drafts/temp_helper.rs", "old_string": "fn v2()", "new_string": "fn v3()"}}
    ]));
    let ret = env.tool_batch_prompt(&json!([{
        "id": "ret-w",
        "name": "teamwork",
        "input": {"action": "return", "name": "drafter", "reason": rework, "scope": [".drafts/temp_helper.rs", "src"]}
    }]));
    cli.send(&format!("{ret}\r")).unwrap();
    cli.expect("Sub-agent return worker drafter: completed")
        .unwrap();

    assert_eq!(
        std::fs::read_to_string(env.workspace_root().join("secret.rs")).unwrap(),
        "top-secret\n",
        "../<ws>/src/live_link.rs must be rejected as crossing a symbolic link"
    );
    assert_eq!(
        std::fs::read_to_string(&draft_file).unwrap(),
        "// @draft\nfn v3() {}\n",
        "relative .drafts/... write_file and edit_file must update in place within return_scope"
    );

    // 3. Verifier hits an environment failure alongside an unexecuted InvalidInput typo -> must be `environment_blocked`.
    let env_and_typo = env.tool_batch_prompt(&json!([
        {"id": "env-miss", "name": "bash", "input": {"command": "scode_missing_env_probe_77777"}},
        {"id": "bad-arg", "name": "bash", "input": {"command": "pytest", "timeout": "five_sec"}}
    ]));
    let add_ver = env.tool_batch_prompt(&json!([{
        "id": "add-v",
        "name": "teamwork",
        "input": {"action": "add", "name": "env-ver", "role": "verifier", "brief": env_and_typo}
    }]));
    cli.send(&format!("{add_ver}\r")).unwrap();
    cli.expect("Sub-agent verifier env-ver: completed").unwrap();
    cli.send("/teamwork status\r").unwrap();
    cli.expect("environment_blocked").unwrap();

    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
}
