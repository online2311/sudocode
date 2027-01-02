//! Historical controls survive disabling the experiments without restarting work.
mod common;
use common::TestEnv;
use std::time::Duration;

const OFF: &[(&str, &str)] = &[
    ("SUDOCODE_EXPERIMENT_TEAMWORK", "0"),
    ("SUDOCODE_EXPERIMENT_SWARM", "0"),
];
const TIMEOUT: Duration = Duration::from_secs(20);

#[test]
fn disabled_swarm_preserves_board_and_stops_without_a_turn() {
    let env = TestEnv::new_mock("disabled-swarm");
    let mut cli = env.spawn_with_env(&[], &[("SUDOCODE_EXPERIMENT_SWARM", "1")]);
    cli.set_default_timeout(TIMEOUT);
    common::expect_input_line_cleared(&cli, TIMEOUT, "ready");
    let task = env.tool_batch_prompt(&serde_json::json!([{
        "id":"post", "name":"swarm_post_message", "input":{"text":"archived message"}
    }, {
        "id":"second", "name":"swarm_post_message", "input":{"text":"next message"}
    }]));
    let before = common::turn_status_marker(&cli);
    cli.send(&format!("/swarm {task}\r")).unwrap();
    common::expect_turn_complete_after(&cli, &before, TIMEOUT, "board post");
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
    let requests = env.captured_message_bodies();
    assert_ne!(requests, Vec::<String>::new());

    let mut cli = env.spawn_with_env(&["--resume", "latest"], OFF);
    cli.set_default_timeout(TIMEOUT);
    common::expect_input_line_cleared(&cli, TIMEOUT, "resumed swarm");
    for args in ["resume", "-- stop", "stop now", "new work"] {
        cli.send(&format!("/swarm {args}\r")).unwrap();
        cli.expect("Unknown slash command: /swarm").unwrap();
    }
    cli.send("/swarm status\r").unwrap();
    cli.expect("/swarm Running").unwrap();
    cli.send("/swarm board\r").unwrap();
    cli.expect("#1 coordinator archived message").unwrap();
    cli.send("/swarm board 0 1\r").unwrap();
    cli.expect("#1 coordinator archived message").unwrap();
    cli.expect("Next: /swarm board 1 1").unwrap();
    cli.send("/swarm board 1 1\r").unwrap();
    cli.expect("#2 coordinator next message").unwrap();
    cli.expect("Board end #2").unwrap();
    cli.send("/swarm board 3\r").unwrap();
    cli.expect("Usage: /swarm board").unwrap();
    cli.send("/swarm stop\r").unwrap();
    cli.expect("/swarm Stopped").unwrap();
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);

    let mut report = env.spawn_with_env(&["--resume", "latest", "/swarm status"], OFF);
    report.expect("/swarm Stopped").unwrap();
    assert_eq!(report.expect_eof().unwrap(), 0);
    assert_eq!(env.captured_message_bodies(), requests);
}

#[test]
fn disabled_teamwork_cannot_approve_an_open_interview() {
    let env = TestEnv::new_mock("disabled-teamwork");
    let mut cli = env.spawn_with_env(&[], &[("SUDOCODE_EXPERIMENT_TEAMWORK", "1")]);
    cli.set_default_timeout(TIMEOUT);
    common::expect_input_line_cleared(&cli, TIMEOUT, "ready");
    cli.send("/teamwork review parser\r").unwrap();
    cli.expect("Review this assignment").unwrap();
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
    // The interview asked the model. Nothing after it does.
    let asked = env.model_request_count();

    let mut cli = env.spawn_with_env(&["--resume", "latest"], OFF);
    cli.set_default_timeout(TIMEOUT);
    common::expect_input_line_cleared(&cli, TIMEOUT, "resumed interview");
    for args in ["approve 1", "resume", "board", "[skip-interview] new task"] {
        cli.send(&format!("/teamwork {args}\r")).unwrap();
        cli.expect("Unknown slash command: /teamwork").unwrap();
    }
    cli.send("/teamwork status\r").unwrap();
    cli.expect(r"Review this assignment:\s+review parser")
        .unwrap();
    cli.send("/teamwork stop\r").unwrap();
    cli.expect("/teamwork Stopped").unwrap();
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
    assert_eq!(env.model_request_count(), asked);
}

#[test]
fn unknown_task_version_preserves_the_collaboration_snapshot() {
    let env = TestEnv::new_mock("future-collaboration");
    let mut cli = env.spawn_with_env(&[], &[("SUDOCODE_EXPERIMENT_TEAMWORK", "1")]);
    cli.set_default_timeout(TIMEOUT);
    common::expect_input_line_cleared(&cli, TIMEOUT, "ready");
    cli.send("/teamwork inspect parser\r").unwrap();
    cli.expect("Review this assignment").unwrap();
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
    let asked = env.model_request_count();
    let path = common::find_session_transcript(&env.workspace_root().join(".scode/sessions"))
        .unwrap()
        .with_extension("tasks.json");
    let mut state: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(state["version"], 2);
    state["version"] = 99.into();
    state["collaboration"]["future"] = true.into();
    let snapshot = serde_json::to_vec(&state).unwrap();
    std::fs::write(&path, &snapshot).unwrap();
    let mut resumed = env.spawn_with_env(&["--resume", "latest", "/teamwork stop"], OFF);
    resumed.set_default_timeout(TIMEOUT);
    resumed
        .expect("Unsupported session task version 99")
        .unwrap();
    assert_ne!(resumed.expect_eof().unwrap(), 0);
    assert_eq!(std::fs::read(path).unwrap(), snapshot);
    assert_eq!(env.model_request_count(), asked);
}

#[test]
fn disabled_experiments_leave_same_named_skills_callable() {
    let env = TestEnv::new_mock("collaboration-skills");
    for name in ["teamwork", "swarm"] {
        let dir = env.workspace_root().join(".agents/skills").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: Local probe\n---\nTest {name} skill\n"),
        )
        .unwrap();
    }
    let mut cli = env.spawn_with_env(&[], OFF);
    cli.set_default_timeout(TIMEOUT);
    common::expect_input_line_cleared(&cli, TIMEOUT, "ready");
    for name in ["teamwork", "swarm"] {
        cli.send(&format!("/{name} stop\r")).unwrap();
        cli.expect(&format!("No /{name} run")).unwrap();
        let task = env.prompt("status", "single_turn_text");
        let before = common::turn_status_marker(&cli);
        cli.send(&format!("/skills {name} {task}\r")).unwrap();
        common::expect_turn_complete_after(&cli, &before, TIMEOUT, name);
        let requests = env.captured_message_bodies();
        assert!(requests.last().unwrap().contains(&format!("${name} ")));
    }
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
}
