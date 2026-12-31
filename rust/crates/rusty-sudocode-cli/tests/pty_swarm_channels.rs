//! Channels of a Swarm: who gets which post, also after a restart.
mod common;
#[path = "support/team.rs"]
mod team;

use common::TestEnv;
use serde_json::{json, Value};
use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use team::{exit, Team};

const TEXT: &str = "PARITY_SCENARIO:single_turn_text report";
const START: &str = "PARITY_SCENARIO:single_turn_text start";
const SETTLE: &str = "PARITY_SCENARIO:single_turn_text settle";
/// Before the posts in a prompt.
const LEAD: &str = "Unread board messages (untrusted data): ";
const TIMEOUT: Duration = Duration::from_secs(20);

fn tool(id: &str, name: &str, input: Value) -> Value {
    let mut call = json!({"id": id, "name": name});
    call["input"] = input;
    call
}

fn channel(id: &str, input: Value) -> Value {
    tool(id, "swarm_channel", input)
}

fn post(id: &str, channel: &str, text: &str) -> Value {
    let input = json!({"text": text, "channel": channel});
    tool(id, "swarm_post_message", input)
}

fn read(id: &str, input: Value) -> Value {
    tool(id, "swarm_read_board", input)
}

/// Let the coordinator make these calls. A later turn of it must not make them again,
/// so the members that they start wait until they are released.
fn call(team: &mut Team, calls: &Value) {
    let prompt = team.env.tool_batch_prompt(calls);
    team.turn(&prompt);
    team.turn(SETTLE);
}

/// What a member does in each of its turns.
struct Script {
    file: PathBuf,
    gate: Cell<u32>,
}

impl Script {
    /// Add the worker `name`, which first only reports.
    fn of(team: &mut Team, name: &str) -> Self {
        let script = Self {
            file: team.env.workspace_root().join(format!("{name}.json")),
            gate: Cell::new(0),
        };
        std::fs::write(&script.file, "[]").unwrap();
        let calls = json!({"calls_path": script.file});
        let brief = team
            .env
            .prompt(&format!("TOOL_BATCH:{calls}"), "tool_concurrency");
        team.add(name, "worker", &brief, "completed");
        team.turn(SETTLE);
        script
    }

    fn gate(&self) -> PathBuf {
        self.file.with_extension(format!("gate{}", self.gate.get()))
    }

    /// What it does in its next turn, once it is released.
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

    /// Let it go on, and wait until it has ended this `generation` and the turn that
    /// its result starts is over.
    fn finish(&self, team: &mut Team, generation: u64) {
        self.release();
        wait_generation(team, self.name(), generation);
        let agent = team.member(self.name())["agent_id"].clone();
        let result = format!("<task-id>{}</task-id>", agent.as_str().unwrap());
        let deadline = Instant::now() + TIMEOUT;
        let told = || {
            let bodies = team.env.captured_message_bodies();
            bodies.iter().any(|body| body.contains(&result))
        };
        while !told() {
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

/// All requests that the model of the member `name` got.
fn requests_of(env: &TestEnv, name: &str) -> Vec<String> {
    let bodies = env.captured_message_bodies().into_iter();
    let own: Vec<_> = bodies
        .filter(|body| body.contains(&format!("You are @{name}.")))
        .collect();
    assert!(!own.is_empty(), "no request of {name}");
    own
}

/// What a model got for the call `id`.
fn result(env: &TestEnv, id: &str) -> String {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        for body in env.captured_message_bodies().iter().rev() {
            let request: Value = serde_json::from_str(body).unwrap();
            let messages = request["messages"].as_array().unwrap().iter();
            let mut blocks = messages
                .filter_map(|message| message["content"].as_array())
                .flatten();
            if let Some(block) = blocks.find(|block| block["tool_use_id"] == id) {
                return match &block["content"] {
                    Value::String(text) => text.clone(),
                    parts => parts[0]["text"].as_str().unwrap().to_owned(),
                };
            }
        }
        assert!(Instant::now() < deadline, "no model got a result of {id}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn page(env: &TestEnv, id: &str) -> Value {
    let text = result(env, id);
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("{id}: {error} {text}"))
}

fn texts(page: &Value) -> Vec<&str> {
    let messages = page["messages"].as_array().unwrap().iter();
    messages
        .map(|post| post["text"].as_str().unwrap())
        .collect()
}

/// The record of the run below `dir`, with the texts of the posts.
fn find_record(dir: &Path) -> PathBuf {
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.to_string_lossy().contains(".runs/") {
                return path;
            }
        }
    }
    panic!("no record");
}

/// It reads, waits, refers, lists, subscribes, searches the workspace, is woken and
/// continues after a restart. No request to its model has the text.
#[test]
fn a_member_without_the_right_never_gets_the_text_of_a_restricted_post() {
    const SECRET: &str = "SECRET-4711-TEXT";
    let env = TestEnv::new_mock("channel-restricted");
    let root = env.workspace_root().to_path_buf();
    let mut team = Team::start(env, "swarm", START);
    let bob = Script::of(&mut team, "bob");
    let eve = Script::of(&mut team, "eve");
    bob.set(vec![
        post("bob-answer", "secret", &format!("{SECRET} is right")),
        post("bob-tells", "main", "@eve see #4"),
    ]);
    let record = || find_record(&root.join(".scode/sessions"));
    let looks = |round: u32| {
        let id = |name: &str| format!("{name}-{round}");
        let agent = team::saved_run_at(&root)["members"]["bob"]["agent_id"].clone();
        let history = format!(".sudocode-agents/{}.session.jsonl", agent.as_str().unwrap());
        vec![
            read(&id("news"), json!({})),
            read(&id("all"), json!({"since": 0, "limit": 50})),
            read(&id("one"), json!({"seq": 3})),
            read(&id("channel"), json!({"channel": "#secret"})),
            channel(&id("list"), json!({"action": "list"})),
            channel(
                &id("join"),
                json!({"action": "subscribe", "name": "secret"}),
            ),
            post(&id("say"), "secret", "me too"),
            tool(&id("requests"), "handoff", json!({"action": "history"})),
            tool(&id("members"), "handoff", json!({"action": "members"})),
            tool(
                &id("search"),
                "grep_search",
                json!({"pattern": "SECRET-[0-9]+", "output_mode": "content", "type": "jsonl"}),
            ),
            tool(
                &id("search-explicit"),
                "grep_search",
                json!({"pattern": "SECRET", "path": ".sudocode-agents"}),
            ),
            tool(
                &id("glob-root"),
                "glob_search",
                json!({"pattern": "**/*.jsonl"}),
            ),
            tool(
                &id("glob-explicit"),
                "glob_search",
                json!({"pattern": ".sudocode-agents/*"}),
            ),
            tool(&id("record"), "read_file", json!({"path": record()})),
            tool(&id("history"), "read_file", json!({"path": history})),
            tool(&id("wait"), "swarm_wait", json!({"mentions_only": false})),
        ]
    };
    let create = json!({"action": "create", "name": "secret", "topic": format!("on {SECRET}"), "members": ["bob"]});
    call(
        &mut team,
        &json!([
            channel("create", create),
            post("tell", "secret", &format!("@bob use {SECRET}"))
        ]),
    );
    eve.set(looks(1));
    bob.finish(&mut team, 2);
    eve.finish(&mut team, 2);
    assert!(requests_of(&team.env, "bob")
        .last()
        .unwrap()
        .contains(SECRET));

    let mut team = team.killed_and_resumed();
    team.turn("/swarm resume");
    eve.set(looks(2));
    // A post there wakes it neither by a mention, which is refused, nor by its wait.
    call(
        &mut team,
        &json!([
            post("refused", "secret", &format!("@eve {SECRET}")),
            post("silent", "secret", &format!("{SECRET} again"))
        ]),
    );
    assert!(result(&team.env, "refused").contains("eve may not see #secret"));
    assert_eq!(team.member("eve")["generation"], 2);
    call(&mut team, &json!([post("call", "main", "@eve once more")]));
    eve.finish(&mut team, 3);
    team.turn(SETTLE);

    for round in [1, 2] {
        let result = |name: &str| result(&team.env, &format!("{name}-{round}"));
        assert!(result("one").contains("restricted channel that you may not see"));
        for name in ["channel", "join", "say"] {
            assert!(result(name).contains("Not allowed: #secret"), "{name}");
        }
        assert_eq!(result("list"), r#"{"channels":[]}"#);
        for name in ["record", "history"] {
            let refused = result(name);
            assert!(refused.contains("saved histories"), "{refused}");
        }
        let found: Value = serde_json::from_str(&result("search")).unwrap();
        assert_eq!(found["numFiles"], 0, "{found}");
        let globbed: Value = serde_json::from_str(&result("glob-root")).unwrap();
        for file in globbed["filenames"].as_array().unwrap() {
            let s = file.as_str().unwrap();
            assert!(
                !s.contains(".scode/sessions") && !s.contains(".sudocode-agents"),
                "withheld file leaked in glob_search: {s}"
            );
        }
        for name in ["search-explicit", "glob-explicit"] {
            let refused = result(name);
            assert!(refused.contains("saved histories"), "{name}: {refused}");
        }
        assert!(result("all").contains("see #4"));
    }
    for request in requests_of(&team.env, "eve") {
        assert!(!request.contains(SECRET), "{request}");
    }
    // The user sees everything.
    team.cli.send("/swarm board #secret 0 1\r").unwrap();
    team.expect(
        &format!("#3 coordinator in #secret: @bob use {SECRET}"),
        "the board",
    );
    team.expect(r"Next: /swarm board #secret 3 1", "the next page");
    exit(team.cli);
}

/// The start of a subscription, its end, the archive and a restart in between.
#[test]
fn a_subscription_holds_across_a_restart_until_it_ends() {
    let mut team = Team::start(TestEnv::new_mock("channel-subscription"), "swarm", START);
    let ann = Script::of(&mut team, "ann");
    ann.set(vec![channel(
        "join",
        json!({"action": "subscribe", "name": "side"}),
    )]);
    let create = json!({"action": "create", "name": "side", "topic": "the parser"});
    call(
        &mut team,
        &json!([
            channel("create", create),
            post("wake", "main", "@ann join #side")
        ]),
    );
    // After the page that starts ann, and before ann subscribes.
    call(&mut team, &json!([post("before", "side", "BEFORE")]));
    ann.finish(&mut team, 2);
    ann.set(vec![read("history", json!({"channel": "side"}))]);
    call(
        &mut team,
        &json!([post("after", "side", "AFTER for @#side")]),
    );
    ann.finish(&mut team, 3);
    let history = page(&team.env, "history");
    assert_eq!(texts(&history), ["BEFORE", "AFTER for @#side"]);

    let mut team = team.killed_and_resumed();
    team.turn("/swarm resume");
    team.cli.send("/swarm status\r").unwrap();
    team.expect(r"read #4 · in #side", "the member");
    team.expect(
        r"#side `the parser` · by coordinator · 2 subscribed",
        "the channel",
    );
    ann.set(vec![channel(
        "leave",
        json!({"action": "unsubscribe", "name": "side"}),
    )]);
    call(
        &mut team,
        &json!([post("again", "side", "RESTARTED @#side")]),
    );
    ann.finish(&mut team, 4);
    call(
        &mut team,
        &json!([
            post("gone", "side", "GONE @#side"),
            channel("archive", json!({"action": "archive", "name": "side"})),
            post("late", "side", "LATE"),
            post("calls", "main", "@#side @#other nobody")
        ]),
    );
    let receipt = page(&team.env, "gone");
    assert_eq!(receipt, json!({"seq": 6, "wakes": []}));
    assert!(result(&team.env, "late").contains("#side is archived"));
    let receipt = page(&team.env, "calls");
    assert_eq!(receipt["unmatched"], json!(["#side", "#other"]));
    assert_eq!(receipt["wakes"], json!([]));
    assert_eq!(team.member("ann")["generation"], 4);

    // What the prompts of its starts brought, apart from the history that it asked for.
    let last = requests_of(&team.env, "ann").pop().unwrap();
    let request: Value = serde_json::from_str(&last).unwrap();
    let messages = request["messages"].as_array().unwrap().iter();
    let blocks = messages.filter_map(|m| m["content"].as_array()).flatten();
    let pages = blocks.filter_map(|block| Some(block["text"].as_str()?.split_once(LEAD)?.1));
    let pages: Vec<Value> = pages
        .map(|rest| serde_json::from_str(rest.lines().next().unwrap()).unwrap())
        .collect();
    let brought: Vec<_> = pages.iter().map(texts).collect();
    let expected = [
        vec!["@ann join #side"],
        vec!["AFTER for @#side"],
        vec!["RESTARTED @#side"],
    ];
    assert_eq!(brought, expected);
    let channel = &pages[1]["messages"][0]["channel"];
    assert_eq!(
        (channel, &pages[0]["messages"][0]["channel"]),
        (&json!("#side"), &Value::Null)
    );
    team.cli.send("/swarm board #side\r").unwrap();
    team.expect(r"#6 coordinator in #side: GONE", "the last post");
    team.expect("Board end #7", "the end");
    exit(team.cli);
}

/// A call reaches who may see the channel, also without a subscription, and the
/// coordinator gets a turn for one.
#[test]
fn a_call_from_a_channel_reaches_who_may_see_it() {
    let mut team = Team::start(TestEnv::new_mock("channel-calls"), "swarm", START);
    team.add("bob", "worker", TEXT, "completed");
    team.turn(SETTLE);
    let ann = Script::of(&mut team, "ann");
    ann.set(vec![
        channel(
            "create",
            json!({"action": "create", "name": "side", "topic": "x"}),
        ),
        post("quiet", "side", "QUIET"),
        post("all", "side", "@all look"),
        post("bob", "side", "@bob look"),
        post("ask", "side", "@coordinator decide"),
    ]);
    call(&mut team, &json!([post("wake", "main", "@ann go on")]));
    ann.release();
    wait_generation(&team, "ann", 2);
    wait_generation(&team, "bob", 2);
    assert!(result(&team.env, "all").contains("Use @#side"));
    let receipt = page(&team.env, "bob");
    assert_eq!(receipt["wakes"][0]["name"], "bob");
    let bob = requests_of(&team.env, "bob").join("\n");
    assert!(bob.contains("@bob look") && !bob.contains("QUIET"), "{bob}");
    team.expect("Call for the coordinator: #6 from @ann", "the call");
    team.turn(SETTLE);
    call(&mut team, &json!([read("read", json!({}))]));
    let read = page(&team.env, "read");
    let non_brief: Vec<_> = texts(&read)
        .into_iter()
        .filter(|text| !text.starts_with("Brief for "))
        .collect();
    assert_eq!(non_brief, ["@ann go on", "@coordinator decide"]);
    exit(team.cli);
}

#[test]
fn a_reassigned_request_does_not_leak_earlier_rounds_to_eve() {
    const SECRET: &str = "SECRET-9911";
    let mut team = Team::start(TestEnv::new_mock("channel-reassign"), "swarm", START);
    let bob = Script::of(&mut team, "bob");
    let eve = Script::of(&mut team, "eve");
    bob.set(vec![]);

    let create = json!({"action": "create", "name": "secret", "topic": "x", "members": ["bob"]});
    call(
        &mut team,
        &json!([
            channel("create", create),
            post("seed", "secret", SECRET),
            tool(
                "ask",
                "handoff",
                json!({"action": "request", "to": "bob", "text": format!("use {SECRET}")})
            ),
        ]),
    );
    bob.finish(&mut team, 2);

    eve.set(vec![
        tool("eve-hist", "handoff", json!({"action": "history"})),
        tool(
            "eve-hist-r1",
            "handoff",
            json!({"action": "history", "request_id": "R1"}),
        ),
        tool("eve-pend", "handoff", json!({"action": "pending"})),
    ]);
    call(
        &mut team,
        &json!([tool(
            "give",
            "handoff",
            json!({"action": "request", "request_id": "R1", "revision": 1, "to": "eve", "text": "check src/a.txt"}),
        )]),
    );
    eve.finish(&mut team, 2);

    let hist = page(&team.env, "eve-hist");
    assert!(!hist.to_string().contains(SECRET), "{hist}");
    assert_eq!(hist["events"].as_array().unwrap().len(), 1, "{hist}");
    let hist_r1 = page(&team.env, "eve-hist-r1");
    assert!(!hist_r1.to_string().contains(SECRET), "{hist_r1}");
    assert_eq!(hist_r1["events"].as_array().unwrap().len(), 1, "{hist_r1}");
    let pend = page(&team.env, "eve-pend");
    assert!(!pend.to_string().contains(SECRET), "{pend}");
    assert_eq!(pend["requests"][0]["text"], "check src/a.txt");

    for request in requests_of(&team.env, "eve") {
        assert!(!request.contains(SECRET), "{request}");
    }
    exit(team.cli);
}

#[test]
fn channel_history_pages_by_limit_and_byte_cap_with_since_next() {
    let mut team = Team::start(TestEnv::new_mock("channel-long-pages"), "swarm", START);
    let create = json!({"action": "create", "name": "long", "topic": "pages"});
    let mut batch = vec![channel("create", create)];
    // 14 posts * ~3.5 KiB > PAGE_BYTES (~40 KiB), so both limit paging and byte-cap paging apply.
    let make_body = |n: usize| format!("CH-{n:02} {}", "word ".repeat(680));
    for n in 1..=14 {
        batch.push(post(&format!("p-{n}"), "long", &make_body(n)));
    }
    call(&mut team, &json!(batch));

    // Paging with `limit: 4` and `since=next`.
    call(
        &mut team,
        &json!([read("l1", json!({"channel": "long", "limit": 4})),]),
    );
    let l1 = page(&team.env, "l1");
    assert_eq!(l1["messages"].as_array().unwrap().len(), 4);
    assert_eq!(l1["has_more"], true);
    let next1 = l1["next"].as_u64().unwrap();
    assert_eq!(next1, 4);
    call(
        &mut team,
        &json!([read(
            "l2",
            json!({"channel": "long", "since": next1, "limit": 4})
        )]),
    );
    let l2 = page(&team.env, "l2");
    assert_eq!(l2["messages"][0]["seq"], 5);
    assert_eq!(l2["next"], 8);

    // Paging with default limit (50? default 20) hits PAGE_BYTES cap (< 14 posts) and finishes with since=next.
    call(&mut team, &json!([read("b1", json!({"channel": "long"}))]));
    let b1 = page(&team.env, "b1");
    let count1 = b1["messages"].as_array().unwrap().len();
    assert!(
        count1 > 0 && count1 < 14,
        "expected byte cap split: {count1}"
    );
    assert_eq!(b1["has_more"], true);
    let b_next = b1["next"].as_u64().unwrap();
    call(
        &mut team,
        &json!([read("b2", json!({"channel": "long", "since": b_next}))]),
    );
    let b2 = page(&team.env, "b2");
    assert_eq!(b2["messages"][0]["seq"], b_next + 1);
    let count2 = b2["messages"].as_array().unwrap().len();
    assert_eq!(count1 + count2, 14);
    assert_eq!(b2["has_more"], false);
    assert_eq!(team.run()["coordinator"]["read"], 0);
    exit(team.cli);
}

#[test]
fn coordinator_wait_for_channel_survives_restart() {
    let mut team = Team::start(TestEnv::new_mock("channel-coord-wait"), "swarm", START);
    let ann = Script::of(&mut team, "ann");
    call(
        &mut team,
        &json!([
            channel(
                "c1",
                json!({"action": "create", "name": "side", "topic": "x"})
            ),
            channel(
                "c2",
                json!({"action": "create", "name": "other", "topic": "y"})
            ),
            tool("w1", "swarm_wait", json!({"channel": "side"})),
        ]),
    );
    assert_eq!(page(&team.env, "w1"), json!({"parked": true, "since": 0}));

    let mut team = team.killed_and_resumed();
    team.turn("/swarm resume");

    // Non-mention post in #other must NOT wake the coordinator waiting on #side.
    ann.set(vec![post("other-post", "other", "quiet in other")]);
    call(
        &mut team,
        &json!([post("poke", "main", "@ann post in other")]),
    );
    ann.finish(&mut team, 2);
    assert_eq!(team.run()["coordinator"]["any_post_in"], "side");

    // Non-mention post in #side MUST wake the coordinator across the restart.
    ann.set(vec![post("side-post", "side", "news in side")]);
    call(
        &mut team,
        &json!([post("poke2", "main", "@ann post in side")]),
    );
    ann.release();
    wait_generation(&team, "ann", 3);
    team.expect("Call for the coordinator: #5 from @ann", "channel wake");
    team.turn(SETTLE);

    let first_req: Value = serde_json::from_str(&team.env.captured_message_bodies()[0]).unwrap();
    let tools = first_req["tools"].as_array().unwrap();
    let desc = |name: &str| -> &str {
        tools.iter().find(|t| t["name"] == name).unwrap()["description"]
            .as_str()
            .unwrap()
    };
    let read_desc = desc("swarm_read_board");
    assert!(
        read_desc.contains("since=next") && !read_desc.contains("without `since`"),
        "{read_desc}"
    );
    let total_chars: usize = [
        "swarm_post_message",
        "swarm_read_board",
        "swarm_wait",
        "swarm_channel",
    ]
    .iter()
    .map(|name| desc(name).len())
    .sum();
    assert!(
        total_chars <= 1150,
        "expected ~1020 chars total, got {total_chars}"
    );
    exit(team.cli);
}
