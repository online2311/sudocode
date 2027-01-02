//! End-to-end PTY acceptance tests for S6: Numbered Groups (`count` / `shards`),
//! group `wake` / `kill`, C09 group brief posts, C14 mention resolution rules,
//! and existing verifier non-`unmatched` behavior.
#![cfg(unix)]
mod common;
#[path = "support/team.rs"]
mod team;

use common::TestEnv;
use serde_json::{json, Value};
use std::cell::Cell;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use team::{exit, Team};

const START: &str = "PARITY_SCENARIO:single_turn_text start";
const SETTLE: &str = "PARITY_SCENARIO:single_turn_text settle";
const TIMEOUT: Duration = Duration::from_secs(20);

fn tool(id: &str, name: &str, input: Value) -> Value {
    let mut map = serde_json::Map::new();
    map.insert("id".into(), json!(id));
    map.insert("name".into(), json!(name));
    map.insert("input".into(), input);
    Value::Object(map)
}

fn post(id: &str, text: &str) -> Value {
    tool(id, "swarm_post_message", json!({"text": text}))
}

fn call(team: &mut Team, calls: &Value) {
    let prompt = team.env.tool_batch_prompt(calls);
    team.turn(&prompt);
    team.turn(SETTLE);
}

struct Gate {
    file: PathBuf,
    gate: Cell<u32>,
}

impl Gate {
    fn new(team: &Team, name: &str) -> (Self, String) {
        let g = Self {
            file: team.env.workspace_root().join(format!("{name}.json")),
            gate: Cell::new(0),
        };
        std::fs::write(&g.file, "[]").unwrap();
        let calls = json!({"calls_path": g.file});
        let brief = team
            .env
            .prompt(&format!("TOOL_BATCH:{calls}"), "tool_concurrency");
        (g, brief)
    }

    fn gate(&self) -> PathBuf {
        self.file.with_extension(format!("gate{}", self.gate.get()))
    }

    fn arm(&self) {
        self.gate.set(self.gate.get() + 1);
        let gate = self.gate();
        let name = gate.file_name().unwrap().to_str().unwrap();
        let wait = format!("until [ -e {name} ]; do sleep 0.05; done");
        std::fs::write(
            &self.file,
            json!([tool(name, "bash", json!({"command": wait}))]).to_string(),
        )
        .unwrap();
    }

    fn release(&self) {
        std::fs::write(self.gate(), "").unwrap();
    }

    fn disarm(&self) {
        std::fs::write(&self.file, "[]").unwrap();
    }
}

impl Drop for Gate {
    fn drop(&mut self) {
        let _ = std::fs::write(self.gate(), "");
    }
}

fn wait_status(team: &Team, name: &str, generation: u64, status: &str) {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let member = team.member(name);
        if member["generation"] == generation && member["status"] == status {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{name} gen {generation} != {status}: {member:#}\nposts={:#}",
            team.run()["post_index"]
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn tool_result(env: &TestEnv, id: &str) -> String {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        for body in env.captured_message_bodies().iter().rev() {
            let request: Value = serde_json::from_str(body).unwrap();
            let mut blocks = request["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|m| m["content"].as_array())
                .flatten();
            if let Some(found) = blocks.find(|b| b["tool_use_id"] == id) {
                return match &found["content"] {
                    Value::String(s) => s.clone(),
                    Value::Array(items) => items
                        .iter()
                        .filter_map(|item| item["text"].as_str())
                        .collect::<Vec<_>>()
                        .join("\n"),
                    other => other.to_string(),
                };
            }
        }
        assert!(Instant::now() < deadline, "no tool_result for {id}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(unix)]
#[test]
fn groups_creation_prefix_isolation_partial_retry_and_wake_kill() {
    let mut team = Team::start(TestEnv::new_mock("swarm-groups-lifecycle"), "swarm", START);

    // 1. Refuse count > 1 with overlapping files and count+shards combined.
    call(
        &mut team,
        &json!([
            tool(
                "bad-files",
                "swarm",
                json!({"action": "add", "name": "dup", "count": 2, "files": ["shared.txt"], "brief": "bad"}),
            ),
            tool(
                "bad-both",
                "swarm",
                json!({"action": "add", "name": "both", "count": 2, "shards": [{"brief": "a"}], "brief": "bad"}),
            ),
        ]),
    );
    assert!(tool_result(&team.env, "bad-files").contains("overlapping"));
    assert!(tool_result(&team.env, "bad-both").contains("cannot be used together"));

    // 2. Two numbered groups (dev via count, qa via shards) + independent prefix-sharing member dev-extra.
    let single = "PARITY_SCENARIO:single_turn_text ack";
    call(
        &mut team,
        &json!([
            tool(
                "add-dev",
                "swarm",
                json!({"action": "add", "name": "dev", "count": 2, "brief": single})
            ),
            tool(
                "add-qa",
                "swarm",
                json!({"action": "add", "name": "qa", "shards": [{"brief": single, "files": ["qa1.txt"]}, {"brief": single, "files": ["qa2.txt"]}]})
            ),
            tool(
                "add-extra",
                "swarm",
                json!({"action": "add", "name": "dev-extra", "files": ["extra.txt"], "brief": single})
            ),
        ]),
    );
    for m in ["dev-1", "dev-2", "qa-1", "qa-2", "dev-extra"] {
        wait_status(&team, m, 1, "waiting");
    }
    let run = team.run();
    assert!(
        run["brief_posts"]["group:dev"]["seq"].is_number(),
        "{run:#}"
    );
    assert!(run["brief_posts"]["group:qa"]["seq"].is_number(), "{run:#}");
    let briefs = run["post_index"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p["kind"] == "brief")
        .count();
    assert_eq!(briefs, 3, "{run:#}");

    // 3. Individual kill (dev-2) vs whole-group kill (qa) across process restart.
    call(
        &mut team,
        &json!([
            tool(
                "kill-dev-2",
                "swarm",
                json!({"action": "kill", "name": "dev-2"})
            ),
            tool("kill-qa", "swarm", json!({"action": "kill", "name": "qa"})),
        ]),
    );
    assert_eq!(team.member("dev-1")["status"], "waiting");
    assert_eq!(team.member("dev-2")["status"], "killed");
    assert_eq!(team.member("qa-1")["status"], "killed");
    assert_eq!(team.member("qa-2")["status"], "killed");

    // Group wake after restart operates cleanly on active members.
    let mut team = team.killed_and_resumed();
    team.turn("/swarm resume");
    call(
        &mut team,
        &json!([tool(
            "wake-dev",
            "swarm",
            json!({"action": "wake", "name": "dev"})
        )]),
    );
    let wake_res: Value = serde_json::from_str(&tool_result(&team.env, "wake-dev")).unwrap();
    assert_eq!(wake_res["group"], json!("dev"));
    assert_eq!(wake_res["members"].as_array().unwrap().len(), 2);
    exit(team.cli);
}

#[cfg(unix)]
#[test]
fn groups_partial_failure_retry_only_fills_failed_shards() {
    let mut team = Team::start(TestEnv::new_mock("swarm-groups-partial"), "swarm", START);
    let ops1_brief = "PARITY_SCENARIO:single_turn_text ops1 ok";
    let ops2_brief = "PARITY_SCENARIO:single_turn_text ops2 ok";
    call(
        &mut team,
        &json!([tool(
            "add-ops-partial",
            "swarm",
            json!({
                "action": "add",
                "name": "ops",
                "shards": [
                    {"brief": ops1_brief, "files": ["ops1.txt"]},
                    {"brief": ops2_brief, "files": ["ops2.txt"], "model": "nonexistent-model"}
                ]
            }),
        )]),
    );
    let partial: Value = serde_json::from_str(&tool_result(&team.env, "add-ops-partial")).unwrap();
    assert_eq!(partial["partial"], json!(true), "{partial:#}");
    assert_eq!(partial["members"][0]["member"], json!("ops-1"));
    assert_eq!(partial["members"][1]["status"], json!("failed"));
    wait_status(&team, "ops-1", 1, "waiting");
    assert!(team.run()["members"].get("ops-2").is_none());

    // wake on a partially-started group must handle withdrawn shards without Unknown member.
    call(
        &mut team,
        &json!([tool(
            "wake-partial",
            "swarm",
            json!({"action": "wake", "name": "ops"})
        )]),
    );
    let wake_partial: Value =
        serde_json::from_str(&tool_result(&team.env, "wake-partial")).unwrap();
    assert_eq!(wake_partial["members"][0]["member"], json!("ops-1"));
    assert_eq!(wake_partial["members"][1]["status"], json!("not_started"));

    call(
        &mut team,
        &json!([tool(
            "add-ops-retry",
            "swarm",
            json!({
                "action": "add",
                "name": "ops",
                "shards": [
                    {"brief": ops1_brief, "files": ["ops1.txt"]},
                    {"brief": ops2_brief, "files": ["ops2.txt"]}
                ]
            }),
        )]),
    );
    let retried: Value = serde_json::from_str(&tool_result(&team.env, "add-ops-retry")).unwrap();
    assert_eq!(retried["partial"], json!(false), "{retried:#}");
    assert!(retried["members"][0].get("existing_agent").is_some());
    wait_status(&team, "ops-1", 1, "waiting");
    wait_status(&team, "ops-2", 1, "waiting");

    let ops_briefs = team.run()["post_index"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p["kind"] == "brief")
        .count();
    assert_eq!(
        ops_briefs, 1,
        "partial retry must not duplicate group brief"
    );
    exit(team.cli);
}

fn setup_mention_members(team: &mut Team) -> (Gate, String) {
    let root = team.env.workspace_root().to_path_buf();
    std::fs::write(root.join("result.txt"), "ok\n").unwrap();
    let (gate, brief) = Gate::new(team, "workers");
    call(
        team,
        &json!([
            tool(
                "a1",
                "swarm",
                json!({"action": "add", "name": "Alice", "brief": brief})
            ),
            tool(
                "a2",
                "swarm",
                json!({"action": "add", "name": "alice", "brief": brief})
            ),
            tool(
                "b1",
                "swarm",
                json!({"action": "add", "name": "Bob", "brief": brief})
            ),
            tool(
                "d0",
                "swarm",
                json!({"action": "add", "name": "qa", "brief": brief})
            ),
            tool(
                "q1",
                "swarm",
                json!({"action": "add", "name": "work", "count": 2, "brief": brief})
            ),
        ]),
    );
    for m in ["Alice", "alice", "Bob", "qa", "work-1", "work-2"] {
        wait_status(team, m, 1, "waiting");
    }
    team.turn(SETTLE);
    (gate, brief)
}

#[cfg(unix)]
#[test]
fn mentions_precedence_ambiguity_retired_guard_dedup_and_existing_verifier() {
    let mut team = Team::start(TestEnv::new_mock("swarm-mentions-groups"), "swarm", START);
    let (gate, brief) = setup_mention_members(&mut team);

    // 1. Ambiguous @ALICE wakes nobody and reports candidates.
    call(&mut team, &json!([post("p-amb", "@ALICE ambiguous ping")]));
    let amb: Value = serde_json::from_str(&tool_result(&team.env, "p-amb")).unwrap();
    assert_eq!(amb["wakes"], json!([]), "{amb:#}");
    assert_eq!(
        amb["ambiguous"],
        json!([{"mention": "ALICE", "candidates": ["Alice", "alice"]}]),
        "{amb:#}"
    );
    assert_eq!(team.member("Alice")["generation"], 1);
    assert_eq!(team.member("alice")["generation"], 1);

    // 2. Exact @alice wakes only alice; case-insensitive unique @BOB wakes Bob.
    gate.arm();
    call(&mut team, &json!([post("p-exact", "@alice @BOB go")]));
    gate.release();
    wait_status(&team, "alice", 2, "waiting");
    wait_status(&team, "Bob", 2, "waiting");
    assert_eq!(team.member("Alice")["generation"], 1);

    // 3. Retired member "qa" must NOT fall through to a group named "qa".
    gate.disarm();
    call(
        &mut team,
        &json!([tool(
            "kill-qa-member",
            "swarm",
            json!({"action": "kill", "name": "qa"})
        )]),
    );
    assert_eq!(team.member("qa")["status"], "killed");
    call(
        &mut team,
        &json!([tool(
            "add-qa-grp",
            "swarm",
            json!({"action": "add", "name": "qa", "count": 2, "brief": brief})
        )]),
    );
    wait_status(&team, "qa-1", 1, "waiting");
    wait_status(&team, "qa-2", 1, "waiting");

    call(&mut team, &json!([post("p-retired", "@qa ping")]));
    let retired: Value = serde_json::from_str(&tool_result(&team.env, "p-retired")).unwrap();
    assert_eq!(retired["unmatched"], json!(["qa"]), "{retired:#}");
    assert_eq!(retired["wakes"], json!([]), "{retired:#}");
    assert_eq!(team.member("qa-1")["generation"], 1);
    assert_eq!(team.member("qa-2")["generation"], 1);

    // 4. Duplicate mentions @work + @work-1 + @work-2 wake work-1 and work-2 AT MOST ONCE each.
    gate.arm();
    call(
        &mut team,
        &json!([post("p-dedup", "@work @work-1 @work-2 run once")]),
    );
    gate.release();
    wait_status(&team, "work-1", 2, "waiting");
    wait_status(&team, "work-2", 2, "waiting");
    assert_eq!(team.member("work-1")["generation"], 2);
    assert_eq!(team.member("work-2")["generation"], 2);

    // 5. Existing verifier @inspector is NOT listed in unmatched and does NOT wake.
    let v_brief = team.env.tool_batch_prompt(&json!([tool(
        "chk",
        "bash",
        json!({"command": "grep -q ok result.txt"}),
    )]));
    call(
        &mut team,
        &json!([tool(
            "v1",
            "swarm",
            json!({"action": "add", "name": "inspector", "role": "verifier", "brief": v_brief})
        )]),
    );
    wait_status(&team, "inspector", 1, "delivered");
    team.turn(SETTLE);
    call(&mut team, &json!([post("p-ver", "@inspector status?")]));
    let ver: Value = serde_json::from_str(&tool_result(&team.env, "p-ver")).unwrap();
    assert!(ver.get("unmatched").is_none(), "{ver:#}");
    assert_eq!(team.member("inspector")["generation"], 1);
    assert!(team.member("inspector")["pending"].is_null());
    exit(team.cli);
}

#[cfg(unix)]
#[test]
fn intra_group_depends_on_skips_downstream_and_kill_handles_partial_group() {
    let mut team = Team::start(
        TestEnv::new_mock("swarm-groups-pipe-partial"),
        "swarm",
        START,
    );
    let single = "PARITY_SCENARIO:single_turn_text ack";

    // pipe-1 succeeds; pipe-2 fails model check; pipe-3 depends_on pipe-2 and must NOT launch.
    call(
        &mut team,
        &json!([tool(
            "add-pipe",
            "swarm",
            json!({
                "action": "add",
                "name": "pipe",
                "shards": [
                    {"brief": single, "files": ["p1.txt"]},
                    {"brief": single, "files": ["p2.txt"], "model": "nonexistent-model"},
                    {"brief": single, "files": ["p3.txt"], "depends_on": ["pipe-2"]}
                ]
            }),
        )]),
    );
    let partial: Value = serde_json::from_str(&tool_result(&team.env, "add-pipe")).unwrap();
    assert_eq!(partial["partial"], json!(true), "{partial:#}");
    assert_eq!(partial["members"][0]["member"], json!("pipe-1"));
    assert_eq!(partial["members"][1]["status"], json!("failed"));
    assert_eq!(partial["members"][2]["status"], json!("failed"));
    wait_status(&team, "pipe-1", 1, "waiting");
    assert!(
        team.run()["members"].get("pipe-3").is_none(),
        "pipe-3 must not launch when upstream pipe-2 failed: {:#}",
        team.run()["members"]
    );

    // kill on partially-started group retires pipe-1 and skips withdrawn pipe-2/pipe-3 cleanly.
    call(
        &mut team,
        &json!([tool(
            "kill-pipe",
            "swarm",
            json!({"action": "kill", "name": "pipe"})
        )]),
    );
    let killed: Value = serde_json::from_str(&tool_result(&team.env, "kill-pipe")).unwrap();
    assert_eq!(killed["group"], json!("pipe"), "{killed:#}");
    assert_eq!(killed["members"][0]["status"], json!("killed"));
    assert_eq!(killed["members"][1]["status"], json!("not_started"));
    assert_eq!(killed["members"][2]["status"], json!("not_started"));
    assert_eq!(team.member("pipe-1")["status"], "killed");
    exit(team.cli);
}
