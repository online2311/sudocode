//! A run whose process was killed continues, but never repeats work by itself.
mod common;
#[path = "support/team.rs"]
mod team;

use common::TestEnv;
use serde_json::{json, Value};
use team::{exit, spawn, wait_for, Team, APPROVE};

const ENDED: &str = "builder (worker) ended with its process";
const GUIDANCE: &str = "The process of the members marked interrupted ended. Their files may be incomplete and commands they started may still be running. Inspect both before you continue.";

struct ReleaseOnDrop(std::path::PathBuf);

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::write(self.0.join("release"), "");
    }
}

fn block(marker: &str) -> String {
    format!("touch {marker}; until [ -e release ]; do sleep 0.05; done")
}

/// What the tool calls of one turn return, as the model gets it.
fn answers(team: &mut Team, calls: &Value) -> Vec<String> {
    let line = team.env.tool_batch_prompt(calls);
    team.turn(&line);
    // A new agent can send its first request after the last one of this turn.
    let id = calls[0]["id"].as_str().unwrap();
    let mut bodies = team.env.captured_message_bodies().into_iter();
    let body = bodies.rfind(|body| body.contains(id)).unwrap();
    let body: Value = serde_json::from_str(&body).unwrap();
    let results = body["messages"].as_array().unwrap().iter();
    let results = results.filter_map(|message| message["content"].as_array());
    let results: Vec<_> = results.flatten().collect();
    let answer = |call: &Value| {
        let result = results.iter().find(|r| r["tool_use_id"] == call["id"]);
        result.unwrap()["content"][0]["text"].as_str().unwrap()
    };
    let calls = calls.as_array().unwrap().iter();
    calls.map(|call| answer(call).to_owned()).collect()
}

/// Every way to ask for one agent, and the list of all.
fn questions(when: &str, pid: &str) -> Value {
    json!([
        {"id": format!("poll-{when}"), "name": "pid_output", "input": {"pid": pid, "block": false}},
        {"id": format!("wait-{when}"), "name": "pid_output", "input": {"pid": pid, "block": true, "timeout_ms": 100}},
        {"id": format!("one-{when}"), "name": "pid_status", "input": {"pid": pid}},
        {"id": format!("all-{when}"), "name": "pid_status", "input": {}},
        {"id": format!("active-{when}"), "name": "pid_status", "input": {"backgrounded_only": true}}
    ])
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

    let dead = team.member("builder")["agent_id"].clone();
    team = team.killed_and_resumed();
    // The user learns it without asking.
    team.expect_stall("The process that ran the active members ended.");
    team.cli.send(&format!("/{tool} status\r")).unwrap();
    // The status does not call a member working that ended with its process.
    let shown = |screen: &str| screen.contains(ENDED);
    common::expect_screen(&team.cli, shown, std::time::Duration::from_secs(20), ENDED);
    team.expect(
        &format!(
            "The process that ran the active members ended. Use /{tool} resume to continue without them, or /{tool} stop."
        ),
        "retired owner status notice",
    );
    // Only a resume changes what is saved.
    assert_eq!(team.member("builder")["status"], "working");
    // A coordinator that goes on without the user learns that the members ended, and
    // what the user has to do.
    let kill = json!({"action": "kill", "name": "builder"});
    let early = json!([{"id": "early", "name": tool, "input": kill}]);
    let early = team.env.tool_batch_prompt(&early);
    team.turn(&early);
    let told = team.env.captured_message_bodies().pop().unwrap();
    let refused = format!("The process that ran the /{tool} run ended, and its members that were at work ended with it. None of them works any more, and none will report, so do not wait for them and do not call them working. Only the user can continue the run without them, with /{tool} resume, or end it with /{tool} stop.");
    // Once as the answer to the call, and once in what the coordinator gets with the turn.
    assert_eq!(told.matches(&refused).count(), 2, "{told}");
    let (_, status) = told.rsplit_once("builder (worker) ").unwrap();
    assert!(status.starts_with("ended with its process"), "{status}");
    for answer in &answers(&mut team, &questions("dead", dead.as_str().unwrap()))[..2] {
        assert!(answer.contains("does not run in this process"), "{answer}");
        assert!(answer.contains(&format!("/{tool} resume")), "{answer}");
    }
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
    let bodies = team.env.captured_message_bodies();
    let earlier = "Your earlier attempt was interrupted.";
    let request = bodies.iter().rfind(|body| body.contains(earlier)).unwrap();
    assert!(request.contains("This is a new session."), "{request}");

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

/// The saved status of an agent stays "running" when its process is killed.
#[test]
fn an_agent_of_a_dead_process_is_not_said_to_run() {
    let env = TestEnv::new_mock("interrupted-agent");
    let root = env.workspace_root().to_path_buf();
    let _release = ReleaseOnDrop(root.clone());
    let cli = spawn(&env, &[]);
    let mut team = Team::attach(env, cli, "swarm");
    let prompt = team.runs(&block("working"));
    let agent = answers(
        &mut team,
        &json!([{"id": "spawn", "name": "agent_spawn", "input": {
            "description": "report", "prompt": prompt, "run_in_background": true
        }}]),
    );
    let agent: Value = serde_json::from_str(&agent[0]).unwrap();
    let pid = agent["agentId"].as_str().unwrap();
    wait_for(&root.join("working"));
    for answer in answers(&mut team, &questions("alive", pid)) {
        assert!(answer.contains(r#""status": "running""#), "{answer}");
    }

    team = team.killed_and_resumed();
    let answers = answers(&mut team, &questions("dead", pid));
    for answer in &answers {
        assert!(!answer.contains(r#""running""#), "{answer}");
    }
    for answer in &answers[..3] {
        assert!(answer.contains("does not run in this process"), "{answer}");
    }
    assert!(
        answers[3].contains("not running in this process"),
        "{}",
        answers[3]
    );
    assert!(answers[4].contains(r#""count": 0"#), "{}", answers[4]);
    exit(team.cli);
}

/// The same notice for a user who switches to the session in an open terminal.
#[test]
fn resuming_an_interrupted_run_tells_the_user() {
    opening_tells_the_user("/resume");
}

#[test]
fn switching_to_an_interrupted_run_tells_the_user() {
    opening_tells_the_user("/session switch");
}

fn opening_tells_the_user(command: &str) {
    let env = TestEnv::new_mock("interrupted-switch");
    let root = env.workspace_root().to_path_buf();
    let mut team = Team::start(env, "swarm", "PARITY_SCENARIO:single_turn_text start");
    let _release = ReleaseOnDrop(root.clone());
    let brief = team.runs(&block("working"));
    team.submit(&json!({"action": "add", "name": "builder", "brief": brief}));
    wait_for(&root.join("working"));
    let session = common::find_session_transcript(&root.join(".scode/sessions")).unwrap();
    let Team { env, cli, .. } = team;
    drop(cli);
    let cli = spawn(&env, &[]);
    let mut team = Team::attach(env, cli, "swarm");
    let switch = format!("{command} {}\r", session.display());
    team.cli.send(&switch).unwrap();
    team.expect_stall("The process that ran the active members ended.");
    exit(team.cli);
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
    for cmd in ["/swarm resume", "/swarm stop"] {
        other.send(&format!("{cmd}\r")).unwrap();
        other
            .expect("Another session owns this collaboration")
            .unwrap();
    }
    let screen = other.render(common::screen_contents);
    assert!(!screen.contains("nobody is at work"), "{screen}");
    assert_eq!(team.member("builder")["status"], "working");
    std::fs::write(root.join("release"), "").unwrap();
    team.expect("Sub-agent worker builder: completed", "still running");
    exit(other);
    exit(team.cli);
}

#[test]
fn unverified_owner_blocks_resume_but_allows_stop_and_abandon() {
    let env = TestEnv::new_mock("interrupted-unverified-owner");
    std::fs::write(
        env.config_home().join("settings.json"),
        r#"{"experimental":{"sharedSessionHistory":true}}"#,
    )
    .unwrap();
    let mut cli = spawn(&env, &[]);
    cli.send("/teamwork [skip-interview] --peer ghost report\r")
        .unwrap();
    cli.expect("Peer event sent").unwrap();
    exit(cli);

    let sessions = env.workspace_root().join(".scode/sessions");
    let tasks = common::find_session_transcript(&sessions)
        .unwrap()
        .with_extension("tasks.json");
    let set_unverified_owner = |id: &str| {
        let mut state: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&tasks).unwrap()).unwrap();
        state["collaboration"]["owner"] = json!({
            "kind": "unverified_instance",
            "id": id,
        });
        std::fs::write(&tasks, serde_json::to_vec(&state).unwrap()).unwrap();
    };
    set_unverified_owner("00000000-0000-4000-8000-000000000091");

    let mut reconnected = spawn(&env, &["--resume", "latest"]);
    reconnected.send("/teamwork resume\r").unwrap();
    reconnected
        .expect("Another session owns this collaboration or its execution is unconfirmed")
        .unwrap();
    reconnected.send("/teamwork stop\r").unwrap();
    reconnected
        .expect("Use /teamwork abandon to release")
        .unwrap();
    exit(reconnected);

    set_unverified_owner("00000000-0000-4000-8000-000000000092");
    let mut reconnected_again = spawn(&env, &["--resume", "latest"]);
    reconnected_again.send("/teamwork abandon\r").unwrap();
    reconnected_again.expect("Cancelled").unwrap();
    exit(reconnected_again);
}
