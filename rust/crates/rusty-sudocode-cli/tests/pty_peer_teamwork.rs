//! End-to-end PTY verification for `--peer` Teamwork contracts and cancelled incoming offers.
mod common;
#[path = "support/node_home.rs"]
mod node_home;

use common::TestEnv;
use serde_json::json;
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(20);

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

#[test]
fn peer_cancelled_before_accept_blocks_approve_and_stops_cleanly() {
    let env = TestEnv::new_mock("peer-cancel-before-accept");
    let flags = [("SUDOCODE_EXPERIMENT_TEAMWORK", "1")];

    node_home::pin_agent_name(env.workspace_root(), "author");
    let mut author = env.spawn_with_env(&[], &flags);
    author.set_default_timeout(TIMEOUT);
    common::expect_input_line_cleared(&author, TIMEOUT, "author ready");

    node_home::pin_agent_name(env.workspace_root(), "lead");
    let mut lead = env.spawn_with_env(&[], &flags);
    lead.set_default_timeout(TIMEOUT);
    common::expect_input_line_cleared(&lead, TIMEOUT, "lead ready");

    let task = env.prompt("Write peer report", "single_turn_text");
    lead.send(&format!(
        "/teamwork [skip-interview] --peer author {task}\r"
    ))
    .unwrap();
    lead.expect("Peer event sent").unwrap();
    author
        .expect("/teamwork accept or /teamwork decline")
        .unwrap();

    // Cancel before author accepts.
    lead.send("/teamwork stop\r").unwrap();
    lead.expect("Cancelling").unwrap();
    author.expect("Peer requests cancellation").unwrap();

    // Status must guide to `/teamwork stop` and never suggest `/teamwork approve`.
    author.send("/teamwork status\r").unwrap();
    author
        .expect("Peer requested cancellation. Use /teamwork stop to acknowledge.")
        .unwrap_or_else(|e| panic!("status: {e:?} {}", author.render(common::screen_contents)));
    assert!(
        !author
            .render(common::screen_contents)
            .contains("/teamwork approve"),
        "cancelled incoming offer must not suggest /teamwork approve"
    );

    // `/teamwork approve` and `/teamwork approve 1` must be rejected without starting a turn.
    for cmd in ["/teamwork approve", "/teamwork approve 1"] {
        author.send(&format!("{cmd}\r")).unwrap();
        author
            .expect("Peer requested cancellation. Use /teamwork stop to acknowledge.")
            .unwrap_or_else(|e| panic!("{cmd}: {e:?} {}", author.render(common::screen_contents)));
    }
    assert_eq!(env.captured_message_bodies(), Vec::<String>::new());

    author.send("/teamwork stop\r").unwrap();
    lead.expect("Cancelled").unwrap();

    for cli in [&mut author, &mut lead] {
        cli.send("/exit\r").unwrap();
        assert_eq!(cli.expect_eof().unwrap(), 0);
    }
}

#[test]
fn peer_confirmed_delivery_passes_files_and_git_diff_to_reviewer_and_verifier() {
    let env = TestEnv::new_mock("peer-contract-files-diff");
    git(&env, &["init"]);
    let artifact = env.workspace_root().join("draft.txt");
    std::fs::write(&artifact, "baseline\n").unwrap();
    git(&env, &["add", "draft.txt"]);
    git(&env, &["commit", "-m", "base"]);
    git(
        &env,
        &["remote", "add", "origin", "https://github.com/Org/Repo.git"],
    );

    let flags = [("SUDOCODE_EXPERIMENT_TEAMWORK", "1")];
    node_home::pin_agent_name(env.workspace_root(), "author");
    let mut author = env.spawn_with_env(&["--permission-mode", "danger-full-access"], &flags);
    author.set_default_timeout(TIMEOUT);
    common::expect_input_line_cleared(&author, TIMEOUT, "author ready");

    node_home::pin_agent_name(env.workspace_root(), "lead");
    let mut lead = env.spawn_with_env(&["--permission-mode", "danger-full-access"], &flags);
    lead.set_default_timeout(TIMEOUT);
    common::expect_input_line_cleared(&lead, TIMEOUT, "lead ready");

    let task = env.prompt("Update draft.txt", "single_turn_text");
    lead.send(&format!(
        "/teamwork [skip-interview] --peer author {task}\r"
    ))
    .unwrap();
    lead.expect("Peer event sent").unwrap();
    author
        .expect("/teamwork accept or /teamwork decline")
        .unwrap();

    let before = common::turn_status_marker(&author);
    author.send("/teamwork accept\r").unwrap();
    common::expect_turn_complete_after(&author, &before, TIMEOUT, "author accept");
    lead.expect("Accepted").unwrap();

    std::fs::write(&artifact, "baseline\npeer-delivered-line\n").unwrap();
    let add_writer = env.tool_batch_prompt(&json!([{
        "id": "w",
        "name": "teamwork",
        "input": {
            "action": "add",
            "name": "writer",
            "files": ["draft.txt"],
            "brief": "PARITY_SCENARIO:single_turn_text Report draft.txt"
        }
    }]));
    author.send(&format!("{add_writer}\r")).unwrap();
    author.expect("Sub-agent worker writer: completed").unwrap();
    author.send("/teamwork deliver draft updated\r").unwrap();
    lead.expect("/teamwork confirm").unwrap();

    let before = common::turn_status_marker(&lead);
    lead.send("/teamwork confirm\r").unwrap();
    common::expect_turn_complete_after(&lead, &before, TIMEOUT, "lead confirm");

    let start_idx = env.captured_message_bodies().len();
    let verify_cmd = env.tool_batch_prompt(&json!([{
        "id": "chk",
        "name": "bash",
        "input": {"command": "grep -q peer-delivered-line draft.txt"}
    }]));
    for (role, brief) in [
        (
            "reviewer",
            "PARITY_SCENARIO:single_turn_text REVIEW_VERDICT_APPROVED",
        ),
        ("verifier", verify_cmd.as_str()),
    ] {
        let add = env.tool_batch_prompt(&json!([{
            "id": role,
            "name": "teamwork",
            "input": {"action": "add", "name": role, "role": role, "brief": brief}
        }]));
        lead.send(&format!("{add}\r")).unwrap();
        lead.expect(&format!("Sub-agent {role} {role}: completed"))
            .unwrap();
    }

    let bodies = env.captured_message_bodies();
    let check_bodies = bodies[start_idx..].join("\n");
    assert!(
        check_bodies
            .matches(r#"Files to check: [\"draft.txt\"]"#)
            .count()
            >= 2,
        "both reviewer and verifier contracts must list peer deliverables: {check_bodies}"
    );
    assert!(
        check_bodies.contains("+peer-delivered-line"),
        "reviewer contract must include uncommitted peer Git diff: {check_bodies}"
    );

    let finish = env.tool_batch_prompt(&json!([{
        "id": "fin",
        "name": "teamwork",
        "input": {"action": "finish"}
    }]));
    lead.send(&format!("{finish}\r")).unwrap();
    lead.expect("/teamwork Verified").unwrap();

    for cli in [&mut author, &mut lead] {
        cli.send("/exit\r").unwrap();
        assert_eq!(cli.expect_eof().unwrap(), 0);
    }
}
