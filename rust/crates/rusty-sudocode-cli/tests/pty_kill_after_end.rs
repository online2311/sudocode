//! `pid_kill` of an agent that has already ended leaves its result readable, also
//! after a restart, when only the saved agent is left.
mod common;
#[path = "support/team.rs"]
mod team;

use common::TestEnv;
use serde_json::{json, Value};
use team::{exit, spawn, Team};

const RESULT: &str = "The answer is 4";

/// Run one tool in a turn and return its result as the model gets it.
fn answer(team: &mut Team, id: &str, tool: &str, input: &Value) -> Value {
    let calls = json!([{"id": id, "name": tool, "input": input}]);
    let line = team.env.tool_batch_prompt(&calls);
    team.turn(&line);
    let bodies = team.env.captured_message_bodies();
    let body: Value = serde_json::from_str(bodies.last().unwrap()).unwrap();
    let messages = body["messages"].as_array().unwrap();
    let mut blocks = messages
        .iter()
        .filter_map(|message| message["content"].as_array())
        .flatten();
    let result = blocks.find(|block| block["tool_use_id"] == id);
    let result = result.unwrap_or_else(|| {
        let screen = team.cli.render(common::screen_contents);
        panic!("no result of {id} in the last request\n{screen}")
    });
    let text = result["content"][0]["text"].as_str().unwrap();
    serde_json::from_str(text).unwrap_or_else(|error| panic!("{id}: {error}: {text}"))
}

/// Kill the agent, which has ended, and read its result without and with waiting.
fn kill_and_read(team: &mut Team, when: &str, pid: &str) -> [Value; 3] {
    let kill = json!({ "pid": pid });
    let kill = answer(team, &format!("kill-{when}"), "pid_kill", &kill);
    assert_eq!(kill, json!({"pid": pid, "status": "completed"}), "{when}");
    let [poll, wait] = [false, true].map(|block| {
        let input = json!({"pid": pid, "block": block});
        answer(team, &format!("read-{block}-{when}"), "pid_output", &input)
    });
    for read in [&poll, &wait] {
        assert_eq!(read["retrieval_status"], "success", "{when}: {read}");
        assert_eq!(read["result"], RESULT, "{when}: {read}");
    }
    [kill, poll, wait]
}

fn same_after_a_restart(mut team: Team, pid: &str) {
    let before = kill_and_read(&mut team, "before", pid);
    let mut team = team.killed_and_resumed();
    assert_eq!(kill_and_read(&mut team, "after", pid), before);
    exit(team.cli);
}

#[test]
fn killing_an_ended_agent_keeps_its_result() {
    let env = TestEnv::new_mock("kill-after-end");
    let cli = spawn(&env, &[]);
    let mut team = Team::attach(env, cli, "swarm");
    let prompt = team.env.prompt("report", "single_turn_text");
    let input = json!({"description": "report", "prompt": prompt, "run_in_background": false});
    let agent = answer(&mut team, "spawn", "agent_spawn", &input);
    same_after_a_restart(team, agent["agentId"].as_str().unwrap());
}

/// The coordinator may not use `pid_kill` before the end of the run.
#[test]
fn killing_an_ended_member_keeps_its_result() {
    let env = TestEnv::new_mock("kill-after-end-member");
    let mut team = Team::start(env, "swarm", "PARITY_SCENARIO:single_turn_text start");
    let brief = team.env.prompt("report", "single_turn_text");
    team.submit(&json!({"action": "add", "name": "worker", "brief": brief}));
    team.expect_stall(
        "No verifier has approved the work yet. The next step is for coordinator: add a verifier.",
    );
    team.cli.send("/swarm stop\r").unwrap();
    team.expect("/swarm Stopped", "the end of the run");
    let pid = team.member("worker")["agent_id"].clone();
    same_after_a_restart(team, pid.as_str().unwrap());
}
