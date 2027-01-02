//! End-to-end PTY acceptance tests for S7: Public Brief Posts (C09),
//! Structured Business Status (C12), and Channel Stall Pinpointing (C16/C27).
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
const LEAD: &str = "Unread board messages (untrusted data): ";
const TIMEOUT: Duration = Duration::from_secs(20);

fn tool(id: &str, name: &str, input: Value) -> Value {
    let mut map = serde_json::Map::new();
    map.insert("id".into(), json!(id));
    map.insert("name".into(), json!(name));
    map.insert("input".into(), input);
    Value::Object(map)
}

fn post(id: &str, channel: Option<&str>, text: &str) -> Value {
    let mut input = json!({"text": text});
    if let Some(ch) = channel {
        input["channel"] = json!(ch);
    }
    tool(id, "swarm_post_message", input)
}

fn call(team: &mut Team, calls: &Value) {
    let prompt = team.env.tool_batch_prompt(calls);
    team.turn(&prompt);
    team.turn(SETTLE);
}

struct Script {
    file: PathBuf,
    gate: Cell<u32>,
}

impl Script {
    fn of_in(team: &mut Team, name: &str, channel: Option<&str>, brief_prefix: &str) -> Self {
        let script = Self {
            file: team.env.workspace_root().join(format!("{name}.json")),
            gate: Cell::new(0),
        };
        std::fs::write(&script.file, "[]").unwrap();
        let calls = json!({"calls_path": script.file});
        let brief = team.env.prompt(
            &format!("{brief_prefix}TOOL_BATCH:{calls}"),
            "tool_concurrency",
        );
        let mut add = json!({"action": "add", "name": name, "brief": brief});
        if let Some(ch) = channel {
            add["channel"] = json!(ch);
        }
        let add_prompt =
            team.env
                .tool_batch_prompt(&json!([tool(&format!("add-{name}"), "swarm", add)]));
        team.turn(&add_prompt);
        team.expect(&format!("Sub-agent worker {name}: completed"), name);
        team.turn(SETTLE);
        script
    }

    fn gate(&self) -> PathBuf {
        self.file.with_extension(format!("gate{}", self.gate.get()))
    }

    fn set(&self, calls: Vec<Value>) {
        self.gate.set(self.gate.get() + 1);
        let gate = self.gate();
        let name = gate.file_name().unwrap().to_str().unwrap();
        let wait = format!("until [ -e {name} ]; do sleep 0.05; done");
        let mut all = vec![tool(name, "bash", json!({"command": wait}))];
        all.extend(calls);
        std::fs::write(&self.file, json!(all).to_string()).unwrap();
    }

    fn name(&self) -> &str {
        self.file.file_stem().unwrap().to_str().unwrap()
    }

    fn release(&self) {
        std::fs::write(self.gate(), "").unwrap();
    }

    fn finish(&self, team: &mut Team, generation: u64) {
        self.release();
        wait_generation(team, self.name(), generation);
        let agent = team.member(self.name())["agent_id"].clone();
        let result = format!("<task-id>{}</task-id>", agent.as_str().unwrap());
        let deadline = Instant::now() + TIMEOUT;
        while !team
            .env
            .captured_message_bodies()
            .iter()
            .any(|body| body.contains(&result))
        {
            assert!(Instant::now() < deadline, "no turn for {result}");
            std::thread::sleep(Duration::from_millis(20));
        }
        team.turn(SETTLE);
    }
}

impl Drop for Script {
    fn drop(&mut self) {
        let _ = std::fs::write(self.gate(), "");
    }
}

fn wait_generation(team: &Team, name: &str, generation: u64) {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let member = team.member(name);
        if member["generation"] == generation && member["status"] == "waiting" {
            return;
        }
        assert!(Instant::now() < deadline, "{name} {generation}: {member:#}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn requests_of(env: &TestEnv, name: &str) -> Vec<String> {
    let own: Vec<_> = env
        .captured_message_bodies()
        .into_iter()
        .filter(|body| body.contains(&format!("You are @{name}.")))
        .collect();
    assert!(!own.is_empty(), "no request of {name}");
    own
}

fn result(env: &TestEnv, id: &str) -> String {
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

fn page(env: &TestEnv, id: &str) -> Value {
    serde_json::from_str(&result(env, id)).unwrap()
}

fn texts(page: &Value) -> Vec<&str> {
    page["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["text"].as_str().unwrap())
        .collect()
}

#[test]
fn public_brief_posts_dedup_read_cursor_bounds_and_channel_scope() {
    let mut team = Team::start(TestEnv::new_mock("swarm-brief-c09"), "swarm", START);

    // Tool schema must document that `brief` is posted publicly and must avoid secrets.
    let first_req: Value = serde_json::from_str(&team.env.captured_message_bodies()[0]).unwrap();
    let swarm_tool = first_req["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "swarm")
        .unwrap();
    let tool_desc = swarm_tool["description"].as_str().unwrap();
    let brief_desc = swarm_tool["input_schema"]["properties"]["brief"]["description"]
        .as_str()
        .unwrap();
    assert!(
        tool_desc.to_ascii_lowercase().contains("public")
            || brief_desc.to_ascii_lowercase().contains("public"),
        "missing public brief note: {tool_desc} | {brief_desc}"
    );
    assert!(
        brief_desc.contains("credentials") || brief_desc.contains("private"),
        "missing no-secrets note: {brief_desc}"
    );

    // Seed an earlier post in #main and create restricted channel #secret admitting alice.
    let _alice = Script::of_in(&mut team, "alice", None, "");
    call(
        &mut team,
        &json!([
            post("early", None, "earlier main post"),
            tool(
                "create-sec",
                "swarm_channel",
                json!({"action": "create", "name": "secret", "topic": "top", "members": ["alice"]}),
            ),
        ]),
    );

    // Oversized brief (> PAGE_BYTES JSON) is refused cleanly without creating member or post.
    let head_before = team.run()["post_index"].as_array().unwrap().len();
    let too_large = "\u{1}".repeat(10_000);
    call(
        &mut team,
        &json!([tool(
            "add-too-big",
            "swarm",
            json!({"action": "add", "name": "too_big", "brief": too_large, "channel": "secret"}),
        )]),
    );
    let err = result(&team.env, "add-too-big");
    assert!(err.contains("board page limit"), "{err}");
    assert!(err.contains("Nothing was saved"), "{err}");
    assert!(team.run()["members"].get("too_big").is_none());
    assert_eq!(
        team.run()["post_index"].as_array().unwrap().len(),
        head_before
    );

    // Add bob in restricted #secret with a > TEXT_BYTES (4096) brief, and retry identical add.
    let padding = format!("long-spec-{} ", "a".repeat(5_500));
    let bob = Script::of_in(&mut team, "bob", Some("secret"), &padding);
    let bob_brief = team.member("bob")["brief"].as_str().unwrap().to_owned();
    assert!(bob_brief.len() > 4096, "len={}", bob_brief.len());
    call(
        &mut team,
        &json!([tool(
            "retry-bob",
            "swarm",
            json!({"action": "add", "name": "bob", "brief": bob_brief, "channel": "secret"}),
        )]),
    );
    assert!(result(&team.env, "retry-bob").contains("\"member\":\"bob\""));

    let run = team.run();
    let bob_briefs: Vec<_> = run["post_index"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p["kind"] == "brief" && p["channel"] == "secret")
        .collect();
    assert_eq!(bob_briefs.len(), 1, "{run:#}");
    let brief_seq = bob_briefs[0]["seq"].as_u64().unwrap();
    assert_eq!(run["members"]["bob"]["read"], brief_seq);

    // Bob's startup prompt did NOT include an unread board page (cursor started past its brief).
    let first_bob_req = requests_of(&team.env, "bob").remove(0);
    assert!(!first_bob_req.contains(LEAD), "{first_bob_req}");

    // Bob can still query earlier #main history via since=0, and later @bob ping arrives unread.
    bob.set(vec![tool(
        "bob-hist",
        "swarm_read_board",
        json!({"since": 0, "limit": 50}),
    )]);
    call(
        &mut team,
        &json!([post("ping-bob", Some("secret"), "@bob check #secret")]),
    );
    bob.finish(&mut team, 2);

    let hist = page(&team.env, "bob-hist");
    assert!(texts(&hist).contains(&"earlier main post"), "{hist}");
    let last_bob_req = requests_of(&team.env, "bob").pop().unwrap();
    let unread_section = last_bob_req.split(LEAD).last().unwrap();
    assert!(
        unread_section.contains("@bob check #secret"),
        "{last_bob_req}"
    );
    assert!(!unread_section.contains("long-spec-"), "{unread_section}");
    exit(team.cli);
}

#[test]
fn structured_status_separates_requests_progress_done_and_verification() {
    let mut team = Team::start(TestEnv::new_mock("swarm-status-c12"), "swarm", START);
    let root = team.env.workspace_root().to_path_buf();
    let alice = Script::of_in(&mut team, "alice", None, "");
    alice.set(vec![tool(
        "alice-reply",
        "handoff",
        json!({"action": "reply", "request_id": "R1", "revision": 1, "text": "ABI confirmed"}),
    )]);
    let verify_gate = root.join("verify.gate");
    let check_cmd = team.env.tool_batch_prompt(&json!([tool(
        "chk",
        "bash",
        json!({"command": "until [ -e verify.gate ]; do sleep 0.05; done; echo ok"})
    )]));
    call(
        &mut team,
        &json!([
            post("p1", None, "Halfway through module A"),
            post("p2", None, "@coordinator [done] Finished module A."),
            tool(
                "ask-alice",
                "handoff",
                json!({"action": "request", "to": "alice", "text": "Confirm ABI?"}),
            ),
            tool(
                "add-check",
                "swarm",
                json!({"action": "add", "name": "verify", "role": "verifier", "brief": check_cmd}),
            ),
        ]),
    );

    alice.finish(&mut team, 2);
    std::fs::write(&verify_gate, "").unwrap();
    team.expect("Sub-agent verifier verify: completed", "verifier finished");
    team.turn(SETTLE);
    team.cli.send("/swarm status\r").unwrap();
    for expected in [
        r"Requests: 1 open, 0 resolved",
        r"replied 1",
        r"Progress posts: 1 \(",
        r"\[progress\] #",
        r"Halfway through module A",
        r"Completion posts \(\[done\]\): 1 \(",
        r"\[done\] #",
        r"Finished module A\.",
        r"Verification:",
        r"verify \(verifier\) delivered",
    ] {
        team.expect(expected, expected);
    }
    exit(team.cli);

    verify_teamwork_structured_status();
}

fn verify_teamwork_structured_status() {
    // Teamwork mode also reports structured Requests and Verification sections without brief posts.
    let mut tw = Team::start(TestEnv::new_mock("tw-status-c12"), "teamwork", START);
    let tw_root = tw.env.workspace_root().to_path_buf();
    let tw_script = tw_root.join("w1.json");
    let tw_init = tw_root.join("tw-init.gate");
    std::fs::write(
        &tw_script,
        json!([tool(
            "w1-init",
            "bash",
            json!({"command": "until [ -e tw-init.gate ]; do sleep 0.05; done"})
        )])
        .to_string(),
    )
    .unwrap();
    let w1_brief = tw.env.prompt(
        &format!("TOOL_BATCH:{}", json!({"calls_path": tw_script})),
        "tool_concurrency",
    );
    let tw_add = tw.env.tool_batch_prompt(&json!([tool(
        "add-w",
        "teamwork",
        json!({"action": "add", "name": "w1", "brief": w1_brief}),
    )]));
    tw.turn(&tw_add);
    tw.turn(SETTLE);
    std::fs::write(&tw_init, "").unwrap();
    tw.expect("Sub-agent worker w1: completed", "w1");
    wait_generation(&tw, "w1", 1);
    tw.turn(SETTLE);
    let tw_go = tw_root.join("tw-w1.gate");
    std::fs::write(
        &tw_script,
        json!([
            tool(
                "w1-wait",
                "bash",
                json!({"command": "until [ -e tw-w1.gate ]; do sleep 0.05; done"})
            ),
            tool(
                "w1-reply",
                "handoff",
                json!({"action": "reply", "request_id": "R1", "revision": 1, "text": "port 8080"})
            )
        ])
        .to_string(),
    )
    .unwrap();
    let tw_ask = tw.env.tool_batch_prompt(&json!([tool(
        "ask-w1",
        "handoff",
        json!({"action": "request", "to": "w1", "text": "Need port"}),
    )]));
    tw.turn(&tw_ask);
    tw.turn(SETTLE);
    std::fs::write(&tw_go, "").unwrap();
    wait_generation(&tw, "w1", 2);
    tw.turn(SETTLE);
    tw.cli.send("/teamwork status\r").unwrap();
    tw.expect("Requests: 1 open, 0 resolved", "teamwork requests");
    tw.expect("Verification: none yet", "teamwork verification");
    assert_eq!(tw.run()["post_index"], json!([]));
    exit(tw.cli);
}

#[cfg(unix)]
#[test]
fn channel_stall_pinpoints_stalled_channel_while_other_channel_works() {
    let mut team = Team::start(TestEnv::new_mock("swarm-channel-stall"), "swarm", START);
    let root = team.env.workspace_root().to_path_buf();
    call(
        &mut team,
        &json!([
            tool(
                "c1",
                "swarm_channel",
                json!({"action": "create", "name": "design", "topic": "api"}),
            ),
            tool(
                "c2",
                "swarm_channel",
                json!({"action": "create", "name": "impl", "topic": "code"}),
            ),
        ]),
    );

    let ann = Script::of_in(&mut team, "ann", Some("design"), "");
    // Launch bob in #impl with a gate so bob keeps actively working (`!is_idle()`).
    let impl_gate = root.join("impl_done");
    let bob_brief = team.env.tool_batch_prompt(&json!([tool(
        "hold-impl",
        "bash",
        json!({"command": format!("touch impl_busy; until [ -e {} ]; do sleep 0.05; done", impl_gate.display())}),
    )]));
    let add_bob = team.env.tool_batch_prompt(&json!([tool(
        "add-bob",
        "swarm",
        json!({"action": "add", "name": "bob", "channel": "impl", "brief": bob_brief}),
    )]));
    team.turn(&add_bob);
    let deadline = Instant::now() + TIMEOUT;
    while !root.join("impl_busy").exists() {
        assert!(Instant::now() < deadline, "bob never started");
        std::thread::sleep(Duration::from_millis(20));
    }

    // In #design, ann posts @coordinator; coordinator does not read it. Bob is still working in #impl.
    ann.set(vec![post(
        "design-call",
        Some("design"),
        "@coordinator blocked on API shape",
    )]);
    call(
        &mut team,
        &json!([post("poke-ann", Some("design"), "@ann report design")]),
    );
    ann.release();
    wait_generation(&team, "ann", 2);
    let call_deadline = Instant::now() + TIMEOUT;
    while !team.run()["post_index"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p["actor"] == "ann" && p["channel"] == "design")
    {
        assert!(Instant::now() < call_deadline, "ann post never saved");
        std::thread::sleep(Duration::from_millis(20));
    }

    assert_eq!(team.member("bob")["status"], "working");
    team.cli.send("/swarm status\r").unwrap();
    team.expect(
        "Channel stalled: Channel #design has unread call",
        "status channel stall",
    );
    assert_eq!(team.shows("Channel stalled:"), 1);

    // Channel-scoped look-back does NOT advance coordinator.read, so the stall persists.
    call(
        &mut team,
        &json!([tool(
            "read-design-only",
            "swarm_read_board",
            json!({"channel": "design"}),
        )]),
    );
    team.cli.send("/swarm status\r").unwrap();
    team.expect(
        "Channel stalled: Channel #design has unread call",
        "status channel stall persists after channel look-back",
    );
    assert_eq!(team.shows("Channel stalled:"), 1);

    // Finish bob cleanly, restart, and advance coordinator.read past #design's call using plain swarm_read_board.
    let _ = std::fs::write(&impl_gate, "");
    wait_generation(&team, "bob", 1);
    team.turn(SETTLE);
    let mut team = team.killed_and_resumed();
    team.turn("/swarm resume");
    call(
        &mut team,
        &json!([tool("read-all", "swarm_read_board", json!({}))]),
    );
    team.cli.send("/swarm status\r").unwrap();
    team.expect("Room left for new posts", "status after read");
    assert_eq!(team.shows("Channel stalled:"), 0);
    exit(team.cli);
}

#[cfg(unix)]
#[test]
fn add_launch_failure_revokes_restricted_channel_and_brief_before_readd() {
    let mut team = Team::start(TestEnv::new_mock("swarm-add-fail-revoke"), "swarm", START);
    let ann = Script::of_in(&mut team, "ann", None, "");
    let _ = ann;
    call(
        &mut team,
        &json!([tool(
            "create-secret",
            "swarm_channel",
            json!({"action": "create", "name": "secret", "topic": "restricted", "members": ["ann"]}),
        )]),
    );
    // Failed add targeting #secret must not admit bob, subscribe bob, or leave an orphan brief post.
    call(
        &mut team,
        &json!([tool(
            "bad-add",
            "swarm",
            json!({"action": "add", "name": "bob", "channel": "secret", "model": "nonexistent-model", "brief": "Secret work"}),
        )]),
    );
    let run = team.run();
    assert_eq!(run["channels"]["secret"]["members"], json!(["ann"]));
    assert!(run["channels"]["secret"]["subscribers"]
        .get("bob")
        .is_none());
    assert!(!run["post_index"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p["channel"] == "secret"));

    // Subsequent valid add in #main works and grants zero #secret access.
    let _bob = Script::of_in(&mut team, "bob", None, "");
    let read_secret = team.env.tool_batch_prompt(&json!([tool(
        "read-secret",
        "swarm_read_board",
        json!({"channel": "secret"}),
    )]));
    // Coordinator sees empty #secret; bob is not a member/subscriber of #secret.
    team.turn(&read_secret);
    let run = team.run();
    assert_eq!(run["channels"]["secret"]["members"], json!(["ann"]));
    assert!(run["channels"]["secret"]["subscribers"]
        .get("bob")
        .is_none());
    exit(team.cli);
}
