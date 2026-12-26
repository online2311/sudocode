//! Members judge the work by the task that the user approved, not only by the
//! coordinator's brief.
#![cfg(unix)]
mod common;
#[path = "support/team.rs"]
mod team;

use common::TestEnv;
use serde_json::{json, Value};
use team::{exit, Team, APPROVE};

const CONTRACT: &str = "Approved task for the whole run.";

/// The first user message of the member whose brief holds `marker`.
fn brief(team: &Team, marker: &str) -> String {
    team.env
        .captured_message_bodies()
        .iter()
        .filter_map(|body| serde_json::from_str::<Value>(body).ok())
        .map(|body| body["messages"][0].to_string())
        .find(|message| message.contains(marker) && message.contains(CONTRACT))
        .unwrap_or_else(|| panic!("no member request for {marker}"))
}

fn revise(team: &mut Team, how_to_verify: &str, shown: &str) {
    let spec = json!({"constraints": "KEEP_THE_API", "how_to_verify": how_to_verify});
    team.cli.send(&format!("/teamwork spec {spec}\r")).unwrap();
    team.expect(shown, "approval view");
    team.turn("/teamwork approve 2");
}

#[test]
fn members_receive_the_approved_task() {
    let env = TestEnv::new_mock("member-contract");
    let mut team = Team::start(env, "teamwork", "PARITY_SCENARIO:single_turn_text start");
    revise(
        &mut team,
        "The title is centred. Run `test -f a.txt`.",
        "Required checks . `test -f a.txt`",
    );
    let work = team.env.tool_batch_prompt(&json!([
        {"id": "w", "name": "write_file", "input": {"path": "a.txt", "content": "a"}}
    ]));
    team.add(
        "builder",
        "worker",
        &format!("BUILD_IT {work}"),
        "completed",
    );
    let worker = brief(&team, "BUILD_IT");
    for part in ["KEEP_THE_API", "The title is centred.", "follow this task"] {
        assert!(worker.contains(part), "{part}: {worker}");
    }
    team.add(
        "review",
        "reviewer",
        &format!("REVIEW_IT {APPROVE}"),
        "completed",
    );
    let reviewer = brief(&team, "REVIEW_IT");
    for part in [
        "The title is centred.",
        "each acceptance condition",
        "a.txt",
    ] {
        assert!(reviewer.contains(part), "{part}: {reviewer}");
    }

    // Another command does not stand in for the required one.
    let other = team.runs("true");
    team.add("other", "verifier", &other, "completed");
    team.finish("failed verifier evidence");
    let required = team.runs("test -f a.txt");
    team.add("other", "verifier", &required, "completed");
    team.finish("/teamwork Verified");
    assert_eq!(team.member("other")["evidence"], "`test -f a.txt`");
    exit(team.cli);
}

/// Conditions that no command can check are for the reviewer.
#[test]
fn a_condition_in_words_does_not_block_the_finish() {
    let env = TestEnv::new_mock("member-contract-words");
    let mut team = Team::start(env, "teamwork", "PARITY_SCENARIO:single_turn_text start");
    revise(&mut team, "The title is centred.", "Required checks . none");
    team.add(
        "builder",
        "worker",
        "PARITY_SCENARIO:single_turn_text report",
        "completed",
    );
    team.check("", "true");
    team.finish("/teamwork Verified");
    exit(team.cli);
}

#[test]
fn a_swarm_member_receives_the_request() {
    let env = TestEnv::new_mock("member-contract-swarm");
    let mut team = Team::start(
        env,
        "swarm",
        "PARITY_SCENARIO:single_turn_text SPLIT_THE_PARSER",
    );
    team.add(
        "builder",
        "worker",
        "PARITY_SCENARIO:single_turn_text BUILD_IT",
        "completed",
    );
    assert!(brief(&team, "BUILD_IT").contains("SPLIT_THE_PARSER"));
    exit(team.cli);
}
