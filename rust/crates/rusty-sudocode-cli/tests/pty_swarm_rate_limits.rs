//! End-to-end PTY acceptance tests for S4: Sliding-Window Rate Limits (C37),
//! post timestamps, deferred `launch::start_ready` self-wakeup, exemptions,
//! and 1,350+ post backlog catch-up without 64-generation exhaustion.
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

fn json_payload(raw: &str) -> Value {
    let start = raw.find('{').unwrap_or_else(|| panic!("no JSON in: {raw}"));
    let end = raw
        .rfind('}')
        .unwrap_or_else(|| panic!("no JSON in: {raw}"));
    serde_json::from_str(&raw[start..=end]).unwrap_or_else(|e| panic!("bad JSON in {raw}: {e}"))
}

fn wait_member_generation(team: &Team, name: &str, min_gen: u64, status: &str) {
    wait_member_generation_within(team, name, min_gen, status, TIMEOUT);
}

fn settle_members(team: &mut Team, expected: &[(&str, u64)]) {
    for &(name, min_gen) in expected {
        wait_member_generation(team, name, min_gen, "waiting");
    }
    let deadline = Instant::now() + TIMEOUT;
    for &(name, _) in expected {
        let agent_id = team.member(name)["agent_id"]
            .as_str()
            .expect("member agent_id")
            .to_string();
        let tag = format!("<task-id>{agent_id}</task-id>");
        loop {
            if team
                .env
                .captured_message_bodies()
                .iter()
                .any(|body| body.contains(&tag))
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "{name} did not deliver {tag} to coordinator"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    team.turn(SETTLE);
}

fn wait_member_generation_within(
    team: &Team,
    name: &str,
    min_gen: u64,
    status: &str,
    timeout: Duration,
) {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(m) = team.run()["members"].get(name) {
            if m["generation"].as_u64().unwrap_or(0) >= min_gen && m["status"] == status {
                return;
            }
        }
        assert!(
            Instant::now() < deadline,
            "{name} did not reach gen>={min_gen} {status}: {:#}",
            team.run()["members"]
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

struct Script {
    file: PathBuf,
    gate: Cell<u32>,
}

impl Script {
    fn new(team: &Team, name: &str) -> (Self, String) {
        let s = Self {
            file: team.env.workspace_root().join(format!("{name}.json")),
            gate: Cell::new(0),
        };
        std::fs::write(&s.file, "[]").unwrap();
        let calls = json!({"calls_path": s.file});
        let brief = team
            .env
            .prompt(&format!("TOOL_BATCH:{calls}"), "tool_concurrency");
        (s, brief)
    }

    fn set(&self, calls: &[Value]) {
        self.gate.set(self.gate.get() + 1);
        std::fs::write(&self.file, json!(calls).to_string()).unwrap();
    }
}

fn start_rate_limit_swarm(name: &str, rate_limits: &Value) -> (Team, (Script, Script)) {
    let env = TestEnv::new_mock(name);
    std::fs::write(
        env.config_home().join("settings.json"),
        json!({ "collaboration": { "rateLimits": rate_limits } }).to_string(),
    )
    .unwrap();
    let cli = team::spawn(&env, &[]);
    let mut team = Team::attach(env, cli, "swarm");
    team.turn(&format!("/swarm {START}"));
    let (alice_script, alice_brief) = Script::new(&team, "alice");
    let (bob_script, bob_brief) = Script::new(&team, "bob");
    call(
        &mut team,
        &json!([
            tool(
                "add-a",
                "swarm",
                json!({"action": "add", "name": "alice", "brief": alice_brief, "files": ["alice.txt"]})
            ),
            tool(
                "add-b",
                "swarm",
                json!({"action": "add", "name": "bob", "brief": bob_brief, "files": ["bob.txt"]})
            )
        ]),
    );
    settle_members(&mut team, &[("alice", 1), ("bob", 1)]);
    (team, (alice_script, bob_script))
}

#[cfg(unix)]
#[test]
fn rate_limits_throttle_posts_broadcasts_wakes_and_self_start_after_cooldown() {
    let (mut team, (alice_script, bob_script)) = start_rate_limit_swarm(
        "swarm-rate-limits-c37",
        &json!({
            "windowSecs": 3,
            "memberPosts": 2,
            "runPosts": 5,
            "broadcastRecipients": 2,
            "wakes": 1
        }),
    );

    // 1. Member post limit (2/2) & limit+1 refusal without saving.
    call(
        &mut team,
        &json!([
            post("p1", "coordinator note 1"),
            post("p2", "coordinator note 2"),
            post("p3-blocked", "coordinator note 3")
        ]),
    );
    let p3 = json_payload(&tool_result(&team.env, "p3-blocked"));
    assert_eq!(p3["throttled"], true, "{p3:#}");
    assert_eq!(p3["scope"], "member");
    assert!(p3["retry_at"].as_u64().unwrap() > 0);
    assert!(p3["reason"].as_str().unwrap().contains("Nothing was saved"));

    // 2. Handoff request + reply + resolve stay exempt while coordinator is post-throttled.
    alice_script.set(&[tool(
        "a-reply",
        "handoff",
        json!({"action": "reply", "request_id": "R1", "revision": 1, "text": "confirmed"}),
    )]);
    call(
        &mut team,
        &json!([tool(
            "req-1",
            "handoff",
            json!({"action": "request", "to": "alice", "text": "status?"})
        )]),
    );
    settle_members(&mut team, &[("alice", 2)]);
    let req_out = json_payload(&tool_result(&team.env, "req-1"));
    let req_id = req_out["request_id"].as_str().unwrap();
    call(
        &mut team,
        &json!([tool(
            "res-1",
            "handoff",
            json!({"action": "resolve", "request_id": req_id, "revision": 1})
        )]),
    );
    let resolve_receipt = json_payload(&tool_result(&team.env, "res-1"));
    assert!(
        resolve_receipt.get("event_id").is_some(),
        "{resolve_receipt:#}"
    );

    // 3. `/swarm board` includes `Time: YYYY-MM-DD HH:MM:SS UTC`.
    team.cli.send("/swarm board\r").unwrap();
    team.expect("Time: 20", "board timestamp");

    // 4. Wait for 3s window reset, then send `@all` (2 recipients = limit) with `wakes: 1`.
    // `alice` wakes immediately (gen 3), while `bob` is queued by wake limit with `retry_at`,
    // and MUST self-start via `launch::start_ready` timer once cooldown elapses!
    std::thread::sleep(Duration::from_millis(3200));
    alice_script.set(&[]);
    bob_script.set(&[]);
    call(
        &mut team,
        &json!([
            post("p-bcast", "@all proceed"),
            post("p-bcast-over", "@all blocked broadcast")
        ]),
    );
    let over = json_payload(&tool_result(&team.env, "p-bcast-over"));
    assert_eq!(over["scope"], "broadcast", "{over:#}");

    let bcast = json_payload(&tool_result(&team.env, "p-bcast"));
    let wakes = bcast["wakes"].as_array().unwrap();
    let bob_wake = wakes.iter().find(|w| w["name"] == "bob").unwrap();
    assert_eq!(bob_wake["status"], "queued", "{bcast:#}");
    assert!(bob_wake["retry_at"].as_u64().is_some(), "{bcast:#}");

    wait_member_generation(&team, "alice", 3, "waiting");
    // Without any coordinator wake or extra turn, bob self-starts once cooldown elapses!
    wait_member_generation(&team, "bob", 2, "waiting");
    settle_members(&mut team, &[("alice", 3), ("bob", 2)]);
    exit(team.cli);
}

#[cfg(unix)]
fn seed_persisted_backlog(root: &std::path::Path, start: usize, end: usize) {
    runtime::experiments::init_workspace_flags(
        root,
        std::collections::BTreeMap::from([("swarm".to_owned(), true)]),
    );
    runtime::collaboration::init_rate_limits(
        root,
        runtime::collaboration::RateLimitConfig {
            window_secs: 60,
            member_posts_per_window: 2000,
            run_posts_per_window: 2000,
            broadcast_recipients_per_window: 200,
            wakes_per_window: 100,
        },
    );
    let session_path = common::find_session_transcript(&root.join(".scode/sessions")).unwrap();
    let session =
        runtime::Session::load_from_path_with(&runtime::fs_backend::StdFsBackend, &session_path)
            .unwrap()
            .with_persistence_path(session_path)
            .with_workspace_root(root.to_path_buf());
    let store = session.task_store().unwrap();
    store
        .collaborate(runtime::collaboration::Mode::Swarm, "resume")
        .unwrap();
    let (turn, _) = runtime::session_tasks::TaskTurn::begin(store, None).unwrap();
    let binding = turn.collaboration.expect("persisted swarm run");
    let texts: Vec<String> = (start..=end)
        .map(|n| format!("backlog item #{n}"))
        .collect();
    binding.seed_board_posts(&texts).unwrap();
}

#[cfg(unix)]
#[test]
fn long_backlog_1350_posts_catches_up_without_exhausting_generations() {
    let env = TestEnv::new_mock("swarm-backlog-1350");
    std::fs::write(
        env.config_home().join("settings.json"),
        json!({
            "collaboration": {
                "rateLimits": {
                    "windowSecs": 60,
                    "memberPosts": 2000,
                    "runPosts": 2000,
                    "broadcastRecipients": 200,
                    "wakes": 100
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    let cli = team::spawn(&env, &[]);
    let mut team = Team::attach(env, cli, "swarm");
    team.turn(&format!("/swarm {START}"));

    let (alice_script, alice_brief) = Script::new(&team, "alice");
    call(
        &mut team,
        &json!([tool(
            "add-a",
            "swarm",
            json!({"action": "add", "name": "alice", "brief": alice_brief, "files": ["alice.txt"]})
        )]),
    );
    settle_members(&mut team, &[("alice", 1)]);

    // Flush the live Swarm session cleanly, seed 1,330 genuine persisted backlog posts via
    // runtime APIs so the coordinator's live context does not bloat across 90 turns, then
    // resume in PTY and post the remaining 20 live PTY backlog posts + final `@alice` call.
    let env = team.env;
    let root = env.workspace_root().to_path_buf();
    exit(team.cli);
    seed_persisted_backlog(&root, 1, 1330);

    let mut team = Team::resume(env, "latest", "swarm");
    team.turn("/swarm resume");
    for batch in 0..2 {
        let calls: Vec<Value> = (0..10)
            .map(|i| {
                let n = 1331 + batch * 10 + i;
                post(&format!("bulk-{n}"), &format!("backlog item #{n}"))
            })
            .collect();
        let prompt = team.env.tool_batch_prompt(&Value::Array(calls));
        team.turn(&prompt);
    }

    // Queue 30 `swarm_read_board(limit=50)` catch-up reads plus file write for alice
    // so she loops cleanly through all unread pages without skipping a post.
    let mut alice_calls: Vec<Value> = (0..30)
        .map(|i| tool(&format!("rb-{i}"), "swarm_read_board", json!({"limit": 50})))
        .collect();
    alice_calls.push(tool(
        "write-done",
        "write_file",
        json!({"path": "alice.txt", "content": "caught up 1351\n"}),
    ));
    alice_script.set(&alice_calls);

    call(
        &mut team,
        &json!([post("call-final", "@alice finish work")]),
    );
    wait_member_generation_within(&team, "alice", 2, "waiting", Duration::from_secs(45));

    let saw_catchup_hint = team
        .env
        .captured_message_bodies()
        .iter()
        .any(|body| body.contains("has_more: true") && body.contains("swarm_read_board"));
    assert!(saw_catchup_hint, "expected catchup hint in worker prompt");

    let alice = team.member("alice");
    assert!(alice["read"].as_u64().unwrap() >= 1351, "{alice:#}");
    assert!(alice["pending"].is_null(), "{alice:#}");
    assert!(alice["generation"].as_u64().unwrap() < 64, "{alice:#}");
    assert_eq!(
        std::fs::read_to_string(team.env.workspace_root().join("alice.txt")).unwrap(),
        "caught up 1351\n"
    );
    exit(team.cli);
}

#[cfg(unix)]
#[test]
fn last_wake_slot_in_start_ready_arms_deferred_timer_and_survives_swarm_resume() {
    let (mut team, (alice_script, bob_script)) = start_rate_limit_swarm(
        "swarm-last-slot-resume",
        &json!({
            "windowSecs": 4,
            "memberPosts": 20,
            "runPosts": 20,
            "broadcastRecipients": 20,
            "wakes": 1
        }),
    );

    // 1. Both alice and bob are called in one post while wakes=1:
    //    alice takes the LAST slot in start_ready, so bob is queued and MUST still
    //    self-start once the 4s cooldown expires (HIGH-1).
    alice_script.set(&[]);
    bob_script.set(&[]);
    call(&mut team, &json!([post("call-both", "@alice @bob sync")]));
    wait_member_generation(&team, "alice", 2, "waiting");
    wait_member_generation(&team, "bob", 2, "waiting");
    settle_members(&mut team, &[("alice", 2), ("bob", 2)]);

    // 2. Wait for 4s window reset, trigger cooldown again, crash and resume with `/swarm resume`,
    //    and verify bob still wakes after cooldown on the resumed run (LOW-1).
    std::thread::sleep(Duration::from_millis(4200));
    alice_script.set(&[]);
    bob_script.set(&[]);
    call(
        &mut team,
        &json!([post("call-both-2", "@alice @bob sync 2")]),
    );
    wait_member_generation(&team, "alice", 3, "waiting");

    let mut resumed = team.killed_and_resumed();
    resumed.turn("/swarm resume");
    wait_member_generation(&resumed, "bob", 3, "waiting");
    exit(resumed.cli);
}
