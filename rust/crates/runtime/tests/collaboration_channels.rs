//! Who gets which post, and channel changes that repeat, race or do not fit.
use std::collections::BTreeMap;
use std::sync::Barrier;

use runtime::collaboration::{Binding, Handoff, Mode, NewMember};
use runtime::experiments::init_workspace_flags;
use runtime::fs_backend::StdFsBackend;
use runtime::session_tasks::{TaskStore, TaskTurn};
use runtime::{Session, ToolDispatchContext, WorkspaceRootScope};
use serde_json::{json, Value};

#[path = "common/config_home.rs"]
mod config_home;

/// New work stops when the snapshot has this many bytes.
const ROOM: usize = 2 * 1024 * 1024 / 4 * 3;

struct Swarm {
    dir: tempfile::TempDir,
    store: TaskStore,
    binding: Binding,
}

fn call(id: &str) -> ToolDispatchContext {
    ToolDispatchContext {
        tool_use_id: Some(id.into()),
        ..ToolDispatchContext::default()
    }
}

fn worker(name: &str, brief: &str) -> NewMember {
    NewMember {
        name: name.into(),
        role: "worker".into(),
        brief: brief.into(),
        files: vec![format!("{name}.txt")],
        depends_on: Vec::new(),
        required: true,
        model: None,
    }
}

impl Swarm {
    /// A run with these workers, which are all at work. Their agents have their names.
    fn new(workers: &[&str]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        config_home::use_own_config_home();
        init_workspace_flags(dir.path(), BTreeMap::from([("swarm".to_owned(), true)]));
        let path = dir.path().join("session.jsonl");
        let session = Session::new()
            .with_persistence_path(path.clone())
            .with_workspace_root(dir.path().to_path_buf());
        session.save_to_path(&path).unwrap();
        let store = session.task_store().unwrap();
        store.collaborate(Mode::Swarm, "split the work").unwrap();
        let turn = TaskTurn::begin(store.clone(), None).unwrap().0;
        let binding = turn.collaboration.unwrap();
        for name in workers {
            binding.enqueue(&worker(name, "Do it")).unwrap();
            binding.activate_queued(name, name).unwrap();
        }
        Self {
            dir,
            store,
            binding,
        }
    }

    /// Without a name, the coordinator uses the tool.
    fn tool(&self, actor: Option<&str>, tool: &str, input: &Value) -> Result<Value, String> {
        let id = format!("{tool}{input}{}", self.run()["post_index"]);
        let text = self.binding.board(actor, tool, input, &call(&id))?;
        Ok(serde_json::from_str(&text).unwrap())
    }

    fn channel(&self, actor: Option<&str>, input: &Value) -> Result<Value, String> {
        self.tool(actor, "swarm_channel", input)
    }

    fn post(&self, actor: Option<&str>, channel: &str, text: &str) -> Result<Value, String> {
        let input = json!({"text": text, "channel": channel});
        self.tool(actor, "swarm_post_message", &input)
    }

    fn read(&self, actor: Option<&str>, input: &Value) -> Result<Vec<String>, String> {
        Ok(texts(&self.tool(actor, "swarm_read_board", input)?))
    }

    /// The unread posts of a member, which it has read then.
    fn news(&self, name: &str) -> Vec<String> {
        texts(&serde_json::from_str(&self.binding.unread_page(name).unwrap()).unwrap())
    }

    fn done(&self, pid: &str) {
        self.binding
            .member_done(pid, Some(pid.into()), None)
            .unwrap();
    }

    fn run(&self) -> Value {
        let tasks = std::fs::read(self.dir.path().join("session.tasks.json")).unwrap();
        serde_json::from_slice::<Value>(&tasks).unwrap()["collaboration"].clone()
    }

    fn pending(&self, name: &str) -> Value {
        self.run()["members"][name]["pending"].clone()
    }

    fn status(&self) -> String {
        let status = self.store.collaborate(Mode::Swarm, "status");
        status.unwrap().message
    }
}

fn texts(page: &Value) -> Vec<String> {
    let messages = page["messages"].as_array().unwrap();
    let text = |post: &Value| post["text"].as_str().unwrap().to_owned();
    messages.iter().map(text).collect()
}

#[test]
fn a_subscription_brings_the_posts_from_then_on() {
    let swarm = Swarm::new(&["ann", "bob"]);
    let ann = Some("ann");
    let bob = Some("bob");
    let create = json!({"action": "create", "name": "#Design", "topic": "the API"});
    let created = swarm.channel(ann, &create).unwrap();
    let expected = json!({"channels": [{
        "name": "#design", "topic": "the API", "creator": "ann",
        "subscribers": 1, "subscribed": true
    }]});
    assert_eq!(created, expected);
    swarm.post(ann, "design", "one").unwrap();
    swarm.post(ann, "main", "two").unwrap();
    let subscribe = json!({"action": "subscribe", "name": "design"});
    let joined = swarm.channel(bob, &subscribe).unwrap();
    assert_eq!(joined["channels"][0]["subscribers"], 2);
    swarm.post(ann, "DESIGN", "three").unwrap();

    // The earlier post is there for whoever asks, and that moves no position.
    let history = json!({"channel": "design"});
    assert_eq!(swarm.read(bob, &history).unwrap(), ["one", "three"]);
    let later = json!({"channel": "design", "since": 3});
    assert_eq!(swarm.read(bob, &later).unwrap(), ["three"]);
    let page = swarm.tool(bob, "swarm_read_board", &json!({"limit": 1}));
    let page = page.unwrap();
    assert_eq!(texts(&page), ["two"]);
    assert_eq!(
        (&page["remaining"], &page["has_more"]),
        (&json!(1), &json!(true))
    );
    assert!(page["messages"][0]["channel"].is_null());
    assert_eq!(swarm.news("bob"), ["two", "three"]);
    // The coordinator has not subscribed, but may see everything (including both briefs).
    assert_eq!(
        swarm.read(None, &json!({})).unwrap(),
        [
            "Brief for ann (worker): Do it",
            "Brief for bob (worker): Do it",
            "two"
        ]
    );
    assert_eq!(swarm.read(None, &history).unwrap(), ["one", "three"]);
    let status = swarm.status();
    for line in [
        "read #1 · in #design",
        "\n#design `the API` · by ann · 2 subscribed",
    ] {
        assert!(status.contains(line), "{line}: {status}");
    }

    let leave = json!({"action": "unsubscribe", "name": "design"});
    swarm.channel(bob, &leave).unwrap();
    swarm.channel(bob, &leave).unwrap();
    swarm.post(ann, "design", "four").unwrap();
    assert_eq!(swarm.news("bob"), [""; 0]);
    swarm.channel(bob, &subscribe).unwrap();
    swarm.post(ann, "design", "five").unwrap();
    assert_eq!(swarm.news("bob"), ["five"]);
    let all = ["one", "three", "four", "five"];
    assert_eq!(swarm.read(bob, &history).unwrap(), all);

    let archive = json!({"action": "archive", "name": "design"});
    let refused = swarm.channel(bob, &archive).unwrap_err();
    assert!(
        refused.contains("only ann and the coordinator"),
        "{refused}"
    );
    swarm.post(ann, "design", "six").unwrap();
    swarm.channel(None, &archive).unwrap();
    let refused = swarm.post(ann, "design", "seven").unwrap_err();
    assert!(refused.contains("archived"), "{refused}");
    assert!(swarm
        .channel(None, &subscribe)
        .unwrap_err()
        .contains("archived"));
    // What came before still arrives.
    assert_eq!(swarm.news("bob"), ["six"]);
    assert!(swarm.status().contains("2 subscribed · archived"));
}

#[test]
fn a_mention_calls_only_who_may_see_the_post() {
    let swarm = Swarm::new(&["ann", "bob", "cat"]);
    let ann = Some("ann");
    let create = |name: &str, members: Value| {
        let input = json!({"action": "create", "name": name, "topic": "x", "members": members});
        swarm.channel(ann, &input).unwrap();
    };
    create("open", Value::Null);
    create("secret", json!(["bob"]));
    create("old", Value::Null);
    let empty_members = json!({"action": "create", "name": "empty", "topic": "x", "members": []});
    let refused_empty = swarm.channel(ann, &empty_members).unwrap_err();
    assert!(
        refused_empty.contains("Expected at least one member"),
        "{refused_empty}"
    );
    assert!(swarm.run()["channels"]["empty"].is_null());
    let input = json!({"action": "archive", "name": "old"});
    swarm.channel(ann, &input).unwrap();

    // Nothing of a refused post is saved, also not its calls.
    for (channel, text, why) in [
        ("secret", "@bob @cat look", "cat may not see #secret"),
        ("open", "@all look", "Use @#open"),
        (
            "main",
            "@#main look",
            "Use @all to call everybody. @#main calls nobody. Nothing was saved.",
        ),
        (
            "open",
            "@#main look",
            "@#main calls nobody. Nothing was saved.",
        ),
        ("old", "look", "archived"),
        ("none", "look", "Unknown channel #none"),
    ] {
        let refused = swarm.post(ann, channel, text).unwrap_err();
        assert!(refused.contains(why), "{refused}");
    }
    assert_eq!(
        swarm.run()["post_index"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|post| post["kind"].as_str() != Some("brief"))
            .count(),
        0
    );
    assert_eq!(swarm.pending("bob"), Value::Null);

    let text = "@#none @#old @#7 a@#secret `@#secret` hello";
    let receipt = swarm.post(ann, "main", text).unwrap();
    assert_eq!(receipt["unmatched"], json!(["#none", "#old"]));
    assert_eq!(swarm.pending("bob"), Value::Null);

    // It has the right, but no subscription.
    let input = json!({"action": "unsubscribe", "name": "secret"});
    swarm.channel(Some("bob"), &input).unwrap();
    swarm.post(ann, "secret", "for nobody").unwrap();
    swarm.post(ann, "secret", "@bob look").unwrap();
    swarm.post(ann, "open", "@cat look").unwrap();
    assert_eq!(swarm.pending("bob"), 6);
    assert_eq!(swarm.pending("cat"), 7);
    assert_eq!(
        swarm.news("bob"),
        ["Brief for cat (worker): Do it", text, "@bob look"]
    );
    assert_eq!(swarm.news("cat"), [text, "@cat look"]);
    swarm.done("bob");
    swarm.done("cat");
    assert_eq!(swarm.pending("bob"), Value::Null);

    let input = json!({"action": "subscribe", "name": "open"});
    swarm.channel(None, &input).unwrap();
    swarm
        .channel(
            ann,
            &json!({"action": "subscribe", "name": "open", "members": ["cat"]}),
        )
        .unwrap();
    swarm.post(ann, "main", "@#Open look").unwrap();
    assert_eq!(swarm.pending("cat"), 8);
    assert_eq!(swarm.pending("bob"), Value::Null);
    assert!(swarm.status().contains("unread calls #8"));
    // A subscriber of the other channel may not see this one.
    let refused = swarm.post(ann, "secret", "@#open look").unwrap_err();
    assert!(refused.contains("cat may not see #secret"), "{refused}");
    // Nor may the sender call whom it cannot know.
    let refused = swarm.post(Some("ann"), "open", "@#secret x");
    assert_eq!(refused.unwrap()["seq"], 9);
    swarm.binding.reserve("cat", "cat-2").unwrap();
    let refused = swarm.post(Some("cat-2"), "open", "@#secret x").unwrap_err();
    assert!(refused.contains("restricted"), "{refused}");
    // A retired subscriber hinders nobody.
    swarm
        .binding
        .manage("kill", &json!({"name": "cat"}), &StdFsBackend)
        .unwrap();
    swarm.post(ann, "secret", "@#open look").unwrap();
}

#[test]
fn a_member_without_the_right_gets_nothing_of_a_restricted_channel() {
    const SECRET: &str = "the code is 4711";
    let swarm = Swarm::new(&["ann", "bob", "eve"]);
    let eve = Some("eve");
    let topic = "topic 4711";
    let create =
        json!({"action": "create", "name": "secret", "topic": topic, "members": ["ann", "bob"]});
    swarm.channel(None, &create).unwrap();
    swarm.post(Some("ann"), "secret", SECRET).unwrap();

    let mut seen = Vec::new();
    for (tool, input) in [
        ("swarm_read_board", json!({})),
        ("swarm_read_board", json!({"since": 0})),
        ("swarm_read_board", json!({"seq": 4})),
        ("swarm_read_board", json!({"channel": "secret"})),
        ("swarm_wait", json!({"mentions_only": false})),
        ("swarm_wait", json!({"channel": "secret"})),
        (
            "swarm_post_message",
            json!({"text": "me too", "channel": "secret"}),
        ),
        ("swarm_channel", json!({"action": "list"})),
        (
            "swarm_channel",
            json!({"action": "subscribe", "name": "secret"}),
        ),
        (
            "swarm_channel",
            json!({"action": "subscribe", "name": "secret", "members": ["eve"]}),
        ),
        (
            "swarm_channel",
            json!({"action": "unsubscribe", "name": "secret"}),
        ),
        (
            "swarm_channel",
            json!({"action": "archive", "name": "secret"}),
        ),
        (
            "swarm_channel",
            json!({"action": "create", "name": "secret", "topic": "mine"}),
        ),
    ] {
        let result = swarm.tool(eve, tool, &input);
        seen.push(result.map_or_else(|error| error, |page| page.to_string()));
    }
    let seen = seen.join("\n");
    assert!(!seen.contains("4711"), "{seen}");
    assert!(seen.contains(r#""restricted":true,"seq":4"#), "{seen}");
    assert!(
        seen.contains(r#""parked":true"#) && seen.contains(r#"{"channels":[]}"#),
        "{seen}"
    );
    assert_eq!(swarm.run()["post_index"].as_array().unwrap().len(), 4);
    assert_eq!(swarm.pending("eve"), Value::Null);

    // Who has the right sees where the referred post stands.
    let reference = json!({"seq": 4});
    let post = json!({"messages": [{
        "seq": 4, "actor": "ann", "text": SECRET, "channel": "#secret", "restricted": true
    }]});
    for actor in [None, Some("bob")] {
        let page = swarm.tool(actor, "swarm_read_board", &reference);
        assert_eq!(page.unwrap(), post);
    }
    assert!(swarm
        .tool(eve, "swarm_read_board", &json!({"seq": 5}))
        .is_err());

    // The coordinator can admit it later.
    let admit = json!({"action": "subscribe", "name": "secret", "members": ["eve"]});
    let refused = swarm.channel(Some("bob"), &admit).unwrap_err();
    assert!(refused.contains("only coordinator"), "{refused}");
    swarm.channel(None, &admit).unwrap();
    assert_eq!(swarm.news("eve"), [""; 0]);
    assert_eq!(
        swarm.read(eve, &json!({"channel": "secret"})).unwrap(),
        [SECRET]
    );
    swarm.post(Some("ann"), "secret", "and 4712").unwrap();
    assert_eq!(swarm.news("eve"), ["and 4712"]);
}

/// The member list shows why the coordinator returned somebody.
#[test]
fn the_reason_of_a_return_stays_with_who_may_know_it() {
    let swarm = Swarm::new(&["ann", "bob", "eve"]);
    let reason = || {
        let list = json!({"action": "members", "name": "bob"});
        let list = swarm.binding.handoff(Some("eve"), &list, &call("list"));
        match list.unwrap() {
            Handoff::Page(page) => page,
            Handoff::Saved { .. } => panic!("no page"),
        }
    };
    swarm.done("bob");
    let scope = ["bob.txt".to_owned()];
    swarm
        .binding
        .prepare_return("bob", "use 4711", &scope, "bob-2")
        .unwrap();
    assert!(reason().contains("returned: use 4711"));
    let create = json!({"action": "create", "name": "secret", "topic": "x", "members": ["ann"]});
    swarm.channel(None, &create).unwrap();
    assert!(reason().contains("4711"));
    swarm.post(None, "secret", "use 4711").unwrap();
    assert!(!reason().contains("4711"));
}

/// The final text can quote what only its author may see.
#[test]
fn a_final_text_is_not_passed_on_to_who_may_know_less() {
    for restricted in [false, true] {
        let swarm = Swarm::new(&["ann", "bob"]);
        swarm.done("bob");
        let mut create = json!({"action": "create", "name": "side", "topic": "x"});
        if restricted {
            create["members"] = json!(["bob"]);
        }
        swarm.channel(None, &create).unwrap();
        swarm.post(None, "side", "the code is 4711").unwrap();
        let ask = json!({"action": "request", "to": "bob", "text": "Is it ready?"});
        swarm
            .binding
            .handoff(Some("ann"), &ask, &call("ask"))
            .unwrap();
        swarm.binding.reserve("bob", "bob-2").unwrap();
        assert!(swarm.binding.requests_for("bob-2").unwrap().is_some());
        let text = "Ready, with code 4711.";
        let pid = "bob-2";
        let notes = swarm
            .binding
            .member_reported(pid, Some(pid.into()), None, false, text);
        let notes = notes.unwrap().join(" ");
        let expected = if restricted {
            "reminded once"
        } else {
            "passed on to ann"
        };
        assert!(notes.contains(expected), "{notes}");
    }
}

#[test]
fn a_wait_for_a_channel_ends_with_a_post_there_or_a_call() {
    let swarm = Swarm::new(&["ann", "bob"]);
    let (ann, bob) = (Some("ann"), Some("bob"));
    let wait = json!({"channel": "side"});
    for name in ["side", "other"] {
        let create = json!({"action": "create", "name": name, "topic": "x"});
        swarm.channel(ann, &create).unwrap();
        let refused = swarm.tool(bob, "swarm_wait", &json!({"channel": name}));
        assert!(refused.unwrap_err().contains("Subscribe"));
        let subscribe = json!({"action": "subscribe", "name": name});
        swarm.channel(bob, &subscribe).unwrap();
    }
    let parked = swarm.tool(bob, "swarm_wait", &wait).unwrap();
    assert_eq!(parked, json!({"parked": true, "since": 2}));
    // These come while its result is being saved, or before.
    swarm.post(ann, "other", "one").unwrap();
    swarm.post(ann, "main", "two").unwrap();
    assert_eq!(swarm.pending("bob"), Value::Null);
    swarm.done("bob");
    assert_eq!(swarm.pending("bob"), Value::Null);
    swarm.post(ann, "side", "three").unwrap();
    assert_eq!(swarm.pending("bob"), 5);
    // A launch that failed ends no wait.
    swarm.binding.reserve("bob", "bob-2").unwrap();
    swarm.binding.release_launch("bob-2", "no host").unwrap();
    assert_eq!(swarm.pending("bob"), 5);
    swarm.binding.reserve("bob", "bob-3").unwrap();
    assert_eq!(swarm.news("bob-3"), ["one", "two", "three"]);
    // The next generation waits for calls only, until it says otherwise.
    swarm.done("bob-3");
    swarm.post(ann, "side", "four").unwrap();
    assert_eq!(swarm.pending("bob"), Value::Null);
    swarm.post(ann, "other", "@bob five").unwrap();
    assert_eq!(swarm.pending("bob"), 7);
}

#[test]
fn a_repeated_channel_change_changes_nothing() {
    let swarm = Swarm::new(&["ann", "bob"]);
    let (ann, bob) = (Some("ann"), Some("bob"));
    let create = json!({"action": "create", "name": "side", "topic": "x", "members": ["bob"]});
    let first = swarm.channel(ann, &create).unwrap();
    assert_eq!(swarm.channel(ann, &create).unwrap(), first);
    swarm.post(ann, "side", "one").unwrap();
    // Otherwise the first post would be lost.
    swarm.channel(ann, &create).unwrap();
    let subscribe = json!({"action": "subscribe", "name": "side"});
    swarm.channel(bob, &subscribe).unwrap();
    assert_eq!(swarm.news("bob"), ["one"]);
    // The same name for something else, or open to everybody.
    for other in [
        json!({"action": "create", "name": "side", "topic": "y", "members": ["bob"]}),
        json!({"action": "create", "name": "SIDE", "topic": "x"}),
        json!({"action": "create", "name": "side", "topic": "x", "members": ["bob", "coordinator"]}),
    ] {
        let taken = swarm.channel(ann, &other).unwrap_err();
        assert!(taken.contains("is taken"), "{taken}");
    }
    assert!(swarm
        .channel(bob, &create)
        .unwrap_err()
        .contains("is taken"));
    for name in ["main", "7up", "a b", "", "ü"] {
        let input = json!({"action": "create", "name": name, "topic": "x"});
        assert!(swarm.channel(ann, &input).is_err(), "{name}");
    }
    let unknown = json!({"action": "create", "name": "new", "topic": "x", "members": ["zed"]});
    assert!(swarm.channel(ann, &unknown).unwrap_err().contains("zed"));
    let archive = json!({"action": "archive", "name": "side"});
    let archived = swarm.channel(ann, &archive).unwrap();
    assert_eq!(swarm.channel(ann, &archive).unwrap(), archived);
}

#[test]
fn racing_members_agree_on_a_channel_and_its_first_post() {
    let names: Vec<String> = (0..6).map(|n| format!("w{n}")).collect();
    let workers: Vec<&str> = names.iter().map(String::as_str).collect();
    let swarm = Swarm::new(&workers);
    let start = Barrier::new(workers.len());
    let created: Vec<bool> = std::thread::scope(|scope| {
        let all: Vec<_> = workers
            .iter()
            .map(|name| {
                let (swarm, start) = (&swarm, &start);
                scope.spawn(move || {
                    let create = json!({"action": "create", "name": "side", "topic": name});
                    start.wait();
                    let created = swarm.channel(Some(name), &create).is_ok();
                    let subscribe = json!({"action": "subscribe", "name": "side"});
                    for number in 0..5 {
                        let input = json!({"text": format!("{name}-{number}"), "channel": "side"});
                        let id = call(&format!("{name}-{number}"));
                        let board = |tool, input| swarm.binding.board(Some(name), tool, input, &id);
                        board("swarm_post_message", &input).unwrap();
                        if number == 2 {
                            board("swarm_channel", &subscribe).unwrap();
                        }
                    }
                    created
                })
            })
            .collect();
        all.into_iter().map(|one| one.join().unwrap()).collect()
    });
    assert_eq!(created.iter().filter(|created| **created).count(), 1);
    let run = swarm.run();
    let posts = run["post_index"].as_array().unwrap();
    assert_eq!(posts.len(), 36);
    let all = swarm
        .read(None, &json!({"channel": "side", "limit": 50}))
        .unwrap();
    for name in workers {
        // Each gets every post behind its own start, and no other one.
        let from = run["channels"]["side"]["subscribers"][name]
            .as_u64()
            .unwrap();
        let side_before = posts
            .iter()
            .filter(|post| post["seq"].as_u64().unwrap() <= from && post["channel"] == "side")
            .count();
        let page = swarm.binding.board(
            Some(name),
            "swarm_read_board",
            &json!({"limit": 50}),
            &call("r"),
        );
        let page = serde_json::from_str(&page.unwrap()).unwrap();
        let non_brief: Vec<_> = texts(&page)
            .into_iter()
            .filter(|text| !text.starts_with("Brief for "))
            .collect();
        assert_eq!(non_brief, all[side_before..], "{name}");
    }
}

#[test]
fn a_full_run_takes_no_new_channel_and_a_plain_one_saves_nothing_about_them() {
    let swarm = Swarm::new(&["ann"]);
    swarm.post(None, "main", "@ann go").unwrap();
    let run = swarm.run();
    assert_eq!(run["channels"], Value::Null);
    assert_eq!(run["post_index"][0]["channel"], Value::Null);
    let create = |name: &str| json!({"action": "create", "name": name, "topic": "x"});
    swarm.channel(None, &create("side")).unwrap();
    // As if many members had worked in this run before.
    let path = swarm.dir.path().join("session.tasks.json");
    let mut state: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let mut retired = state["collaboration"]["members"]["ann"].clone();
    retired["status"] = json!("killed");
    let used = state["collaboration"].to_string().len() + retired.to_string().len();
    retired["brief"] = json!("x".repeat(ROOM - used - 1000));
    state["collaboration"]["members"]["retired"] = retired;
    std::fs::write(&path, state.to_string()).unwrap();

    let topic = "x".repeat(160);
    let full = (0..10).find_map(|number| {
        let name = format!("c{number}");
        let input = json!({"action": "create", "name": name, "topic": topic});
        let full = swarm.channel(None, &input).err()?;
        assert!(full.contains("no room for more text"), "{full}");
        assert_eq!(swarm.run()["channels"][&name], Value::Null);
        Some(number)
    });
    assert!(full.is_some_and(|number| number > 0), "{full:?}");
    // To leave or to end one needs no room.
    for action in ["unsubscribe", "archive"] {
        let input = json!({"action": action, "name": "side"});
        swarm.channel(None, &input).unwrap();
    }
}

#[test]
fn reassigned_request_hides_earlier_secret_rounds_from_unprivileged_members() {
    const SECRET: &str = "SECRET-4711";
    let swarm = Swarm::new(&["ann", "bob", "eve", "other"]);
    let handoff = |actor: Option<&str>, input: Value| -> Result<Value, String> {
        let id = format!("h-{actor:?}-{input}-{}", swarm.run()["requests"]);
        match swarm.binding.handoff(actor, &input, &call(&id))? {
            Handoff::Page(page) => Ok(serde_json::from_str(&page).unwrap()),
            Handoff::Saved { receipt, .. } => Ok(receipt),
        }
    };
    swarm
        .channel(
            None,
            &json!({"action": "create", "name": "secret", "topic": "x", "members": ["ann", "bob"]}),
        )
        .unwrap();
    swarm.post(Some("ann"), "secret", SECRET).unwrap();

    // Round 1: ann -> bob with secret text, bob replies with secret text.
    let r1 = handoff(
        Some("ann"),
        json!({"action": "request", "to": "bob", "text": format!("use {SECRET}")}),
    )
    .unwrap();
    assert_eq!(r1["request_id"], "R1");
    handoff(
        Some("bob"),
        json!({"action": "reply", "request_id": "R1", "revision": 1, "text": format!("bob saw {SECRET}")}),
    )
    .unwrap();

    // Coordinator reassigns R1 to eve (unprivileged) with non-secret text.
    handoff(
        None,
        json!({"action": "request", "request_id": "R1", "revision": 1, "to": "eve", "text": "check public.rs"}),
    )
    .unwrap();

    // eve must not see round 1 in history, request_id lookup, or pending.
    let eve_hist = handoff(Some("eve"), json!({"action": "history"})).unwrap();
    assert!(!eve_hist.to_string().contains(SECRET), "{eve_hist}");
    assert_eq!(
        eve_hist["events"].as_array().unwrap().len(),
        1,
        "{eve_hist}"
    );
    assert_eq!(eve_hist["events"][0]["revision"], 2);

    let eve_r1 = handoff(
        Some("eve"),
        json!({"action": "history", "request_id": "R1"}),
    )
    .unwrap();
    assert!(!eve_r1.to_string().contains(SECRET), "{eve_r1}");
    assert_eq!(eve_r1["events"].as_array().unwrap().len(), 1, "{eve_r1}");

    let eve_pend = handoff(Some("eve"), json!({"action": "pending"})).unwrap();
    assert!(!eve_pend.to_string().contains(SECRET), "{eve_pend}");
    assert_eq!(eve_pend["requests"][0]["text"], "check public.rs");

    // Uninvolved member sees nothing and is refused on request_id lookup.
    let other_hist = handoff(Some("other"), json!({"action": "history"})).unwrap();
    assert_eq!(other_hist["events"], json!([]));
    assert!(handoff(
        Some("other"),
        json!({"action": "history", "request_id": "R1"}),
    )
    .is_err());

    // bob still sees round 1, coordinator sees all.
    let bob_hist = handoff(Some("bob"), json!({"action": "history"})).unwrap();
    assert!(bob_hist.to_string().contains(SECRET), "{bob_hist}");
    let coord_hist = handoff(None, json!({"action": "history"})).unwrap();
    assert_eq!(coord_hist["events"].as_array().unwrap().len(), 3);

    // Case B: coordinator (privileged) writes round 2 addressed to eve for R2 asked by unprivileged other.
    handoff(
        Some("other"),
        json!({"action": "request", "to": "bob", "text": "help"}),
    )
    .unwrap();
    handoff(
        None,
        json!({"action": "request", "request_id": "R2", "revision": 1, "to": "eve", "text": format!("check {SECRET}")}),
    )
    .unwrap();

    let other_pend = handoff(Some("other"), json!({"action": "pending"})).unwrap();
    assert!(!other_pend.to_string().contains(SECRET), "{other_pend}");
    assert_eq!(other_pend["requests"][0]["request_id"], "R2");
    assert_eq!(other_pend["requests"][0]["state"], "submitted");
    assert_eq!(other_pend["requests"][0]["from"], "other");
    assert_eq!(other_pend["requests"][0]["to"], "eve");

    // After eve replies, other sees eve's answer, but still not coordinator's secret question.
    handoff(
        Some("eve"),
        json!({"action": "reply", "request_id": "R2", "revision": 2, "text": "done"}),
    )
    .unwrap();
    let other_pend_after = handoff(Some("other"), json!({"action": "pending"})).unwrap();
    assert!(
        !other_pend_after.to_string().contains(SECRET),
        "{other_pend_after}"
    );
    assert_eq!(other_pend_after["requests"][0]["answer"], "done");
}

#[test]
fn unsubscribe_retains_unread_posts_and_calls_across_resubscribe() {
    let swarm = Swarm::new(&["ann", "bob"]);
    let (ann, bob) = (Some("ann"), Some("bob"));
    swarm
        .channel(
            ann,
            &json!({"action": "create", "name": "side", "topic": "x"}),
        )
        .unwrap();
    swarm
        .channel(bob, &json!({"action": "subscribe", "name": "side"}))
        .unwrap();

    // Two posts while bob is subscribed: #3 in #side, #4 in #side calling @#side.
    swarm.post(ann, "side", "before-leave").unwrap();
    swarm.post(ann, "side", "@#side call-before-leave").unwrap();

    // bob unsubscribes before reading #3 and #4.
    swarm
        .channel(bob, &json!({"action": "unsubscribe", "name": "side"}))
        .unwrap();
    // Posts after unsubscribe must not reach bob (and #6 in #main must not call bob).
    swarm.post(ann, "side", "while-away").unwrap();
    swarm.post(ann, "main", "@#side call-while-away").unwrap();

    assert_eq!(swarm.pending("bob"), 4);
    assert_eq!(
        swarm.news("bob"),
        [
            "before-leave",
            "@#side call-before-leave",
            "@#side call-while-away"
        ]
    );

    // Coordinator subscribes, receives an unread @#side call in #main, then unsubscribes:
    // the unread call must stay in status (`unread calls`).
    swarm
        .channel(None, &json!({"action": "subscribe", "name": "side"}))
        .unwrap();
    swarm.post(ann, "main", "@#side ping-coord").unwrap();
    swarm
        .channel(None, &json!({"action": "unsubscribe", "name": "side"}))
        .unwrap();
    assert!(
        swarm.status().contains("unread calls #7"),
        "{}",
        swarm.status()
    );

    // Re-subscribe bob at head=5, then another post arrives at #6.
    swarm
        .channel(bob, &json!({"action": "subscribe", "name": "side"}))
        .unwrap();
    swarm.post(ann, "side", "after-rejoin").unwrap();
    assert_eq!(swarm.news("bob"), ["@#side ping-coord", "after-rejoin"]);

    // Repeat with unread posts before unsubscribe, then re-subscribe BEFORE reading them.
    let swarm2 = Swarm::new(&["ann", "bob"]);
    swarm2
        .channel(
            Some("ann"),
            &json!({"action": "create", "name": "side", "topic": "x"}),
        )
        .unwrap();
    swarm2
        .channel(Some("bob"), &json!({"action": "subscribe", "name": "side"}))
        .unwrap();
    swarm2.post(Some("ann"), "side", "unread-one").unwrap();
    swarm2
        .channel(
            Some("bob"),
            &json!({"action": "unsubscribe", "name": "side"}),
        )
        .unwrap();
    swarm2.post(Some("ann"), "side", "gap-post").unwrap();
    swarm2
        .channel(Some("bob"), &json!({"action": "subscribe", "name": "side"}))
        .unwrap();
    swarm2.post(Some("ann"), "side", "after-two").unwrap();
    assert_eq!(swarm2.news("bob"), ["unread-one", "after-two"]);
}

#[test]
fn channel_list_does_not_suppress_passing_on_final_answer() {
    let swarm = Swarm::new(&["ann", "bob"]);
    swarm.done("bob");
    let ask = json!({"action": "request", "to": "bob", "text": "Is it ready?"});
    swarm
        .binding
        .handoff(Some("ann"), &ask, &call("ask"))
        .unwrap();
    swarm.binding.reserve("bob", "bob-2").unwrap();
    assert!(swarm.binding.requests_for("bob-2").unwrap().is_some());

    // bob only queries swarm_channel(action="list"), which must not trigger keep_report.
    swarm
        .tool(Some("bob-2"), "swarm_channel", &json!({"action": "list"}))
        .unwrap();

    let notes = swarm
        .binding
        .member_reported("bob-2", Some("bob-2".into()), None, false, "Yes, ready.")
        .unwrap()
        .join(" ");
    assert!(notes.contains("passed on to ann"), "{notes}");
}

#[test]
fn status_shows_unread_count_and_channel_board_hint_and_finish_allows_unfollowed_posts() {
    let swarm = Swarm::new(&["ann", "bob"]);
    swarm
        .channel(
            Some("ann"),
            &json!({"action": "create", "name": "side", "topic": "x"}),
        )
        .unwrap();
    // Unfollowed channel posts (non-mention) for coordinator and bob.
    swarm.post(Some("ann"), "side", "quiet-1").unwrap();
    swarm.post(Some("ann"), "side", "quiet-2").unwrap();
    swarm.post(Some("ann"), "main", "main-1").unwrap();

    let status = swarm.status();
    assert!(
        status.contains("coordinator read #0 · 3 unread"),
        "{status}"
    );
    assert!(status.contains("ann (worker)"), "{status}");
    assert!(status.contains("1 unread"), "{status}");
    assert!(
        status.contains("/swarm board #"),
        "expected /swarm board #channel hint in status: {status}"
    );

    // Finish succeeds with unfollowed channel posts, and reports unread mentions accurately.
    let _ws = WorkspaceRootScope::enter(swarm.dir.path().to_path_buf());
    std::fs::write(swarm.dir.path().join("ann.txt"), "ann\n").unwrap();
    std::fs::write(swarm.dir.path().join("bob.txt"), "bob\n").unwrap();
    swarm.post(Some("ann"), "main", "@bob final note").unwrap();
    swarm.done("ann");
    swarm.done("bob");
    let verifier = NewMember {
        name: "check".into(),
        role: "verifier".into(),
        brief: "Verify".into(),
        files: Vec::new(),
        depends_on: Vec::new(),
        required: true,
        model: None,
    };
    swarm.binding.enqueue(&verifier).unwrap();
    swarm.binding.activate_queued("check", "check-1").unwrap();
    let artifacts = swarm.binding.artifacts(&StdFsBackend).unwrap();
    swarm
        .binding
        .record_artifacts("check-1", artifacts)
        .unwrap();
    swarm
        .binding
        .member_done("check-1", Some("check-1".into()), Some("ok".into()))
        .unwrap();

    let finished = swarm
        .binding
        .manage("finish", &json!({}), &StdFsBackend)
        .unwrap();
    assert!(finished.contains("Unread mentions: bob (#6)"), "{finished}");
}

#[test]
fn public_brief_posts_are_atomic_deduplicated_bounded_and_scoped_to_channel() {
    let swarm = Swarm::new(&["ann"]);
    // Create a restricted channel #secret initially admitting only ann, and post an earlier #main note.
    swarm
        .channel(
            None,
            &json!({"action": "create", "name": "secret", "topic": "top", "members": ["ann"]}),
        )
        .unwrap();
    swarm.post(None, "main", "before bob").unwrap();

    // Oversized brief (> PAGE_BYTES JSON) is refused atomically without saving member or post.
    let head_before = swarm.run()["post_index"].as_array().unwrap().len();
    let too_large = NewMember {
        brief: "\u{1}".repeat(10_000),
        ..worker("too_big", "x")
    };
    let refused = swarm
        .binding
        .enqueue_in(&too_large, Some("secret"))
        .unwrap_err();
    assert!(refused.contains("board page limit"), "{refused}");
    assert!(refused.contains("Nothing was saved"), "{refused}");
    assert!(swarm.run()["members"].get("too_big").is_none());
    assert_eq!(
        swarm.run()["post_index"].as_array().unwrap().len(),
        head_before
    );

    // Unknown or archived channel on add is refused atomically before mutating state.
    let bad_chan = worker("bad", "Do work");
    let err = swarm
        .binding
        .enqueue_in(&bad_chan, Some("missing_chan"))
        .unwrap_err();
    assert!(err.contains("Unknown channel"), "{err}");
    assert!(swarm.run()["members"].get("bad").is_none());

    // Large brief (> TEXT_BYTES 4096, < PAGE_BYTES 40000) succeeds and admits/subscribes bob to #secret.
    let long_brief = format!("Implement {}", "a".repeat(9_000));
    let bob_spec = worker("bob", &long_brief);
    swarm.binding.enqueue_in(&bob_spec, Some("secret")).unwrap();

    // Verify withdraw + retry deduplicates the brief post cleanly without duplicates.
    swarm.binding.withdraw("bob").unwrap();
    swarm.binding.enqueue_in(&bob_spec, Some("secret")).unwrap();
    assert!(swarm
        .binding
        .existing_assignment_in("bob", "worker", &long_brief, None, Some("secret"))
        .unwrap()
        .is_some());
    let posts = swarm.run()["post_index"].as_array().unwrap().clone();
    let bob_briefs: Vec<_> = posts
        .iter()
        .filter(|p| p["kind"] == "brief" && p["channel"] == "secret")
        .collect();
    assert_eq!(bob_briefs.len(), 1, "{posts:#?}");
    let brief_seq = bob_briefs[0]["seq"].as_u64().unwrap();
    assert_eq!(swarm.run()["members"]["bob"]["read"], brief_seq);
    assert!(swarm.run()["channels"]["secret"]["members"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m == "bob"));

    // Activate bob: bob skips its own brief on startup, while later mentions are unread
    // and earlier #main history + #secret history remain readable via since=0 / channel.
    swarm.binding.activate_queued("bob", "bob").unwrap();
    assert_eq!(swarm.news("bob"), [""; 0]);
    let history = swarm.read(Some("bob"), &json!({"since": 0})).unwrap();
    assert!(history.iter().any(|t| t == "before bob"), "{history:?}");
    let secret_bob = swarm
        .read(Some("bob"), &json!({"channel": "secret"}))
        .unwrap();
    assert!(
        secret_bob
            .iter()
            .any(|t| t.starts_with("Brief for bob (worker): Implement ")),
        "{secret_bob:?}"
    );
    swarm.post(Some("ann"), "secret", "@bob start now").unwrap();
    assert_eq!(swarm.news("bob"), ["@bob start now"]);
    // Coordinator also sees the brief post in #secret.
    let secret_hist = swarm.read(None, &json!({"channel": "secret"})).unwrap();
    assert!(
        secret_hist[0].starts_with("Brief for bob (worker): Implement "),
        "{secret_hist:?}"
    );
}

#[test]
fn structured_status_separates_requests_progress_done_and_verification() {
    let swarm = Swarm::new(&["ann"]);
    swarm.post(Some("ann"), "main", "Halfway done").unwrap();
    swarm
        .post(Some("ann"), "main", "@coordinator [done] Completed.")
        .unwrap();
    swarm
        .binding
        .handoff(
            None,
            &json!({"action": "request", "to": "ann", "text": "Which port?"}),
            &call("ask"),
        )
        .unwrap();
    let _ws = WorkspaceRootScope::enter(swarm.dir.path().to_path_buf());
    std::fs::write(swarm.dir.path().join("ann.txt"), "v1\n").unwrap();
    swarm.done("ann");
    let check = NewMember {
        name: "verify".into(),
        role: "verifier".into(),
        brief: "Verify".into(),
        files: Vec::new(),
        depends_on: Vec::new(),
        required: true,
        model: None,
    };
    swarm.binding.enqueue(&check).unwrap();
    swarm.binding.activate_queued("verify", "verify-1").unwrap();
    let artifacts = swarm.binding.artifacts(&StdFsBackend).unwrap();
    swarm
        .binding
        .record_artifacts("verify-1", artifacts)
        .unwrap();
    swarm
        .binding
        .member_done(
            "verify-1",
            Some("verify-1".into()),
            Some("all green".into()),
        )
        .unwrap();

    // Assign follow-up work via prepare_return so revision advances and Verification shows outdated reason.
    swarm
        .binding
        .prepare_return("ann", "fix", &["ann.txt".into()], "ann-2")
        .unwrap();
    swarm.done("ann-2");
    let status = swarm.status();
    for section in [
        "Requests: 1 open, 0 resolved",
        "  States: submitted 1, read/pending 0, replied 0, rejected 0, blocked/exception 0",
        "Progress posts: 1 (#2 @ann)",
        "Completion posts ([done]): 1 (#3 @ann)",
        "Verification:\n  - verify (verifier) delivered · evidence outdated · outdated: work was assigned after the check",
    ] {
        assert!(status.contains(section), "missing {section} in:\n{status}");
    }
}

#[test]
fn withdraw_revokes_restricted_channel_access_and_tail_brief_and_brief_fits_page_matches_fit_budget(
) {
    let swarm = Swarm::new(&["ann"]);
    swarm
        .channel(
            None,
            &json!({"action": "create", "name": "secret", "topic": "restricted", "members": ["ann"]}),
        )
        .unwrap();

    // Queued rollback (pre-claim failure) and failed-launch rollback (post-claim failure) both revoke
    // newly granted restricted channel membership/subscription and retract the orphan brief post.
    swarm
        .binding
        .enqueue_in(&worker("carol", "Secret carol"), Some("secret"))
        .unwrap();
    swarm.binding.withdraw("carol").unwrap();

    swarm
        .binding
        .enqueue_in(&worker("bob", "Secret bob"), Some("secret"))
        .unwrap();
    swarm.binding.activate_queued("bob", "bob-1").unwrap();
    swarm
        .binding
        .release_launch("bob-1", "spawn failed")
        .unwrap();
    swarm.binding.withdraw("bob").unwrap();

    let run = swarm.run();
    assert_eq!(run["channels"]["secret"]["members"], json!(["ann"]));
    assert!(run["channels"]["secret"]["subscribers"]
        .get("bob")
        .is_none());
    assert!(run["channels"]["secret"]["subscribers"]
        .get("carol")
        .is_none());
    assert_eq!(
        swarm.read(None, &json!({"channel": "secret"})).unwrap(),
        Vec::<String>::new()
    );

    // Re-adding bob in #main must NOT inherit #secret access from the withdrawn attempt.
    swarm
        .binding
        .enqueue_in(&worker("bob", "Public bob"), None)
        .unwrap();
    swarm.binding.activate_queued("bob", "bob-2").unwrap();
    assert!(
        swarm
            .read(Some("bob"), &json!({"channel": "secret"}))
            .is_err(),
        "withdrawn member re-added in #main must not read #secret"
    );

    // Boundary check: brief_fits_page uses +128 reserve matching check_post_page_fit/fit.
    // Raw brief <= 16384 bytes can still serialize near PAGE_BYTES via JSON escaping (\x01 -> \u0001).
    let danger_brief = "\x01".repeat(6_640);
    let err = swarm
        .binding
        .enqueue_in(&worker("ed", &danger_brief), None)
        .unwrap_err();
    assert!(
        err.contains("board page limit"),
        "expected board page limit error inside PAGE_BYTES-128..PAGE_BYTES-64 danger zone, got: {err}"
    );
    let valid_brief = "\x01".repeat(6_625);
    swarm
        .binding
        .enqueue_in(&worker("ed", &valid_brief), None)
        .unwrap();
    let collect_all = |channel: Option<&str>| {
        let mut out = Vec::new();
        let mut since = 0u64;
        loop {
            let mut input = json!({"since": since});
            if let Some(ch) = channel {
                input["channel"] = json!(ch);
            }
            let page = swarm.tool(None, "swarm_read_board", &input).unwrap();
            out.extend(texts(&page));
            if !page["has_more"].as_bool().unwrap_or(false) {
                break;
            }
            since = page["next"].as_u64().unwrap();
        }
        out
    };
    assert!(collect_all(None).iter().any(|t| t.contains(&valid_brief)));
    assert!(collect_all(Some("main"))
        .iter()
        .any(|t| t.contains(&valid_brief)));
}

#[test]
fn retract_brief_post_keeps_board_head_monotonic_and_cursors_valid() {
    let swarm = Swarm::new(&["ann"]);
    // seq 1 is ann's brief; enqueue bob -> brief at seq 2; ann posts seq 3.
    swarm
        .binding
        .enqueue_in(&worker("bob", "Brief seq 2"), None)
        .unwrap();
    let p3 = swarm
        .post(Some("ann"), "main", "post between add and withdraw")
        .unwrap();
    assert_eq!(p3["seq"], json!(3));
    assert_eq!(
        swarm.read(None, &json!({"since": 2})).unwrap(),
        ["post between add and withdraw"]
    );

    // Launch fails and bob is withdrawn -> brief seq 2 is retracted from post_index.
    swarm.binding.withdraw("bob").unwrap();

    // A reader whose cursor already reached 3 must NOT fail with "Cursor exceeds board head",
    // and the next post must allocate seq 4 (not duplicate 3).
    assert_eq!(
        swarm.read(None, &json!({"since": 3})).unwrap(),
        Vec::<String>::new()
    );
    let p4 = swarm
        .post(Some("ann"), "main", "post after withdraw")
        .unwrap();
    assert_eq!(p4["seq"], json!(4), "retract must not reuse seq 3: {p4}");
    assert_eq!(
        swarm.read(None, &json!({"since": 3})).unwrap(),
        ["post after withdraw"]
    );
    assert_eq!(
        swarm.read(None, &json!({"since": 0})).unwrap(),
        [
            "Brief for ann (worker): Do it",
            "post between add and withdraw",
            "post after withdraw",
        ]
    );

    // Tail retract case: cursor reads tail brief seq 5, then carol is withdrawn -> cursor 5 stays valid.
    swarm
        .binding
        .enqueue_in(&worker("carol", "Brief seq 5"), None)
        .unwrap();
    assert_eq!(
        swarm.read(None, &json!({"since": 4})).unwrap(),
        ["Brief for carol (worker): Brief seq 5"]
    );
    swarm.binding.withdraw("carol").unwrap();
    assert_eq!(
        swarm.read(None, &json!({"since": 5})).unwrap(),
        Vec::<String>::new()
    );
    let p6 = swarm
        .post(Some("ann"), "main", "post after tail withdraw")
        .unwrap();
    assert_eq!(p6["seq"], json!(6));
}

#[test]
fn numbered_groups_brief_dedup_retry_and_validation() {
    use runtime::collaboration::GroupShard;

    // Teamwork refuses numbered groups.
    let dir = tempfile::tempdir().unwrap();
    config_home::use_own_config_home();
    init_workspace_flags(dir.path(), BTreeMap::from([("teamwork".to_owned(), true)]));
    let path = dir.path().join("session.jsonl");
    let session = Session::new()
        .with_persistence_path(path.clone())
        .with_workspace_root(dir.path().to_path_buf());
    session.save_to_path(&path).unwrap();
    let tw_store = session.task_store().unwrap();
    tw_store.collaborate(Mode::Teamwork, "work").unwrap();
    tw_store.collaborate(Mode::Teamwork, "approve").unwrap();
    let tw_binding = TaskTurn::begin(tw_store, None)
        .unwrap()
        .0
        .collaboration
        .unwrap();
    let tw_shards = vec![GroupShard {
        member: worker("dev-1", "do"),
        channel: None,
    }];
    assert!(tw_binding
        .enqueue_group("dev", "do", None, true, &tw_shards)
        .is_err());

    // Swarm: count > 1 with overlapping files refuses atomically.
    let swarm = Swarm::new(&["ann"]);
    let bad_shards = vec![
        GroupShard {
            member: worker("dev-1", "Shared work"),
            channel: None,
        },
        GroupShard {
            member: worker("dev-2", "Shared work"),
            channel: None,
        },
    ];
    assert!(swarm
        .binding
        .enqueue_group("dev", "Shared work", None, true, &bad_shards)
        .is_err());
    assert!(swarm.run()["groups"].is_null());

    // Capacity check refuses atomically before admitting any shard.
    let too_many: Vec<GroupShard> = (1..=32)
        .map(|i| GroupShard {
            member: GroupShard {
                member: NewMember {
                    name: format!("big-{i}"),
                    role: "worker".into(),
                    brief: "Too many".into(),
                    files: Vec::new(),
                    depends_on: Vec::new(),
                    required: true,
                    model: None,
                },
                channel: None,
            }
            .member,
            channel: None,
        })
        .collect();
    assert!(swarm
        .binding
        .enqueue_group("big", "Too many", None, true, &too_many)
        .is_err());
    assert!(swarm.run()["members"].get("big-1").is_none());
}

#[test]
fn numbered_groups_brief_dedup_and_partial_retry() {
    use runtime::collaboration::GroupShard;

    let swarm = Swarm::new(&["ann"]);
    // Homogeneous group dev (dev-1, dev-2): single brief post, initial read skips brief,
    // partial failure + retry emits zero duplicate brief posts.
    let shards = vec![
        GroupShard {
            member: NewMember {
                name: "dev-1".into(),
                role: "worker".into(),
                brief: "Implement group task".into(),
                files: Vec::new(),
                depends_on: Vec::new(),
                required: true,
                model: None,
            },
            channel: None,
        },
        GroupShard {
            member: NewMember {
                name: "dev-2".into(),
                role: "worker".into(),
                brief: "Implement group task".into(),
                files: Vec::new(),
                depends_on: Vec::new(),
                required: true,
                model: None,
            },
            channel: None,
        },
    ];
    let first = swarm
        .binding
        .enqueue_group("dev", "Implement group task", None, true, &shards)
        .unwrap();
    assert_eq!(first.to_start, ["dev-1", "dev-2"]);
    assert_eq!(first.existing, []);

    swarm.binding.activate_queued("dev-1", "dev-1").unwrap();
    swarm.binding.withdraw("dev-2").unwrap();

    // Retry reuses dev-1 and only enqueues dev-2 with NO duplicate brief post.
    let retry = swarm
        .binding
        .enqueue_group("dev", "Implement group task", None, true, &shards)
        .unwrap();
    assert_eq!(retry.to_start, ["dev-2"]);
    assert_eq!(retry.existing.len(), 1);
    assert_eq!(retry.existing[0].0, "dev-1");

    let brief_count = swarm
        .read(None, &json!({"since": 0}))
        .unwrap()
        .into_iter()
        .filter(|t| t.contains("Brief for group dev"))
        .count();
    assert_eq!(brief_count, 1, "retry must not duplicate group brief");
    assert_eq!(swarm.news("dev-1"), [""; 0]);
    swarm.binding.activate_queued("dev-2", "dev-2").unwrap();
    assert_eq!(swarm.news("dev-2"), [""; 0]);
}

fn add_active_member(swarm: &Swarm, name: &str, role: &str) {
    swarm
        .binding
        .enqueue(&NewMember {
            name: name.into(),
            role: role.into(),
            brief: "Do it".into(),
            files: Vec::new(),
            depends_on: Vec::new(),
            required: true,
            model: None,
        })
        .unwrap();
    swarm.binding.activate_queued(name, name).unwrap();
}

#[test]
fn mention_resolution_order_ambiguity_retired_guard_dedup_and_existing_verifier() {
    use runtime::collaboration::GroupShard;

    let swarm = Swarm::new(&[]);
    for name in ["Alice", "alice", "Bob", "dev-extra", "team"] {
        add_active_member(&swarm, name, "worker");
    }
    // Retire "team" before registering group "team" to test retired member guard.
    swarm.done("team");
    swarm
        .binding
        .manage("kill", &json!({"name": "team"}), &StdFsBackend)
        .unwrap();

    // Register group "dev" (dev-1, dev-2) and group "team" (team-1, team-2).
    for g in ["dev", "team"] {
        let shards = (1..=2)
            .map(|i| GroupShard {
                member: NewMember {
                    name: format!("{g}-{i}"),
                    role: "worker".into(),
                    brief: "Work".into(),
                    files: Vec::new(),
                    depends_on: Vec::new(),
                    required: true,
                    model: None,
                },
                channel: None,
            })
            .collect::<Vec<_>>();
        swarm
            .binding
            .enqueue_group(g, "Work", None, true, &shards)
            .unwrap();
        for i in 1..=2 {
            let name = format!("{g}-{i}");
            swarm.binding.activate_queued(&name, &name).unwrap();
            swarm.done(&name);
        }
    }
    for name in ["Alice", "alice", "Bob", "dev-extra"] {
        swarm.done(name);
    }

    // Active verifier and killed verifier.
    for v in ["inspector-1", "inspector-old"] {
        swarm
            .binding
            .enqueue(&NewMember {
                name: v.into(),
                role: "verifier".into(),
                brief: "Check".into(),
                files: Vec::new(),
                depends_on: Vec::new(),
                required: true,
                model: None,
            })
            .unwrap();
        swarm.binding.activate_queued(v, v).unwrap();
        swarm.done(v);
    }
    swarm
        .binding
        .manage("kill", &json!({"name": "inspector-old"}), &StdFsBackend)
        .unwrap();

    // 1. Ambiguous case-insensitive @ALICE wakes nobody and reports candidates.
    let amb = swarm.post(None, "main", "@ALICE ambiguous check").unwrap();
    assert_eq!(
        amb["ambiguous"],
        json!([{"mention": "ALICE", "candidates": ["Alice", "alice"]}])
    );
    assert!(swarm.pending("Alice").is_null());
    assert!(swarm.pending("alice").is_null());

    // 2. Exact match @alice wakes only alice.
    swarm.post(None, "main", "@alice exact").unwrap();
    assert!(swarm.pending("Alice").is_null());
    assert!(swarm.pending("alice").is_number());

    // 3. Case-insensitive unique @BOB wakes Bob.
    swarm.post(None, "main", "@BOB unique ci").unwrap();
    assert!(swarm.pending("Bob").is_number());

    // 4. Retired member @team does NOT fall through to group "team".
    let retired_hit = swarm.post(None, "main", "@team check").unwrap();
    assert_eq!(retired_hit["unmatched"], json!(["team"]));
    assert!(swarm.pending("team-1").is_null());
    assert!(swarm.pending("team-2").is_null());

    // 5. Existing active verifier @inspector-1 is NOT unmatched and does NOT set pending;
    // killed verifier @inspector-old IS unmatched.
    let ver = swarm
        .post(None, "main", "@inspector-1 @inspector-old check")
        .unwrap();
    assert_eq!(ver["unmatched"], json!(["inspector-old"]));
    assert!(swarm.pending("inspector-1").is_null());

    // 6. Group @dev wakes dev-1 and dev-2 without waking dev-extra;
    // mentioning @dev + @dev-1 deduplicates cleanly.
    let grp = swarm.post(None, "main", "@dev @dev-1 batch").unwrap();
    assert!(grp.get("unmatched").is_none(), "{grp}");
    assert_eq!(swarm.pending("dev-1"), grp["seq"]);
    assert_eq!(swarm.pending("dev-2"), grp["seq"]);
    assert!(swarm.pending("dev-extra").is_null());

    // 7. Restricted channel blocks group call if any active group member cannot read it.
    swarm
        .channel(
            None,
            &json!({"action": "create", "name": "secret", "topic": "priv", "members": ["dev-1"]}),
        )
        .unwrap();
    let err = swarm
        .post(None, "secret", "@dev private update")
        .unwrap_err();
    assert!(err.contains("may not see #secret"), "{err}");
}

#[test]
fn crashed_generation_one_shard_keeps_held_and_written_on_group_retry() {
    use runtime::collaboration::GroupShard;

    let swarm = Swarm::new(&["ann"]);
    let shards = vec![
        GroupShard {
            member: NewMember {
                name: "dev-1".into(),
                role: "worker".into(),
                brief: "Shard 1".into(),
                files: vec!["dev1.txt".into()],
                depends_on: Vec::new(),
                required: true,
                model: None,
            },
            channel: None,
        },
        GroupShard {
            member: NewMember {
                name: "dev-2".into(),
                role: "worker".into(),
                brief: "Shard 2".into(),
                files: vec!["dev2.txt".into()],
                depends_on: Vec::new(),
                required: true,
                model: None,
            },
            channel: None,
        },
    ];
    swarm
        .binding
        .enqueue_group("dev", "", None, false, &shards)
        .unwrap();
    swarm.binding.activate_queued("dev-1", "dev-1").unwrap();
    swarm.binding.record_write("dev-1", "dev1.txt").unwrap();
    // Simulate a worker crash after actually running and writing a file (sets ran() == true and held = Some).
    swarm.binding.member_done("dev-1", None, None).unwrap();
    swarm.binding.withdraw("dev-2").unwrap();

    // Retrying enqueue_group must refuse instead of wiping crashed dev-1's held/written state.
    assert!(
        swarm
            .binding
            .enqueue_group("dev", "", None, false, &shards)
            .is_err(),
        "retrying group add must refuse when a generation-1 shard actually ran and crashed"
    );
    let dev1 = &swarm.run()["members"]["dev-1"];
    assert_eq!(dev1["status"], json!("failed"));
    assert!(dev1["held"].is_array(), "held files lost: {dev1:#}");
    assert_eq!(dev1["written"], json!(["dev1.txt"]), "{dev1:#}");
}
