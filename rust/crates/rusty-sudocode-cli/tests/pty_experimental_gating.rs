//! End-to-end PTY verification for experimental command gating, mid-turn peer
//! cancellation, collaboration queue isolation, and `-p run ...` CLI parsing.

mod common;
#[path = "support/node_home.rs"]
mod node_home;

use common::TestEnv;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(20);
const OFF: &[(&str, &str)] = &[
    ("SUDOCODE_EXPERIMENT_TEAMWORK", "0"),
    ("SUDOCODE_EXPERIMENT_SWARM", "0"),
    ("SUDOCODE_EXPERIMENT_GRILL_ME", "0"),
];

#[test]
fn disabled_collaboration_rejects_swarm_abandon_and_preserves_archived_controls() {
    let env = TestEnv::new_mock("experimental-gating-disabled");
    let mut cli = env.spawn_with_env(&[], OFF);
    cli.set_default_timeout(TIMEOUT);
    common::expect_input_line_cleared(&cli, TIMEOUT, "ready");

    for (cmd, unknown) in [
        ("/swarm abandon", "Unknown slash command: /swarm"),
        ("/swarm new work", "Unknown slash command: /swarm"),
        ("/teamwork board", "Unknown slash command: /teamwork"),
        ("/teamwork new work", "Unknown slash command: /teamwork"),
        ("/grill-me plan", "Unknown slash command: /grill-me"),
    ] {
        cli.send(&format!("{cmd}\r")).unwrap();
        cli.expect(unknown)
            .unwrap_or_else(|e| panic!("{cmd}: {e:?}\n{}", cli.render(common::screen_contents)));
    }

    // Historical read/stop controls and `/teamwork abandon` remain accessible without model turns.
    for (cmd, expected) in [
        ("/teamwork status", "No /teamwork run"),
        ("/teamwork stop", "No /teamwork run"),
        ("/teamwork abandon", "No /teamwork run"),
        ("/swarm status", "No /swarm run"),
        ("/swarm stop", "No /swarm run"),
        ("/swarm board", "No /swarm run"),
    ] {
        cli.send(&format!("{cmd}\r")).unwrap();
        cli.expect(expected)
            .unwrap_or_else(|e| panic!("{cmd}: {e:?}\n{}", cli.render(common::screen_contents)));
    }

    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
    assert_eq!(env.captured_message_bodies(), Vec::<String>::new());
}

#[test]
fn mid_turn_teamwork_stop_delivers_peer_cancellation_without_dropping_message() {
    let env = TestEnv::new_mock("peer-mid-turn-stop");
    std::fs::write(env.workspace_root().join("notes.txt"), "context\n").unwrap();
    let flags = [("SUDOCODE_EXPERIMENT_TEAMWORK", "1")];

    node_home::pin_agent_name(env.workspace_root(), "author");
    let mut author = env.spawn_with_env(&["--permission-mode", "danger-full-access"], &flags);
    author.set_default_timeout(TIMEOUT);
    common::expect_input_line_cleared(&author, TIMEOUT, "author ready");

    node_home::pin_agent_name(env.workspace_root(), "lead");
    let mut lead = env.spawn_with_env(&["--permission-mode", "danger-full-access"], &flags);
    lead.set_default_timeout(TIMEOUT);
    common::expect_input_line_cleared(&lead, TIMEOUT, "lead ready");

    let task = env.prompt("Coordinate parser split", "single_turn_text");
    lead.send(&format!(
        "/teamwork [skip-interview] --peer author {task}\r"
    ))
    .unwrap();
    lead.expect("Peer event sent").unwrap();
    author
        .expect("/teamwork accept or /teamwork decline")
        .unwrap();

    // Hold lead inside an active turn so `SessionEngine::session` is locked.
    let gate = env.workspace_root().join("release-lead-turn");
    let ready = env.workspace_root().join("release-lead-turn.ready");
    let held = env.tool_batch_prompt(&json!([{
        "id": "hold-lead",
        "name": "read_file",
        "stream_wait_for": gate,
        "input": {"path": "notes.txt"}
    }]));
    let turn = common::turn_status_marker(&lead);
    lead.send(&format!("{held}\r")).unwrap();
    let deadline = Instant::now() + TIMEOUT;
    while !ready.exists() {
        assert!(Instant::now() < deadline, "lead turn did not reach gate");
        std::thread::sleep(Duration::from_millis(20));
    }

    // Issue `/teamwork stop` (`TurnPolicy::Now`) while lead's turn holds `self.session`.
    lead.send("/teamwork stop\r").unwrap();
    lead.expect("Cancelling").unwrap_or_else(|e| {
        panic!(
            "stop status lost: {e:?}\n{}",
            lead.render(common::screen_contents)
        )
    });
    lead.expect("Peer event sent").unwrap_or_else(|e| {
        panic!(
            "peer cancel not sent mid-turn: {e:?}\n{}",
            lead.render(common::screen_contents)
        )
    });
    author
        .expect("Peer requests cancellation")
        .unwrap_or_else(|e| {
            panic!(
                "author did not receive mid-turn cancel: {e:?}\n{}",
                author.render(common::screen_contents)
            )
        });
    assert!(!gate.exists(), "cancel must deliver before turn finishes");

    std::fs::write(&gate, "go").unwrap();
    common::expect_turn_complete_after(&lead, &turn, TIMEOUT, "held lead turn finished");

    author.send("/teamwork stop\r").unwrap();
    lead.expect("Cancelled").unwrap();

    for cli in [&mut author, &mut lead] {
        cli.send("/exit\r").unwrap();
        assert_eq!(cli.expect_eof().unwrap(), 0);
    }
}

#[test]
fn collaboration_dispatch_prompt_stays_isolated_from_queued_chat() {
    let env = TestEnv::new_mock("collaboration-queue-isolation");
    let mut cli = env.spawn_with_env(
        &["--permission-mode", "danger-full-access"],
        &[
            ("SUDOCODE_EXPERIMENT_SWARM", "1"),
            ("SUDOCODE_INTERRUPT_QUEUE_MODE", "queue"),
        ],
    );
    cli.set_default_timeout(TIMEOUT);
    common::expect_input_line_cleared(&cli, TIMEOUT, "ready");

    let gate = env.workspace_root().join("release-initial");
    let ready = env.workspace_root().join("release-initial.ready");
    let held = env.tool_batch_prompt(&json!([{
        "id": "hold-initial",
        "name": "bash",
        "stream_wait_for": gate,
        "input": {"command": "echo initial-done"}
    }]));
    cli.send(&format!("{held}\r")).unwrap();
    let deadline = Instant::now() + TIMEOUT;
    while !ready.exists() {
        assert!(Instant::now() < deadline, "initial turn did not reach gate");
        std::thread::sleep(Duration::from_millis(20));
    }

    // Queue `/swarm ...` followed by a normal queued user message (Tab queues).
    let swarm_task = env.prompt("COORDINATOR_ISOLATED_SLICE", "single_turn_text");
    cli.send(&format!("/swarm {swarm_task}\r")).unwrap();
    cli.expect("queued: /swarm").unwrap();

    let followup = env.prompt("TRAILING_USER_CHAT_MESSAGE", "single_turn_text");
    cli.send(&format!("{followup}\t")).unwrap();
    cli.expect("TRAILING_USER_CHAT_MESSAGE").unwrap();

    std::fs::write(&gate, "go").unwrap();
    cli.expect("/swarm Running").unwrap();
    // Wait until all 4 requests (2 for held tool turn + 1 for swarm + 1 for trailing chat) arrive.
    let deadline = Instant::now() + TIMEOUT;
    while env.captured_message_bodies().len() < 4 {
        assert!(
            Instant::now() < deadline,
            "expected 4 model requests, got {}",
            env.captured_message_bodies().len()
        );
        std::thread::sleep(Duration::from_millis(30));
    }
    common::expect_input_line_cleared(&cli, TIMEOUT, "all queued turns complete");

    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);

    let bodies = env.captured_message_bodies();
    let coord_req = bodies
        .iter()
        .find(|b| b.contains("COORDINATOR_ISOLATED_SLICE"))
        .expect("coordinator dispatch request");
    assert!(
        !coord_req.contains("TRAILING_USER_CHAT_MESSAGE"),
        "queued user chat must not batch-merge into the dispatched collaboration prompt:\n{coord_req}"
    );
    let coord_idx = bodies
        .iter()
        .position(|b| b.contains("COORDINATOR_ISOLATED_SLICE"))
        .unwrap();
    let trailing_idx = bodies
        .iter()
        .position(|b| b.contains("TRAILING_USER_CHAT_MESSAGE"))
        .unwrap();
    assert!(
        coord_idx < trailing_idx,
        "collaboration command queued before chat must dispatch first ({coord_idx} vs {trailing_idx})"
    );
}

#[test]
fn print_mode_unquoted_run_prompt_and_run_subcommand_help() {
    let env = TestEnv::new_mock("print-unquoted-run");

    // 1. Unquoted `scode -p run the tests ...` parses as a headless prompt, not `Cmd::Run`.
    let marker = env.prompt("suite", "single_turn_text");
    let mut cli = env.spawn(&["-p", "run", "the", "tests", &marker]);
    assert_eq!(cli.expect_eof().unwrap(), 0);
    let bodies = env.captured_message_bodies();
    assert_eq!(bodies.len(), 1);
    assert!(
        bodies[0].contains(&format!("run the tests {marker}")),
        "expected unquoted `-p run the tests` in prompt body:\n{}",
        bodies[0]
    );

    // 2. `-p run stats ...` also parses as a headless prompt under CR-32.
    let stats_marker = env.prompt("suite", "single_turn_text");
    let mut run_stats_prompt = env.spawn(&["-p", "run", "stats", &stats_marker]);
    assert_eq!(run_stats_prompt.expect_eof().unwrap(), 0);
    let bodies = env.captured_message_bodies();
    assert_eq!(bodies.len(), 2);
    assert!(
        bodies[1].contains(&format!("run stats {stats_marker}")),
        "expected unquoted `-p run stats` in prompt body:\n{}",
        bodies[1]
    );

    // 3. Unquoted non-headless `scode run the tests ...` also parses as a prompt.
    let prompt_marker = env.prompt("suite", "single_turn_text");
    let mut one_shot = env.spawn(&["run", "the", "tests", &prompt_marker]);
    assert_eq!(one_shot.expect_eof().unwrap(), 0);
    let bodies = env.captured_message_bodies();
    assert_eq!(bodies.len(), 3);
    assert!(
        bodies[2].contains(&format!("run the tests {prompt_marker}")),
        "expected unquoted `run the tests` in prompt body:\n{}",
        bodies[2]
    );

    // 4. Genuine `-p` + subcommand (e.g. `cache stats`) is still rejected.
    let mut bad = env.spawn(&["-p", "cache", "stats"]);
    bad.expect("-p cannot be combined with a subcommand")
        .unwrap();
    assert_ne!(bad.expect_eof().unwrap(), 0);

    // 5. `scode run --help --output-format json` emits structured JSON local help.
    let mut help = env.spawn(&["run", "--help", "--output-format", "json"]);
    help.expect("\"topic\": \"run\"").unwrap();
    assert_eq!(help.expect_eof().unwrap(), 0);
    let parsed: Value = serde_json::from_str(
        help.render(common::screen_contents)
            .trim()
            .trim_matches(|c: char| c != '{' && c != '}'),
    )
    .expect("structured JSON help output");
    assert_eq!(parsed["kind"], "help");
    assert_eq!(parsed["command"], "run");
}

#[test]
fn double_slash_collaboration_and_piped_prompt_subcommand_validation() {
    use std::io::Write as _;
    use std::process::{Command, Stdio};

    let env = TestEnv::new_mock("double-slash-and-piped-prompt");
    let enabled = [
        ("SUDOCODE_EXPERIMENT_TEAMWORK", "1"),
        ("SUDOCODE_EXPERIMENT_SWARM", "1"),
        ("SUDOCODE_EXPERIMENT_GRILL_ME", "1"),
    ];

    // 1. Multi-slash `//teamwork ...` and `//swarm ...` must not parse as collaboration commands.
    let mut cli = env.spawn_with_env(&[], &enabled);
    cli.set_default_timeout(TIMEOUT);
    common::expect_input_line_cleared(&cli, TIMEOUT, "ready");
    for (line, expected) in [
        (
            "//teamwork pasted comment",
            "Unknown slash command: /teamwork",
        ),
        ("//swarm pasted comment", "Unknown slash command: /swarm"),
    ] {
        cli.send(&format!("{line}\r")).unwrap();
        cli.expect(expected)
            .unwrap_or_else(|e| panic!("{line}: {e:?}\n{}", cli.render(common::screen_contents)));
    }
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
    assert_eq!(env.captured_message_bodies(), Vec::<String>::new());

    // 2. Piping `/teamwork` or `/grill-me` into `scode --dangerously-skip-permissions prompt ""` or `"   "`
    //    must be rejected after merging stdin without starting a non-interactive session turn.
    let bin = common::scode_bin();
    let isolated_home = env.workspace_root().join("isolated-home");
    std::fs::create_dir_all(&isolated_home).unwrap();
    for arg in ["", "   "] {
        for (piped, expected_err) in [
            (
                "/teamwork [skip-interview] should fail\n",
                "Collaboration requires the interactive REPL.",
            ),
            (
                "/grill-me should fail\n",
                "requires an interactive terminal",
            ),
        ] {
            let mut child = Command::new(&bin)
                .current_dir(env.workspace_root())
                .env("HOME", &isolated_home)
                .env("USERPROFILE", &isolated_home)
                .env("SUDO_CODE_CONFIG_HOME", env.config_home())
                .env_remove("SCODE_GLOBAL_CONFIG_DIR")
                .env_remove("SCODE_PROJECT_CONFIG_DIR")
                .env_remove("SUDOCODE_PLAN_FILE")
                .env_remove("CODEX_HOME")
                .env("SUDOCODE_EXPERIMENT_TEAMWORK", "1")
                .env("SUDOCODE_EXPERIMENT_GRILL_ME", "1")
                .args(["--dangerously-skip-permissions", "prompt", arg])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn scode prompt with piped stdin");
            child
                .stdin
                .take()
                .unwrap()
                .write_all(piped.as_bytes())
                .unwrap();
            let output = child.wait_with_output().unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                !output.status.success(),
                "expected failure for arg={arg:?} piped={piped:?}, stdout={}, stderr={stderr}",
                String::from_utf8_lossy(&output.stdout)
            );
            assert!(
                stderr.contains(expected_err),
                "expected {expected_err:?} in stderr for arg={arg:?}: {stderr}"
            );
        }
    }
    assert_eq!(env.captured_message_bodies(), Vec::<String>::new());
}
