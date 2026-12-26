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
            cli.send("/teamwork replacement task\r").unwrap();
            cli.expect("Review this assignment").unwrap();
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
    assert_eq!(env.captured_message_bodies(), Vec::<String>::new());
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
    owner.send("/teamwork replacement\r").unwrap();
    owner.expect("Review this assignment").unwrap();
    owner.send("/exit\r").unwrap();
    assert_eq!(owner.expect_eof().unwrap(), 0);
    assert_eq!(env.captured_message_bodies(), Vec::<String>::new());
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
    cli.send(&format!("/teamwork {task}\r")).unwrap();
    cli.expect("Review this assignment").unwrap();
    assert_eq!(env.captured_message_bodies(), Vec::<String>::new());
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
    cli.send(&format!("/teamwork {task}\r")).unwrap();
    cli.expect("Review this assignment").unwrap();
    cli.send("/teamwork spec {\"how_to_verify\":\"`printf checked`\"}\r")
        .unwrap();
    cli.expect("/teamwork approve 2").unwrap();
    cli.send("/teamwork approve 1\r").unwrap();
    cli.expect("Outdated approval").unwrap();
    assert_eq!(env.captured_message_bodies(), Vec::<String>::new());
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
    cli.send("/teamwork inspect parser\r").unwrap();
    cli.expect("Review this assignment").unwrap();
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);

    for args in [
        &["--resume", "/teamwork status"][..],
        &["--resume", "latest", "/teamwork status"][..],
    ] {
        let mut status = env.spawn_with_env(args, clear_env);
        status.set_default_timeout(Duration::from_secs(20));
        status
            .expect("Review this assignment: inspect parser")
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

    let mut direct = env.spawn_binary_with_env(&binary, &["/teamwork", "inspect"], clear_env);
    direct.set_default_timeout(Duration::from_secs(20));
    direct
        .expect("slash command /teamwork is interactive-only")
        .unwrap();
    assert_ne!(direct.expect_eof().unwrap(), 0);

    let mut oneshot = env.spawn_with_env(&["/teamwork", "inspect"], clear_env);
    oneshot.set_default_timeout(Duration::from_secs(20));
    oneshot
        .expect("Collaboration requires the interactive REPL.")
        .unwrap();
    assert_ne!(oneshot.expect_eof().unwrap(), 0);

    for prompt in ["/teamwork inspect", "/swarm inspect"] {
        let mut print = env.spawn_with_env(&["-p", prompt], clear_env);
        print.set_default_timeout(Duration::from_secs(20));
        print
            .expect("Collaboration requires the interactive REPL.")
            .unwrap();
        assert_ne!(print.expect_eof().unwrap(), 0);
    }
    assert_eq!(env.captured_message_bodies(), Vec::<String>::new());
}
