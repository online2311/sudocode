//! A run whose process was killed continues, but never repeats work by itself.
mod common;
#[path = "support/team.rs"]
mod team;

use common::TestEnv;
use serde_json::json;
use team::{exit, spawn, wait_for, Team, APPROVE};

const GUIDANCE: &str = "The process of the members marked interrupted ended.";

struct ReleaseOnDrop(std::path::PathBuf);

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::write(self.0.join("release"), "");
    }
}

fn block(marker: &str) -> String {
    format!("touch {marker}; until [ -e release ]; do sleep 0.05; done")
}

fn continues_after_a_crash(tool: &'static str) {
    let env = TestEnv::new_mock(&format!("interrupted-{tool}"));
    let root = env.workspace_root().to_path_buf();
    let mut team = Team::start(env, tool, "PARITY_SCENARIO:single_turn_text start");
    let _release = ReleaseOnDrop(root.clone());
    let work = team.env.tool_batch_prompt(&json!([
        {"id": "half", "name": "write_file", "input": {"path": "part.txt", "content": "half"}},
        {"id": "wait", "name": "bash", "input": {"command": block("working")}}
    ]));
    team.submit(&json!({"action": "add", "name": "builder", "files": ["part.txt"], "brief": work}));
    wait_for(&root.join("working"));
    team.submit(&json!({
        "action": "add", "name": "later", "depends_on": ["builder"],
        "brief": "PARITY_SCENARIO:single_turn_text REVIEW_VERDICT_APPROVED"
    }));
    // The screen also says "queued" for input that waits for the turn.
    team.wait_for_status("later", "queued");

    team = team.killed_and_resumed();
    team.turn(&format!("/{tool} resume"));
    let builder = team.member("builder");
    assert_eq!(builder["status"], "failed", "{builder:#}");
    assert_eq!(builder["reason"], "interrupted");
    assert_eq!(team.member("later")["status"], "blocked");
    let request = team.env.captured_message_bodies().pop().unwrap();
    assert!(request.contains(GUIDANCE), "{request}");
    assert!(request.contains("part.txt"), "{request}");

    let redo = team.env.tool_batch_prompt(&json!([
        {"id": "look", "name": "read_file", "input": {"path": "part.txt"}},
        {"id": "whole", "name": "write_file", "input": {"path": "part.txt", "content": "whole"}}
    ]));
    team.call(
        &json!({"action": "return", "name": "builder", "reason": redo, "scope": ["part.txt"]}),
        "Sub-agent return worker builder: completed",
    );
    team.expect("Sub-agent worker later: completed", "later runs");
    assert!(team
        .env
        .captured_message_bodies()
        .iter()
        .any(|body| body.contains("Your earlier attempt was interrupted.")));

    // An interrupted check must not run again before somebody looked.
    if tool == "teamwork" {
        team.add("review", "reviewer", APPROVE, "completed");
    }
    let brief = team.runs(&block("checking"));
    team.submit(&json!({"action": "add", "name": "verify", "role": "verifier", "brief": brief}));
    wait_for(&root.join("checking"));
    std::fs::remove_file(root.join("checking")).unwrap();
    team = team.killed_and_resumed();
    team.turn(&format!("/{tool} resume"));
    team.finish("Unverified work");
    let verify = team.member("verify");
    assert_eq!(verify["status"], "failed", "{verify:#}");
    assert_eq!(verify["generation"], 1);
    assert!(!root.join("checking").exists());

    let brief = team.runs("grep -q whole part.txt");
    if tool == "teamwork" {
        team.add("verify", "verifier", &brief, "completed");
    } else {
        team.call(
            &json!({"action": "kill", "name": "verify"}),
            "Retired member",
        );
        team.add("verify-again", "verifier", &brief, "completed");
    }
    team.finish(&format!("/{tool} Verified"));
    // End the commands that outlived their process.
    std::fs::write(root.join("release"), "").unwrap();
    exit(team.cli);
}

#[test]
fn teamwork_continues_after_a_crash() {
    continues_after_a_crash("teamwork");
}

#[test]
fn swarm_continues_after_a_crash() {
    continues_after_a_crash("swarm");
}

#[test]
fn a_live_run_cannot_be_taken_over() {
    let env = TestEnv::new_mock("interrupted-live");
    let root = env.workspace_root().to_path_buf();
    std::fs::write(
        env.config_home().join("settings.json"),
        r#"{"experimental":{"sharedSessionHistory":true}}"#,
    )
    .unwrap();
    let mut team = Team::start(env, "swarm", "PARITY_SCENARIO:single_turn_text start");
    let _release = ReleaseOnDrop(root.clone());
    let brief = team.runs(&block("working"));
    team.submit(&json!({"action": "add", "name": "builder", "brief": brief}));
    wait_for(&root.join("working"));
    let mut other = spawn(&team.env, &["--resume", "latest"]);
    other.send("/swarm resume\r").unwrap();
    other
        .expect("Another session owns this collaboration")
        .unwrap();
    assert_eq!(team.member("builder")["status"], "working");
    std::fs::write(root.join("release"), "").unwrap();
    team.expect("Sub-agent worker builder: completed", "still running");
    exit(other);
    exit(team.cli);
}
