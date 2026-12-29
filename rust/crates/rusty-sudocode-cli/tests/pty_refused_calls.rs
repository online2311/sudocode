//! What the user and an agent see of a call that may not run.
mod common;
#[path = "support/team.rs"]
mod team;

use common::TestEnv;
use serde_json::{json, Value};
use std::time::Duration;
use team::{exit, Team};

const TIMEOUT: Duration = Duration::from_secs(20);
const START: &str = "PARITY_SCENARIO:single_turn_text start";

/// What the model was told about its call `id`.
fn result(team: &Team, id: &str) -> String {
    let bodies = team.env.captured_message_bodies();
    let bodies = bodies
        .iter()
        .map(|body| serde_json::from_str::<Value>(body).unwrap());
    let messages = bodies.flat_map(|body| body["messages"].as_array().cloned().unwrap_or_default());
    let blocks = messages.flat_map(|m| m["content"].as_array().cloned().unwrap_or_default());
    let mut results = blocks.filter(|block| block["tool_use_id"] == id);
    results.next().unwrap_or_else(|| panic!("{id}")).to_string()
}

/// The members ask before they run a command.
fn start(name: &str, tool: &'static str) -> Team {
    let mut team = Team::start(TestEnv::new_mock(name), tool, START);
    team.cli.send("/permissions workspace-write\r").unwrap();
    team.expect("Permissions updated", "workspace-write");
    common::expect_input_line_cleared(&team.cli, TIMEOUT, "ready for the next line");
    team
}

#[test]
fn leaving_the_approval_of_a_member_says_what_was_refused() {
    let mut team = start("refused-leave", "swarm");
    for (name, key) in [("esc", "\x1b"), ("ctrl-c", "\x03")] {
        let command = format!("touch {name}.txt\n# \u{202e}hidden {}", "x".repeat(200));
        let brief = team.env.tool_batch_prompt(&json!([
            {"id": name, "name": "bash", "input": {"command": command}}
        ]));
        team.submit(&json!({"action": "add", "name": name, "brief": brief}));
        common::expect_question(&team.cli, "Allow this tool call?", TIMEOUT);
        team.cli.send(key).unwrap();
        let notice =
            format!("Not approved · {name} · command touch {name}.txt # \\u{{202e}}hidden xxx");
        common::expect_screen(
            &team.cli,
            |_| team.shows(&notice) == 1 && team.shows("x…") >= 1,
            TIMEOUT,
            &notice,
        );
        team.wait_for_status(name, "waiting");
        let told = result(&team, name);
        assert!(
            told.contains("The user did not approve this call"),
            "{told}"
        );
        assert!(told.contains("Do not try it again."), "{told}");
        assert!(!team
            .env
            .workspace_root()
            .join(format!("{name}.txt"))
            .exists());
        common::expect_input_line_cleared(&team.cli, TIMEOUT, "ready for the next line");
    }
    exit(team.cli);
}

/// Nobody answers here, so a question would keep the turn from ending.
#[test]
fn a_call_that_the_coordinator_may_not_make_asks_nobody() {
    for tool in ["teamwork", "swarm"] {
        let mut team = start(&format!("refused-{tool}"), tool);
        let line = team.env.tool_batch_prompt(&json!([
            {"id": "direct", "name": "bash", "input": {"command": "touch direct.txt"}}
        ]));
        team.turn(&line);
        let told = result(&team, "direct");
        assert!(
            told.contains("Coordinator cannot use bash. Delegate to a member."),
            "{told}"
        );
        assert!(told.contains("[failure_kind=policy_denied]"), "{told}");
        assert!(!team.env.workspace_root().join("direct.txt").exists());
        exit(team.cli);
    }
}

#[test]
fn a_call_that_the_role_of_a_member_rules_out_asks_nobody() {
    let mut team = start("refused-role", "swarm");
    let brief = team.runs("touch role.txt");
    team.add("critic", "reviewer", &brief, "completed");
    let told = result(&team, "run");
    assert!(
        told.contains("tool `bash` is not enabled for this sub-agent"),
        "{told}"
    );
    assert!(!team.env.workspace_root().join("role.txt").exists());
    exit(team.cli);
}

/// Esc also ends the turn here, and the notice still says what else it refused.
#[test]
fn stopping_a_turn_names_the_call_of_a_member_that_it_refuses() {
    let mut team = start("refused-turn", "swarm");
    let brief = team.runs("touch turn.txt");
    team.submit(&json!({"action": "add", "name": "builder", "brief": brief}));
    common::expect_question(&team.cli, "Allow this tool call?", TIMEOUT);
    let pid = team.member("builder")["agent_id"].clone();
    let wait = json!([{"id": "wait", "name": "pid_output", "input": {"pid": pid, "block": true}}]);
    let line = team.env.tool_batch_prompt(&wait);
    team.cli.send(&format!("{line}\r")).unwrap();
    team.expect("Running PidOutput", "the turn");
    common::expect_question(&team.cli, "Allow this tool call?", TIMEOUT);
    team.cli.send("\x1b").unwrap();
    let notice = "Not approved · builder · command touch turn.txt";
    common::expect_screen(&team.cli, |_| team.shows(notice) == 1, TIMEOUT, notice);
    team.wait_for_status("builder", "waiting");
    assert!(result(&team, "run").contains("The user did not approve this call"));
    assert!(!team.env.workspace_root().join("turn.txt").exists());
    exit(team.cli);
}
