//! A member that calls the coordinator on the board or with a request gets it a
//! turn, and only one for the same cause.
#[path = "support/acp_pty.rs"]
mod acp_pty;
mod common;
#[path = "support/team.rs"]
mod team;

use acp_pty::Host;
use common::TestEnv;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use team::{exit, saved_run, wait_for, Team};

const START: &str = "PARITY_SCENARIO:single_turn_text start";
const STALLED: &str = "nobody is at work";
const CALL: &str = "Board posts that call you: #2 from @caller. Read the board with swarm_read_board. Then decide. If you have already dealt with this, end your turn.";
const CALL_AFTER_OTHER: &str = "Board posts that call you: #3 from @caller. Read the board with swarm_read_board. Then decide. If you have already dealt with this, end your turn.";
const RESULT: &str = "<task-notification>";
/// Begins the input that names results without their texts.
const NOTE: &str = "Results that you have not read";

/// Ends blocked commands even if an assertion fails first.
struct ReleaseOnDrop(PathBuf);

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        for name in [
            "post",
            "ask",
            "end",
            "end-again",
            "end-other",
            "end-lead",
            "gate",
        ] {
            let _ = std::fs::write(self.0.join(name), "");
        }
    }
}

fn block(marker: &str, release: &str) -> Value {
    let command = format!("touch {marker}; until [ -e {release} ]; do sleep 0.05; done");
    json!({"id": marker, "name": "bash", "input": {"command": command}})
}

/// A tool of the coordinator that touches `busy` and ends with `end-lead`. The
/// session has to start after this.
fn look(env: &TestEnv) -> String {
    let hook = "[ \"$HOOK_TOOL_NAME\" != glob_search ] || { touch busy; until [ -e end-lead ]; do sleep 0.05; done; }";
    let settings = json!({"hooks": {"PreToolUse": [hook]}});
    let config = env.workspace_root().join(".nexus/sudocode");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(config.join("settings.json"), settings.to_string()).unwrap();
    env.tool_batch_prompt(&json!([look_call()]))
}

fn look_call() -> Value {
    json!({"id": "look", "name": "glob_search", "input": {"pattern": "*.none"}})
}

fn post(text: &str) -> Value {
    json!({"id": "post", "name": "swarm_post_message", "input": {"text": text}})
}

/// What each request adds for the model to answer, if `text` is in it: the texts of
/// the messages behind its last reply. A turn has as many of them as inputs, because
/// its later requests end with the results of tools. A result that arrives while the
/// turn starts is a message of its own behind the input.
fn inputs(env: &TestEnv, text: &str) -> Vec<String> {
    let added = |body: &String| {
        let body: Value = serde_json::from_str(body).unwrap();
        let messages = body["messages"].as_array().unwrap();
        let replied = messages.iter().rposition(|m| m["role"] == "assistant");
        let added = &messages[replied.map_or(0, |at| at + 1)..];
        let texts = added.iter().flat_map(|message| match &message["content"] {
            Value::Array(blocks) => blocks.iter().filter_map(|b| b["text"].as_str()).collect(),
            content => Vec::from_iter(content.as_str()),
        });
        texts.collect::<Vec<_>>().join("\n")
    };
    let bodies = env.captured_message_bodies();
    let mut found: Vec<_> = bodies.iter().map(added).collect();
    found.retain(|added| added.contains(text));
    found
}

fn until(what: &str, mut test: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !test() {
        assert!(Instant::now() < deadline, "missing: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn wait_for_input(team: &Team, text: &str) -> String {
    until(text, || !inputs(&team.env, text).is_empty());
    inputs(&team.env, text).remove(0)
}

/// A run with an idle coordinator, whose worker `caller` makes `calls` once the
/// file `post` exists.
fn start(name: &str, calls: &[Value]) -> (Team, ReleaseOnDrop) {
    start_in(TestEnv::new_mock(name), calls)
}

fn start_in(env: TestEnv, calls: &[Value]) -> (Team, ReleaseOnDrop) {
    let release = ReleaseOnDrop(env.workspace_root().to_path_buf());
    let mut team = Team::start(env, "swarm", START);
    let mut script = vec![block("ready", "post")];
    script.extend_from_slice(calls);
    add(&mut team, "caller", &json!(script));
    wait_for(&release.0.join("ready"));
    (team, release)
}

/// Add a worker and wait for the end of the turn that does it.
fn add(team: &mut Team, name: &str, calls: &Value) {
    let brief = team.env.tool_batch_prompt(calls);
    let input = json!({"action": "add", "name": name, "brief": brief});
    let batch = json!([{"id": format!("add-{name}"), "name": "swarm", "input": input}]);
    let line = team.env.tool_batch_prompt(&batch);
    team.turn(&line);
}

/// Wait until the result of `name` is merged with its call.
fn wait_until_unread(team: &Team, name: &str) {
    until("the unread result", || {
        team.member(name)["unread_results"].is_array()
    });
}

fn read_board(team: &mut Team) {
    let read = json!([{"id": "read", "name": "swarm_read_board", "input": {}}]);
    let read = team.env.tool_batch_prompt(&read);
    team.turn(&read);
}

fn release(place: &ReleaseOnDrop, name: &str) {
    std::fs::write(place.0.join(name), "").unwrap();
}

#[test]
fn a_call_starts_a_turn_while_the_member_works_on() {
    let calls = [post("@coordinator which one?"), block("posted", "end")];
    let (mut team, place) = start("coordinator-wake-idle", &calls);
    release(&place, "post");
    team.expect("Call for the coordinator: #2 from @caller", "the call");
    wait_for(&place.0.join("posted"));
    let told = wait_for_input(&team, CALL);
    assert!(told.ends_with(CALL), "{told}");
    assert_eq!(team.member("caller")["status"], "working");
    team.cli.send("/swarm status\r").unwrap();
    team.expect("coordinator read #0 · unread calls #2", "status");

    // Nobody is at work after this result, so it still gets a turn of its own.
    assert_eq!(inputs(&team.env, RESULT).len(), 0);
    release(&place, "end");
    wait_for_input(&team, RESULT);
    // That turn does nothing about it, and then the user has to act.
    let unread = "Posts that call the coordinator and that it has not read: #2 from @caller. The next step is for coordinator: read the board with swarm_read_board.";
    team.expect_stall(unread);
    assert_eq!(inputs(&team.env, CALL).len(), 1);

    // The call stays unread until the post is really read.
    team = team.killed_and_resumed();
    team.turn("/swarm resume");
    team.cli.send("/swarm status\r").unwrap();
    team.expect("coordinator read #0 · unread calls #2", "after a restart");
    // The state is the same, so there was no other notice. The coordinator still
    // has to be told.
    assert_eq!(team.shows(STALLED), 0);
    let told = wait_for_input(&team, &format!("Nobody is at work now: \"{unread}\""));
    assert!(told.contains("Act on that first"), "{told}");
    read_board(&mut team);
    team.expect_stall(
        "No verifier has approved the work yet. The next step is for coordinator: add a verifier.",
    );
    team.cli.send("/swarm status\r").unwrap();
    team.expect("coordinator read #2", "after reading");
    let screen = team.cli.render(common::screen_contents);
    let line = screen.lines().find(|line| line.contains("read #2"));
    assert!(!line.unwrap().contains("unread"), "{screen}");

    // A post that calls nobody brings no other notice, also once it is read.
    let noticed = team.run()["stall_notice"].clone();
    assert!(noticed.is_string(), "{noticed}");
    let note = team.env.tool_batch_prompt(&json!([post("Tabs it is.")]));
    team.turn(&note);
    read_board(&mut team);
    team.cli.send("/swarm status\r").unwrap();
    team.expect("coordinator read #3", "after another post");
    assert_eq!(team.run()["stall_notice"], noticed);
    exit(team.cli);
}

#[test]
fn a_call_and_the_result_of_its_sender_are_one_input() {
    let calls = [post("@coordinator [done] The parser works.")];
    let (mut team, place) = start("coordinator-wake-merge", &calls);
    add(&mut team, "other", &json!([block("other", "end-other")]));
    wait_for(&place.0.join("other"));
    release(&place, "post");
    team.expect("Call for the coordinator: #3 from @caller", "the call");
    wait_for_input(&team, CALL_AFTER_OTHER);
    team.wait_for_status("caller", "waiting");

    // Results arrive in order, so that of the caller would be first.
    release(&place, "end-other");
    let result = wait_for_input(&team, RESULT);
    assert_eq!(result.matches(RESULT).count(), 1, "{result}");
    assert!(result.contains("other"), "{result}");
    assert_eq!(inputs(&team.env, RESULT).len(), 1);
    assert_eq!(inputs(&team.env, CALL_AFTER_OTHER).len(), 1);
    exit(team.cli);
}

/// Run one call of the coordinator in a turn. A turn that starts by itself then
/// runs the calls that `script.json` holds at that time.
fn lead(team: &mut Team, id: &str, tool: &str, input: &Value) {
    let script = team.env.workspace_root().join("script.json");
    let calls = json!([{"id": id, "name": tool, "input": input}]);
    std::fs::write(&script, calls.to_string()).unwrap();
    let batch = format!("TOOL_BATCH:{}", json!({"calls_path": script}));
    let batch = team.env.prompt(&batch, "tool_concurrency");
    team.turn(&batch);
}

#[test]
fn a_coordinator_that_waits_for_any_post_gets_the_next_one() {
    let news = |id: &str, text: &str| {
        let input = json!({ "text": text });
        json!({"id": id, "name": "swarm_post_message", "input": input})
    };
    let calls = [
        news("first", "The lexer works."),
        block("posted", "ask"),
        news("second", "The parser works."),
        block("asked", "end"),
        news("third", "The printer works."),
    ];
    let (mut team, place) = start("coordinator-wake-any-post", &calls);
    let any = json!({"mentions_only": false});
    lead(&mut team, "any", "swarm_wait", &any);
    // The next wait takes the place of that one.
    lead(&mut team, "mention", "swarm_wait", &json!({}));
    release(&place, "post");
    wait_for(&place.0.join("posted"));

    // It gets what came meanwhile, and then waits for the next post.
    lead(&mut team, "news", "swarm_wait", &any);
    let parked = r#"{\"parked\":true,\"since\":0}"#;
    for wait in ["any", "mention"] {
        assert!(result_of(&team.env, wait).contains(parked), "{wait}");
    }
    assert!(result_of(&team.env, "news").contains("The lexer works."));
    lead(&mut team, "again", "swarm_wait", &any);
    let script = json!([{"id": "read", "name": "swarm_read_board", "input": {}}]);
    std::fs::write(place.0.join("script.json"), script.to_string()).unwrap();
    release(&place, "ask");
    // It gets this one because it waits for any, not because the post calls it.
    let told = wait_for_input(&team, "New board posts: #3 from @caller.");
    assert!(told.contains("swarm_read_board"), "{told}");
    until("the reading", || {
        let bodies = team.env.captured_message_bodies().concat();
        bodies.contains(r#""tool_use_id":"read""#)
    });
    assert!(result_of(&team.env, "read").contains("The parser works."));
    wait_for(&place.0.join("asked"));
    // The wait is over, because a turn has read that post.
    release(&place, "end");
    team.wait_for_status("caller", "waiting");
    for (id, wakes) in [("first", false), ("second", true), ("third", false)] {
        let receipt = result_of(&team.env, id);
        assert_eq!(receipt.contains("wakes"), wakes, "{id}: {receipt}");
    }
    wait_for_input(&team, RESULT);
    assert_eq!(inputs(&team.env, "New board posts").len(), 1);
    assert_eq!(inputs(&team.env, "Board posts that call you").len(), 0);
    exit(team.cli);
}

/// The input of the one more step of a turn that would leave the user without an answer.
const UNANSWERED: &str = "the user has got no answer";
const ANSWER: &str = "Concurrency batch done.";

fn wait_call(id: &str) -> Value {
    json!({"id": id, "name": "swarm_wait", "input": {}})
}

/// A wait of the coordinator ends its turn, also if the user asked it something.
#[test]
fn a_question_gets_an_answer_from_a_coordinator_that_waits() {
    let env = TestEnv::new_mock("coordinator-wake-question");
    let requests = |env: &TestEnv| env.captured_message_bodies().len();
    // The user sees that the run starts.
    let begin = env.tool_batch_prompt(&json!([wait_call("begin")]));
    let mut team = Team::start(env, "swarm", &begin);
    assert_eq!(requests(&team.env), 1);
    team.turn("/swarm resume");
    assert_eq!(inputs(&team.env, UNANSWERED).len(), 0);

    let before = requests(&team.env);
    lead(&mut team, "asked", "swarm_wait", &json!({}));
    assert_eq!(requests(&team.env), before + 2);
    assert_eq!(inputs(&team.env, UNANSWERED).len(), 1);
    assert_eq!(team.shows(ANSWER), 1);

    // A tool that it calls instead does not run, and the turn ends all the same.
    // A repeated ID makes the mock send the second call in the next response.
    let before = requests(&team.env);
    let touch = json!({"command": "touch too-late"});
    let late = json!({"id": "late", "name": "bash", "input": touch});
    team.turn(
        &team
            .env
            .tool_batch_prompt(&json!([wait_call("late"), late])),
    );
    assert_eq!(requests(&team.env), before + 2);
    assert!(!team.env.workspace_root().join("too-late").exists());

    // What it says beside the wait is an answer.
    let before = requests(&team.env);
    let mut says = wait_call("says");
    says["stream_prelude"] = json!("Half of it is done.");
    team.turn(&team.env.tool_batch_prompt(&json!([says])));
    assert_eq!(team.shows("Half of it is done."), 1);
    assert_eq!(requests(&team.env), before + 1);

    // Nobody asked something in a turn that starts by itself.
    let place = ReleaseOnDrop(team.env.workspace_root().to_path_buf());
    let calls = json!([block("ready", "post"), post("@coordinator look")]);
    add(&mut team, "caller", &calls);
    wait_for(&place.0.join("ready"));
    lead(&mut team, "again", "swarm_wait", &json!({}));
    assert_eq!(inputs(&team.env, UNANSWERED).len(), 3);
    let script = json!([
        {"id": "read", "name": "swarm_read_board", "input": {}},
        {"id": "woken", "name": "glob_search", "input": {"pattern": "*.none"}},
        wait_call("parked")
    ]);
    std::fs::write(place.0.join("script.json"), script.to_string()).unwrap();
    release(&place, "post");
    team.expect(STALLED, "the end of the run's work");
    assert_ne!(inputs(&team.env, CALL), Vec::<String>::new());
    assert_eq!(inputs(&team.env, UNANSWERED).len(), 3);
    exit(team.cli);
}

/// The turn started by itself, and then the user wrote into it.
#[test]
fn a_question_in_a_turn_that_a_member_started_gets_an_answer() {
    let env = TestEnv::new_mock("coordinator-wake-steered");
    look(&env);
    // Its result would go on with the turn like an answer.
    let calls = [post("@coordinator look"), block("posted", "end")];
    let (mut team, place) = start_in(env, &calls);
    lead(&mut team, "begin", "swarm_wait", &json!({}));
    let before = inputs(&team.env, UNANSWERED).len();
    // The second call holds the turn that the post starts. The wait of the user's
    // message has nothing to read after the first, so it ends the turn.
    let read = json!({"id": "read", "name": "swarm_read_board", "input": {}});
    let held = json!([read, look_call()]);
    std::fs::write(place.0.join("script.json"), held.to_string()).unwrap();
    release(&place, "post");
    wait_for_input(&team, CALL);
    wait_for(&place.0.join("busy"));
    let question = team.env.tool_batch_prompt(&json!([wait_call("steered")]));
    team.cli.send(&format!("{question}\r")).unwrap();
    common::expect_screen(
        &team.cli,
        |screen| screen.contains("steering: "),
        Duration::from_secs(20),
        "the message of the user in the turn",
    );
    release(&place, "end-lead");
    until("the answer", || {
        inputs(&team.env, UNANSWERED).len() == before + 1
    });
    release(&place, "end");
    team.expect(STALLED, "the end of the run's work");
    exit(team.cli);
}

/// The turn started by itself and emitted text before the user wrote into it.
#[test]
fn a_question_after_earlier_text_in_a_member_turn_gets_an_answer() {
    let env = TestEnv::new_mock("coordinator-wake-steered-prelude");
    look(&env);
    let calls = [post("@coordinator look"), block("posted", "end")];
    let (mut team, place) = start_in(env, &calls);
    lead(&mut team, "begin", "swarm_wait", &json!({}));
    let before = inputs(&team.env, UNANSWERED).len();
    let mut read = json!({"id": "read", "name": "swarm_read_board", "input": {}});
    read["stream_prelude"] = json!("Looking at the board.");
    let held = json!([read, look_call()]);
    std::fs::write(place.0.join("script.json"), held.to_string()).unwrap();
    release(&place, "post");
    wait_for_input(&team, CALL);
    wait_for(&place.0.join("busy"));
    let question = team.env.tool_batch_prompt(&json!([wait_call("steered")]));
    team.cli.send(&format!("{question}\r")).unwrap();
    common::expect_screen(
        &team.cli,
        |screen| screen.contains("steering: "),
        Duration::from_secs(20),
        "the message of the user in the turn",
    );
    release(&place, "end-lead");
    until("the answer", || {
        inputs(&team.env, UNANSWERED).len() == before + 1
    });
    assert!(team
        .env
        .captured_message_bodies()
        .concat()
        .contains("Looking at the board."));
    release(&place, "end");
    team.expect(STALLED, "the end of the run's work");
    exit(team.cli);
}

/// A second mid-turn question after the first was answered still gets an answer.
#[test]
fn a_second_question_in_the_same_turn_gets_an_answer() {
    let env = TestEnv::new_mock("coordinator-wake-steered-twice");
    look(&env);
    let hooks = [
        "[ \"$HOOK_TOOL_NAME\" != glob_search ] || { touch busy; until [ -e end-lead ]; do sleep 0.05; done; }",
        "[ \"$HOOK_TOOL_NAME\" != grep_search ] || { touch busy2; until [ -e end-again ]; do sleep 0.05; done; }",
    ];
    let settings = json!({"hooks": {"PreToolUse": hooks}});
    std::fs::write(
        env.workspace_root().join(".nexus/sudocode/settings.json"),
        settings.to_string(),
    )
    .unwrap();
    let calls = [post("@coordinator look"), block("posted", "end")];
    let (mut team, place) = start_in(env, &calls);
    lead(&mut team, "begin", "swarm_wait", &json!({}));
    let before = inputs(&team.env, UNANSWERED).len();
    let mut read = json!({"id": "read", "name": "swarm_read_board", "input": {}});
    read["stream_prelude"] = json!("Looking at the board.");
    let held = json!([read, look_call()]);
    std::fs::write(place.0.join("script.json"), held.to_string()).unwrap();
    release(&place, "post");
    wait_for_input(&team, CALL);
    wait_for(&place.0.join("busy"));
    let mut first = json!({"id": "hold2", "name": "grep_search", "input": {"pattern": "none"}});
    first["stream_prelude"] = json!("First answer.");
    let first_question = team.env.tool_batch_prompt(&json!([first]));
    team.cli.send(&format!("{first_question}\r")).unwrap();
    common::expect_screen(
        &team.cli,
        |screen| screen.contains("steering: "),
        Duration::from_secs(20),
        "the first user question in the turn",
    );
    release(&place, "end-lead");
    wait_for(&place.0.join("busy2"));
    let second_question = team.env.tool_batch_prompt(&json!([wait_call("steered-2")]));
    team.cli.send(&format!("{second_question}\r")).unwrap();
    common::expect_screen(
        &team.cli,
        |screen| screen.contains("steering: "),
        Duration::from_secs(20),
        "the second user question in the turn",
    );
    release(&place, "end-again");
    until("the answer to the second question", || {
        inputs(&team.env, UNANSWERED).len() == before + 1
    });
    assert!(team
        .env
        .captured_message_bodies()
        .concat()
        .contains("First answer."));
    release(&place, "end");
    team.expect(STALLED, "the end of the run's work");
    exit(team.cli);
}

#[test]
fn a_question_of_a_client_gets_an_answer_too() {
    let mut run = Hosted::start("coordinator-wake-client-question");
    let batch = |id: &str| run.env.tool_batch_prompt(&json!([wait_call(id)]));
    let (queued, direct) = (batch("queued"), batch("direct"));
    run.host.submit("queued", &queued, "queue");
    run.host.idle();
    assert_eq!(inputs(&run.env, UNANSWERED).len(), 1);
    let prompt =
        json!({"sessionId": run.host.session, "prompt": [{"type": "text", "text": direct}]});
    let response = run.host.request("session/prompt", &prompt);
    assert_eq!(response["stopReason"], "end_turn", "{response}");
    assert_eq!(inputs(&run.env, UNANSWERED).len(), 2);
    run.host.close();
}

/// A tool of the coordinator runs, so both wait. Nobody is at work after the
/// result.
#[test]
fn a_call_and_the_last_result_reach_a_busy_coordinator_together() {
    let env = TestEnv::new_mock("coordinator-wake-last");
    let look = look(&env);
    let calls = [post("@coordinator [done] The parser works.")];
    let (mut team, place) = start_in(env, &calls);
    team.cli.send(&format!("{look}\r")).unwrap();
    wait_for(&place.0.join("busy"));
    release(&place, "post");
    team.expect("Call for the coordinator: #2 from @caller", "the call");
    until("the result", || {
        let screen = team.cli.render(common::screen_contents);
        screen.contains("1 new result")
    });
    assert_eq!(inputs(&team.env, CALL).len(), 0);
    release(&place, "end-lead");
    team.expect(STALLED, "the notice");
    let bodies = team.env.captured_message_bodies();
    let told: Vec<_> = bodies.iter().filter(|body| body.contains(CALL)).collect();
    assert_eq!(told.len(), 1, "{told:?}");
    let results = "Results that you have not read: caller";
    assert!(told[0].contains(results), "{told:?}");
    assert_eq!(inputs(&team.env, RESULT).len(), 0);
    exit(team.cli);
}

/// A run whose worker `caller` posts a call once the file `post` exists. The
/// summary of its result then lasts until `gate` exists.
fn start_with_a_long_summary(env: TestEnv) -> (Team, ReleaseOnDrop) {
    let place = ReleaseOnDrop(env.workspace_root().to_path_buf());
    // The result repeats this text, so the summary request waits at the gate.
    let stuck = json!([{"id": "x", "name": "none", "input": {"a": 1},
        "stream_wait_for": place.0.join("gate"), "stream_pause_at": "arguments"}]);
    let fixture = format!("TOOL_BATCH:{stuck} PARITY_SCENARIO:tool_concurrency");
    std::fs::write(place.0.join("fixture.txt"), fixture).unwrap();
    let cli = env.spawn_with_env(
        &["--permission-mode", "danger-full-access"],
        &[
            ("SUDOCODE_EXPERIMENT_SWARM", "1"),
            ("SUDOCODE_AGENT_SUMMARY_THRESHOLD_CHARS", "60"),
        ],
    );
    let mut team = Team::attach(env, cli, "swarm");
    common::expect_input_line_cleared(&team.cli, Duration::from_secs(20), "ready");
    team.turn(&format!("/swarm {START}"));
    let calls = json!([
        block("ready", "post"),
        post("@coordinator [done] It works.")
    ]);
    add(&mut team, "caller", &calls);
    wait_for(&place.0.join("ready"));
    // This is the work of the caller after its first result.
    let next = post("@caller PARITY_SCENARIO:read_file_roundtrip now");
    let next_turn = team.env.tool_batch_prompt(&json!([next]));
    team.turn(&next_turn);
    (team, place)
}

/// The result is saved in the run before its summary, but nobody can read it yet.
#[test]
fn a_result_is_named_once_its_summary_is_written() {
    let env = TestEnv::new_mock("coordinator-wake-summary");
    let look = look(&env);
    let (mut team, place) = start_with_a_long_summary(env);
    team.cli.send(&format!("{look}\r")).unwrap();
    wait_for(&place.0.join("busy"));
    release(&place, "post");
    wait_for(&place.0.join("gate.ready"));
    let before = common::turn_status_marker(&team.cli);
    release(&place, "end-lead");
    let limit = Duration::from_secs(20);
    common::expect_turn_complete_after(&team.cli, &before, limit, "the turn with the call");
    let bodies = team.env.captured_message_bodies().concat();
    assert!(bodies.contains("Board posts that call you: #3 from @caller."));
    // The first result of the caller has a turn of its own, as it works again.
    until("the first result", || inputs(&team.env, RESULT).len() == 1);
    team.turn(START);
    assert_eq!(inputs(&team.env, NOTE).len(), 0);
    let screen = team.cli.render(common::screen_contents);
    assert!(!screen.contains(STALLED), "{screen}");

    release(&place, "gate");
    let told = wait_for_input(&team, NOTE);
    let pid = team.member("caller")["agent_id"].clone();
    let pid = pid.as_str().unwrap();
    assert!(told.contains(&format!("caller (pid {pid})")), "{told}");
    let manifest = place.0.join(format!(".sudocode-agents/{pid}.json"));
    let manifest: Value = serde_json::from_slice(&std::fs::read(manifest).unwrap()).unwrap();
    assert_eq!(manifest["status"], "completed", "{manifest}");
    team.expect(STALLED, "the notice");
    assert_eq!(inputs(&team.env, NOTE).len(), 1);
    assert_eq!(inputs(&team.env, RESULT).len(), 1);
    exit(team.cli);
}

/// The other result waited for that of the caller, which nobody writes any more.
#[test]
fn a_result_is_named_once_the_last_writer_is_killed() {
    let env = TestEnv::new_mock("coordinator-wake-killed-writer");
    look(&env);
    let (mut team, place) = start_with_a_long_summary(env);
    let calls = json!([
        block("done-ready", "ask"),
        post("@coordinator [done] Done.")
    ]);
    add(&mut team, "done", &calls);
    wait_for(&place.0.join("done-ready"));
    let kill = json!({"action": "kill", "name": "caller"});
    let kill = json!([look_call(), {"id": "kill", "name": "swarm", "input": kill}]);
    let kill = team.env.tool_batch_prompt(&kill);
    team.cli.send(&format!("{kill}\r")).unwrap();
    wait_for(&place.0.join("busy"));
    release(&place, "post");
    wait_for(&place.0.join("gate.ready"));
    release(&place, "ask");
    wait_until_unread(&team, "done");
    let pid = team.member("done")["agent_id"].clone();
    let pid = pid.as_str().unwrap();
    let manifest = place.0.join(format!(".sudocode-agents/{pid}.json"));
    until("the end of the other worker", || {
        let manifest = std::fs::read_to_string(&manifest).unwrap();
        manifest.contains(r#""status": "completed""#)
    });
    assert_eq!(inputs(&team.env, NOTE).len(), 0);

    release(&place, "end-lead");
    let told = wait_for_input(&team, NOTE);
    assert!(told.contains(&format!("done (pid {pid})")), "{told}");
    assert_eq!(team.member("caller")["status"], "killed");
    team.expect(STALLED, "the notice");
    assert_eq!(inputs(&team.env, NOTE).len(), 1);
    exit(team.cli);
}

/// Once the coordinator has read the call, a later result is another matter.
#[test]
fn a_result_after_an_answered_call_starts_a_turn() {
    let calls = [post("@coordinator which one?"), block("posted", "end")];
    let (mut team, place) = start("coordinator-wake-later", &calls);
    add(&mut team, "other", &json!([block("other", "end-other")]));
    wait_for(&place.0.join("other"));
    release(&place, "post");
    team.expect("Call for the coordinator: #3 from @caller", "the call");
    wait_for_input(&team, CALL_AFTER_OTHER);
    read_board(&mut team);
    release(&place, "end");
    let result = wait_for_input(&team, RESULT);
    assert!(result.contains("caller"), "{result}");
    assert_eq!(team.member("other")["status"], "working");
    exit(team.cli);
}

#[test]
fn a_call_reaches_the_turn_that_is_running() {
    let calls = [post("@coordinator which one?"), block("posted", "end")];
    let (mut team, place) = start("coordinator-wake-busy", &calls);
    add(&mut team, "other", &json!([block("other", "end-other")]));
    wait_for(&place.0.join("other"));
    // The coordinator waits for the other worker in its turn.
    let pid = team.member("other")["agent_id"].clone();
    let wait = json!([{"id": "lead", "name": "pid_output", "input": {"pid": pid, "block": true}}]);
    let line = team.env.tool_batch_prompt(&wait);
    team.cli.send(&format!("{line}\r")).unwrap();
    team.expect("Running PidOutput", "the turn");
    release(&place, "post");
    wait_for(&place.0.join("posted"));
    team.expect("Call for the coordinator: #3 from @caller", "the call");
    assert_eq!(inputs(&team.env, CALL_AFTER_OTHER).len(), 0);
    release(&place, "end-other");
    wait_for_input(&team, CALL_AFTER_OTHER);
    // It follows the result that the turn waited for.
    let bodies = team.env.captured_message_bodies();
    let body = bodies
        .iter()
        .find(|body| body.contains(CALL_AFTER_OTHER))
        .unwrap();
    let body: Value = serde_json::from_str(body).unwrap();
    let messages = body["messages"].as_array().unwrap();
    let before = &messages[messages.len() - 2]["content"][0];
    assert_eq!(before["tool_use_id"], "lead", "{before}");
    exit(team.cli);
}

#[test]
fn a_call_reaches_the_turn_that_waits_for_an_approval() {
    let env = TestEnv::new_mock("coordinator-wake-approval");
    let config = env.workspace_root().join(".nexus/sudocode");
    std::fs::create_dir_all(&config).unwrap();
    let settings = json!({"permissions": {"ask": ["glob_search"]}});
    std::fs::write(config.join("settings.json"), settings.to_string()).unwrap();
    let calls = [post("@coordinator which one?"), block("posted", "end")];
    let (mut team, place) = start_in(env, &calls);
    let line = team.env.tool_batch_prompt(&json!([look_call()]));
    let before = common::turn_status_marker(&team.cli);
    team.cli.send(&format!("{line}\r")).unwrap();
    common::expect_screen(
        &team.cli,
        |screen| screen.contains("Approve glob_search?") && screen.contains("Allow once"),
        Duration::from_secs(20),
        "the approval",
    );
    release(&place, "post");
    team.expect("Call for the coordinator: #2 from @caller", "the call");
    wait_for(&place.0.join("posted"));
    assert_eq!(inputs(&team.env, CALL).len(), 0);

    common::expect_question(&team.cli, "Allow once", Duration::from_secs(20));
    team.cli.send("1").unwrap();
    common::expect_turn_complete_after(&team.cli, &before, Duration::from_secs(20), "the turn");
    let found = result_of(&team.env, "look");
    assert!(found.contains("numFiles"), "{found}");
    // Otherwise the mock looks again in the turn of the result.
    team.turn(START);
    release(&place, "end");
    wait_for_input(&team, RESULT);
    // The two later requests are those of the user and of the result, so no
    // turn started for the call.
    let bodies = team.env.captured_message_bodies();
    let told: Vec<_> = bodies.iter().filter(|body| body.contains(CALL)).collect();
    assert_eq!(told.len(), 3, "{told:?}");
    assert_eq!(told[2].matches(CALL).count(), 1, "{told:?}");
    // It follows the result of the approved tool.
    let body: Value = serde_json::from_str(told[0]).unwrap();
    let messages = body["messages"].as_array().unwrap();
    let before = &messages[messages.len() - 2]["content"][0];
    assert_eq!(before["tool_use_id"], "look", "{before}");
    exit(team.cli);
}

/// The turn that got the call reads the last result by itself, so no other
/// result continues the run.
#[test]
fn an_unread_result_gets_an_input_once_nobody_works() {
    let calls = [post("@coordinator [done] The parser works.")];
    let (mut team, place) = start("coordinator-wake-collected", &calls);
    add(&mut team, "other", &json!([block("other", "end-other")]));
    wait_for(&place.0.join("other"));
    let pid = team.member("other")["agent_id"].clone();
    let wait = json!([{"id": "lead", "name": "pid_output", "input": {"pid": pid, "block": true}}]);
    let line = team.env.tool_batch_prompt(&wait);
    team.cli.send(&format!("{line}\r")).unwrap();
    team.expect("Running PidOutput", "the turn");
    release(&place, "post");
    team.expect("Call for the coordinator: #3 from @caller", "the call");
    wait_until_unread(&team, "caller");
    release(&place, "end-other");
    let pid = team.member("caller")["agent_id"].clone();
    let pid = pid.as_str().unwrap();
    let told = wait_for_input(&team, "Results that you have not read");
    let text = format!("Results that you have not read: caller (pid {pid}). Read each one with pid_output(pid). Then decide. If you have already dealt with this, end your turn.");
    assert!(told.ends_with(&text), "{told}");
    // It does nothing about that, and is not told again.
    let reason = format!("Results that the coordinator has not read: caller (pid {pid}). The next step is for coordinator: read each one with pid_output(pid).");
    team.expect_stall(&reason);
    let input = team.env.prompt("do nothing", "single_turn_text");
    team.turn(&input);
    let told = wait_for_input(&team, "do nothing");
    let hint = format!("Nobody is at work now: \"{reason}\"");
    assert!(told.contains(&hint), "{told}");
    assert_eq!(team.shows(STALLED), 1);
    assert_eq!(inputs(&team.env, "Results that you have not read").len(), 1);
    assert_eq!(inputs(&team.env, RESULT).len(), 0);
    exit(team.cli);
}

/// A paused queue holds the call until the user goes on, so the user learns
/// that nobody works, and the next command resumes the queue so the call gets
/// its turn afterward.
#[test]
fn a_call_in_a_cancelled_turn_gets_the_turn_after_the_next_command() {
    let calls = [post("@coordinator which one?"), block("posted", "end")];
    let (mut team, place) = start("coordinator-wake-repl-cancel", &calls);
    let pid = team.member("caller")["agent_id"].clone();
    let wait = json!([{"id": "lead", "name": "pid_output", "input": {"pid": pid, "block": true}}]);
    let line = team.env.tool_batch_prompt(&wait);
    team.cli.send(&format!("{line}\r")).unwrap();
    team.expect("Running PidOutput", "the turn");
    release(&place, "post");
    team.expect("Call for the coordinator: #2 from @caller", "the call");
    wait_for(&place.0.join("posted"));
    team.cli.send("\x03").unwrap();
    team.expect(
        "queued: Call for the coordinator: #2 from @caller",
        "the queue",
    );
    release(&place, "end");
    team.expect("queued: Sub-agent worker caller: completed", "the result");
    // The REPL shares the session's paused input queue, so nobody moves it
    // until the user acts and the user learns that nobody is at work.
    until("the notice", || team.shows(STALLED) == 1);
    let noticed = team.run()["stall_notice"].clone();
    assert!(noticed.is_string(), "{noticed}");
    assert_eq!(inputs(&team.env, CALL).len(), 0);
    team.cli.send("/swarm resume\r").unwrap();
    wait_for_input(&team, CALL);
    assert_eq!(team.run()["stall_notice"], noticed);
    assert!(
        team.shows(STALLED) <= 1,
        "{}",
        team.cli.render(common::screen_contents)
    );
    exit(team.cli);
}

#[test]
fn a_request_to_the_coordinator_starts_a_turn() {
    let ask = json!({"action": "request", "to": "coordinator", "text": "Which one?"});
    let calls = [
        json!({"id": "ask", "name": "handoff", "input": ask}),
        block("asked", "end"),
    ];
    let (team, place) = start("coordinator-wake-request", &calls);
    release(&place, "post");
    let told = wait_for_input(&team, "Requests that wait for you: R1.");
    let text = "Requests that wait for you: R1. Read them with handoff(action=pending). Then decide. If you have already dealt with this, end your turn.";
    assert!(told.ends_with(text), "{told}");
    release(&place, "end");
    team.wait_for_status("caller", "waiting");
    // The caller learns what became of its request.
    let receipt = "The coordinator gets it in its current turn, or in the next one. That starts by itself, unless the user paused the inputs.";
    let bodies = team.env.captured_message_bodies().concat();
    assert!(bodies.contains(receipt), "{bodies}");
    exit(team.cli);
}

/// A call and the result of its sender wait in a paused queue. Returns how the
/// run names that result as unread.
fn wait_in_paused_queue(env: TestEnv) -> (Team, ReleaseOnDrop, String) {
    let calls = [post("@coordinator which one?"), block("posted", "end")];
    let (mut team, place) = start_in(env, &calls);
    let pid = team.member("caller")["agent_id"].clone();
    let wait = json!([{"id": "lead", "name": "pid_output", "input": {"pid": pid, "block": true}}]);
    let line = team.env.tool_batch_prompt(&wait);
    team.cli.send(&format!("{line}\r")).unwrap();
    team.expect("Running PidOutput", "the turn");
    // A cancel pauses the queue only if an input waits.
    release(&place, "post");
    team.expect("Call for the coordinator: #2 from @caller", "the call");
    team.cli.send("\x03").unwrap();
    team.expect("queued: Call for the coordinator", "the queue");
    release(&place, "end");
    team.expect("queued: Sub-agent worker caller: completed", "the result");
    let hint = format!("{UNREAD}: caller (pid {}).", pid.as_str().unwrap());
    (team, place, hint)
}

/// The queue of the terminal ends with its process as well.
#[test]
fn a_resumed_terminal_names_the_result_that_waited_in_a_paused_queue() {
    let (team, _place, hint) =
        wait_in_paused_queue(TestEnv::new_mock("coordinator-wake-repl-lost"));
    // The cancelled turn waited for the caller too, but it does not get the result.
    std::thread::sleep(Duration::from_millis(500));
    let mut team = team.killed_and_resumed();
    let input = team.env.prompt("after the restart", "single_turn_text");
    team.turn(&input);
    let told = inputs(&team.env, "after the restart").remove(0);
    assert!(told.contains(&hint), "{told}");
    assert_eq!(inputs(&team.env, RESULT).len(), 0);
    exit(team.cli);
}

/// Start a new session. Returns the ID of the one before.
fn clear(team: &mut Team) -> String {
    let sessions = team.env.workspace_root().join(".scode/sessions");
    let before = common::find_session_transcript(&sessions).unwrap();
    let before = before.parent().unwrap().file_name().unwrap();
    team.cli.send("/clear --confirm\r").unwrap();
    team.expect("Session cleared", "the new session");
    before.to_str().unwrap().to_owned()
}

/// Run a turn in the present session and one in `before`. Returns what each of
/// them is told.
fn go_back(team: &mut Team, before: &str) -> (String, String) {
    let input = team.env.prompt("in the new session", "single_turn_text");
    team.turn(&input);
    team.cli.send(&format!("/resume {before}\r")).unwrap();
    team.expect("Session resumed", "the first session");
    let input = team.env.prompt("back again", "single_turn_text");
    team.turn(&input);
    let told = |text| inputs(&team.env, text).remove(0);
    (told("in the new session"), told("back again"))
}

/// A result that the coordinator has read keeps nothing of its session open.
#[test]
fn a_terminal_returns_to_the_session_whose_result_was_read() {
    let (mut team, place) = start("coordinator-wake-return", &[]);
    let pid = team.member("caller")["agent_id"].clone();
    let wait = json!([{"id": "lead", "name": "pid_output", "input": {"pid": pid, "block": true}}]);
    let line = team.env.tool_batch_prompt(&wait);
    team.cli.send(&format!("{line}\r")).unwrap();
    team.expect("Running PidOutput", "the turn");
    release(&place, "post");
    team.expect(STALLED, "the notice");
    let before = clear(&mut team);
    let (_, told) = go_back(&mut team, &before);
    assert!(told.contains("Session coordinator."), "{told}");
    assert!(!told.contains(UNREAD), "{told}");
    exit(team.cli);
}

/// What waits for the coordinator of a run stays with the session of that run.
#[test]
fn a_new_session_gets_nothing_that_waited_in_the_one_before() {
    let (mut team, _place, hint) = wait_in_paused_queue(TestEnv::new_mock("coordinator-wake-left"));
    let before = clear(&mut team);
    let (new, old) = go_back(&mut team, &before);
    assert!(!new.contains("caller"), "{new}");
    assert!(old.contains(&hint), "{old}");
    assert_eq!(inputs(&team.env, RESULT).len(), 0);
    assert_eq!(inputs(&team.env, CALL).len(), 0);
    exit(team.cli);
}

/// The run names it then, so its input must not follow.
#[test]
fn a_session_that_is_resumed_in_place_gets_a_waiting_result_once() {
    let env = TestEnv::new_mock("coordinator-wake-again");
    // Otherwise the open session refuses it.
    let settings = json!({"experimental": {"sharedSessionHistory": true}});
    let path = env.config_home().join("settings.json");
    assert!(!path.exists());
    std::fs::write(path, settings.to_string()).unwrap();
    let (mut team, _place, hint) = wait_in_paused_queue(env);
    let sessions = team.env.workspace_root().join(".scode/sessions");
    let session = common::find_session_transcript(&sessions).unwrap();
    let session = session.parent().unwrap().file_name().unwrap();
    let resume = format!("/resume {}\r", session.to_str().unwrap());
    team.cli.send(&resume).unwrap();
    team.expect("Session resumed", "the same session");
    let input = team.env.prompt("back again", "single_turn_text");
    team.turn(&input);
    let told = inputs(&team.env, "back again").remove(0);
    assert!(told.contains(&hint), "{told}");
    // Only the call still waited.
    wait_for_input(&team, CALL);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(inputs(&team.env, RESULT).len(), 0);
    exit(team.cli);
}

/// The same for a member that works on after the switch.
#[test]
fn a_new_session_gets_nothing_of_a_member_from_the_one_before() {
    let calls = [post("@coordinator which one?"), block("posted", "end")];
    let (mut team, place) = start("coordinator-wake-later", &calls);
    let pid = team.member("caller")["agent_id"].clone();
    let sessions = team.env.workspace_root().join(".scode/sessions");
    let saved = common::find_session_transcript(&sessions).unwrap();
    let saved = saved.with_extension("tasks.json");
    let before = clear(&mut team);
    release(&place, "post");
    release(&place, "end");
    until("the end of the caller", || {
        let state = std::fs::read(&saved).unwrap();
        let state: Value = serde_json::from_slice(&state).unwrap();
        state["collaboration"]["members"]["caller"]["status"] == "waiting"
    });
    // Time for the turn that would bring the result.
    std::thread::sleep(Duration::from_millis(500));
    let (new, old) = go_back(&mut team, &before);
    assert!(!new.contains("caller"), "{new}");
    let hint = format!("{UNREAD}: caller (pid {}).", pid.as_str().unwrap());
    assert!(old.contains(&hint), "{old}");
    assert_eq!(inputs(&team.env, RESULT).len(), 0);
    assert_eq!(inputs(&team.env, CALL).len(), 0);
    exit(team.cli);
}

/// Its queue still brings the result, so nobody else has to read that.
#[test]
fn a_result_in_the_queue_of_a_live_terminal_is_not_unread_in_another() {
    let env = TestEnv::new_mock("coordinator-wake-live");
    let shared = r#"{"experimental":{"sharedSessionHistory":true}}"#;
    std::fs::write(env.config_home().join("settings.json"), shared).unwrap();
    let calls = [post("@coordinator which one?"), block("posted", "end")];
    let (mut team, place) = start_in(env, &calls);
    let pid = team.member("caller")["agent_id"].clone();
    let wait = json!([{"id": "lead", "name": "pid_output", "input": {"pid": pid, "block": true}}]);
    let line = team.env.tool_batch_prompt(&wait);
    team.cli.send(&format!("{line}\r")).unwrap();
    team.expect("Running PidOutput", "the turn");
    release(&place, "post");
    team.expect("Call for the coordinator: #2 from @caller", "the call");
    team.cli.send("\x03").unwrap();
    team.expect("queued: Call for the coordinator", "the queue");
    release(&place, "end");
    team.expect("queued: Sub-agent worker caller: completed", "the result");
    let mut other = team::spawn(&team.env, &["--resume", "latest"]);
    let input = team.env.prompt("while it lives", "single_turn_text");
    let before = common::turn_status_marker(&other);
    other.send(&format!("{input}\r")).unwrap();
    let told = wait_for_input(&team, "while it lives");
    assert!(told.contains("Session coordinator."), "{told}");
    assert!(!told.contains(UNREAD), "{told}");
    let limit = Duration::from_secs(20);
    common::expect_turn_complete_after(&other, &before, limit, "the first turn");
    team.cli.send("/exit\r").unwrap();
    assert_eq!(team.cli.expect_eof().unwrap(), 0);
    let input = team.env.prompt("after its end", "single_turn_text");
    other.send(&format!("{input}\r")).unwrap();
    let told = wait_for_input(&team, "after its end");
    assert!(told.contains(UNREAD), "{told}");
    exit(other);
}

/// The same start in a client that uses the input queue of the session.
struct Hosted {
    env: TestEnv,
    host: Host,
    script: PathBuf,
    place: ReleaseOnDrop,
}

impl Hosted {
    fn start(name: &str) -> Self {
        Self::with_capabilities(name, &json!({}))
    }

    fn with_capabilities(name: &str, capabilities: &Value) -> Self {
        Self::start_in(TestEnv::new_mock(name), capabilities)
    }

    fn start_in(env: TestEnv, capabilities: &Value) -> Self {
        let place = ReleaseOnDrop(env.workspace_root().to_path_buf());
        let script = place.0.join("script.json");
        let calls = json!([
            block("ready", "post"),
            post("@coordinator which one?"),
            block("posted", "end")
        ]);
        std::fs::write(&script, calls.to_string()).unwrap();
        let brief = format!("TOOL_BATCH:{}", json!({"calls_path": script}));
        let brief = env.prompt(&brief, "tool_concurrency");
        let add = json!({"action": "add", "name": "caller", "brief": brief});
        let add = env.tool_batch_prompt(&json!([{"id": "add", "name": "swarm", "input": add}]));
        let swarm = [("SUDOCODE_EXPERIMENT_SWARM", "1")];
        let mut host = Host::with_client_capabilities(&env, true, &swarm, capabilities);
        host.submit("start", &format!("/swarm {START}"), "queue");
        host.idle();
        host.submit("add", &add, "queue");
        host.idle();
        wait_for(&place.0.join("ready"));
        Self {
            env,
            host,
            script,
            place,
        }
    }

    /// The user has control until the result is given to `give_back`.
    fn take_control(&mut self) -> Value {
        let session = json!({"sessionId": self.host.session});
        let taken = self.host.request("_sudocode/session/pause_tools", &session);
        // The caller has nothing more to do when it continues.
        std::fs::write(&self.script, "[]").unwrap();
        json!({"sessionId": self.host.session, "pauseEpoch": taken["pauseEpoch"]})
    }

    /// Start a turn that waits for the caller, and let the result of another
    /// worker come in meanwhile.
    fn lead_turn_with_a_result(&mut self) {
        self.add("other", &json!([block("other", "end-other")]));
        wait_for(&self.place.0.join("other"));
        self.lead_turn("caller");
        release(&self.place, "end-other");
        until("the end of the other worker", || {
            self.host.runtime_status()["background"]["agents"] == 1
        });
    }

    fn add(&mut self, name: &str, calls: &Value) {
        let brief = self.env.tool_batch_prompt(calls);
        let add = json!({"action": "add", "name": name, "brief": brief});
        let add = json!([{"id": format!("add-{name}"), "name": "swarm", "input": add}]);
        let add = self.env.tool_batch_prompt(&add);
        self.host.submit(&format!("add-{name}"), &add, "queue");
        self.host.idle();
    }

    /// Start a turn that lasts until `name` ends.
    fn lead_turn(&mut self, name: &str) {
        let pid = saved_run(&self.env)["members"][name]["agent_id"].clone();
        let input = json!({"pid": pid, "block": true});
        let wait = json!([{"id": "lead", "name": "pid_output", "input": input}]);
        let wait = format!("lead turn {}", self.env.tool_batch_prompt(&wait));
        self.host.submit("lead", &wait, "queue");
        until("the lead turn", || {
            !inputs(&self.env, "lead turn").is_empty()
        });
    }

    /// Close the session and load it again, as after a restart of the client.
    fn reload(&mut self) {
        self.host.close();
        let cwd = self.env.workspace_root();
        let load = json!({"sessionId": self.host.session, "cwd": cwd, "mcpServers": []});
        self.host.request("session/load", &load);
    }

    /// Start a turn with `text`. Returns what its coordinator is told.
    fn turn(&mut self, text: &str) -> String {
        let input = if text.starts_with('/') {
            text.to_owned()
        } else {
            self.env.prompt(text, "single_turn_text")
        };
        self.host.submit(text, &input, "queue");
        self.host.idle();
        let told = inputs(&self.env, "Session coordinator.").pop();
        told.expect("a reminder")
    }

    fn wait_for_pending(&mut self, text: &str) {
        until(text, || {
            self.host.snapshot()["pending"].to_string().contains(text)
        });
    }
}

#[test]
fn a_call_starts_a_turn_in_an_idle_client() {
    let mut run = Hosted::start("coordinator-wake-client-idle");
    release(&run.place, "post");
    until("the call", || !inputs(&run.env, CALL).is_empty());
    // Only a new turn begins with this.
    let told = inputs(&run.env, CALL).remove(0);
    assert!(told.contains("Session coordinator."), "{told}");
    wait_for(&run.place.0.join("posted"));
    assert_eq!(run.host.idle()["pending"], json!([]));
    assert_eq!(
        saved_run(&run.env)["members"]["caller"]["status"],
        "working"
    );
    assert_eq!(inputs(&run.env, CALL).len(), 1);
    run.host.close();
}

#[test]
fn a_call_reaches_the_running_turn_of_a_client() {
    let mut run = Hosted::start("coordinator-wake-client-busy");
    run.add("other", &json!([block("other", "end-other")]));
    wait_for(&run.place.0.join("other"));
    run.lead_turn("other");
    release(&run.place, "post");
    run.wait_for_pending("Call for the coordinator: #3 from @caller");
    assert_eq!(inputs(&run.env, CALL_AFTER_OTHER).len(), 0);
    release(&run.place, "end-other");
    until("the call", || {
        !inputs(&run.env, CALL_AFTER_OTHER).is_empty()
    });
    // It follows the result that the turn waited for.
    assert_eq!(inputs(&run.env, CALL_AFTER_OTHER), [CALL_AFTER_OTHER]);
    let bodies = run.env.captured_message_bodies();
    let body = bodies
        .iter()
        .find(|body| body.contains(CALL_AFTER_OTHER))
        .unwrap();
    let body: Value = serde_json::from_str(body).unwrap();
    let messages = body["messages"].as_array().unwrap();
    let before = &messages[messages.len() - 2]["content"][0];
    assert_eq!(before["tool_use_id"], "lead", "{before}");
    assert_eq!(run.host.idle()["pending"], json!([]));
    assert_eq!(inputs(&run.env, CALL_AFTER_OTHER).len(), 1);
    run.host.close();
}

/// A call that waits for the running turn when the user takes control.
#[test]
fn a_call_waits_until_the_user_returns_the_tools() {
    let mut run = Hosted::start("coordinator-wake-takeover");
    run.lead_turn("caller");
    release(&run.place, "post");
    run.wait_for_pending("Call for the coordinator: #2 from @caller");

    let back = run.take_control();
    // The caller must not end before a turn has the call.
    let work = json!([block("again", "end")]);
    std::fs::write(&run.script, work.to_string()).unwrap();
    run.host.idle();
    assert_eq!(inputs(&run.env, CALL).len(), 0);
    run.host.request("_sudocode/session/resume_tools", &back);
    until("the call", || !inputs(&run.env, CALL).is_empty());
    release(&run.place, "end");
    until("the result", || !inputs(&run.env, RESULT).is_empty());
    run.host.idle();
    assert_eq!(inputs(&run.env, CALL).len(), 1);
    run.host.close();
}

/// The last member ends before the takeover, or at once when it continues.
#[test]
fn a_call_and_the_last_result_come_once_after_the_return() {
    for ended in [true, false] {
        let env = TestEnv::new_mock("coordinator-wake-both");
        let look = look(&env);
        let mut run = Hosted::start_in(env, &json!({}));
        if ended {
            run.host.submit("look", &look, "queue");
            wait_for(&run.place.0.join("busy"));
            release(&run.place, "end");
        } else {
            run.lead_turn("caller");
        }
        release(&run.place, "post");
        run.wait_for_pending("Call for the coordinator: #2 from @caller");
        if ended {
            run.wait_for_pending("Call for the coordinator: result of caller");
        }
        let back = run.take_control();
        run.host.idle();
        let bodies = run.env.captured_message_bodies().concat();
        assert!(!bodies.contains(CALL) && !bodies.contains(NOTE));
        // A turn that starts by itself runs the calls of the last one again.
        release(&run.place, "end-lead");

        run.host.request("_sudocode/session/resume_tools", &back);
        let count = |env: &TestEnv| {
            let bodies = env.captured_message_bodies();
            let last = bodies
                .iter()
                .rfind(|body| body.contains("Session coordinator."));
            let last = last.unwrap();
            let results = last.matches(NOTE).count() + last.matches("completed</status>").count();
            (last.matches(CALL).count(), results)
        };
        until("the call and the result", || count(&run.env) == (1, 1));
        run.host.idle();
        run.turn("look around");
        assert_eq!(count(&run.env), (1, 1), "ended: {ended}");
        run.host.close();
    }
}

/// Nobody reads the errors of this client, so the report that the full result
/// could not be saved panics. The failure gets a turn, which has then read it.
#[cfg(unix)]
#[test]
fn a_result_that_cannot_be_reported_does_not_stay_unread() {
    use std::os::unix::fs::PermissionsExt as _;
    let env = TestEnv::new_mock("coordinator-wake-no-report");
    let place = ReleaseOnDrop(env.workspace_root().to_path_buf());
    let client = place.0.join("client.sh");
    let scode = common::scode_bin();
    let script = format!(
        "#!/bin/sh\nstty -echo\nmkfifo errors\nexec 3<>errors 2>errors 3>&-\nexec '{}' \"$@\"\n",
        scode.display()
    );
    std::fs::write(&client, script).unwrap();
    std::fs::set_permissions(&client, std::fs::Permissions::from_mode(0o755)).unwrap();
    let auth = env.backend_args();
    let mut args: Vec<_> = auth.iter().map(String::as_str).collect();
    args.extend(["--dangerously-skip-permissions", "acp"]);
    let vars = [
        ("SUDOCODE_EXPERIMENT_SWARM", "1"),
        ("SUDOCODE_AGENT_SUMMARY_THRESHOLD_CHARS", "1"),
    ];
    let terminal = env.spawn_binary_with_env(&client, &args, &vars);
    let trace = place.0.join("acp-requests.jsonl");
    let mut host = Host::attach(&env, terminal, trace, &json!({}));
    host.submit("start", &format!("/swarm {START}"), "queue");
    host.idle();
    let mut run = Hosted {
        script: place.0.join("script.json"),
        env,
        host,
        place,
    };
    run.add("other", &json!([block("other", "end-other")]));
    let calls = json!([block("ready", "post"), post("@coordinator which one?")]);
    run.add("caller", &calls);
    wait_for(&run.place.0.join("ready"));
    let member = |run: &Hosted| saved_run(&run.env)["members"]["caller"].clone();
    let pid = member(&run)["agent_id"].clone();
    // The full result cannot be saved in the place of a directory.
    let full = format!(".sudocode-agents/{}.full.md", pid.as_str().unwrap());
    std::fs::create_dir(run.place.0.join(full)).unwrap();

    release(&run.place, "post");
    until("the failure", || !inputs(&run.env, RESULT).is_empty());
    let told = inputs(&run.env, RESULT).remove(0);
    assert!(told.contains("sub-agent thread panicked"), "{told}");
    run.host.idle();
    let caller = member(&run);
    assert_eq!(caller["status"], "waiting", "{caller}");
    assert!(caller["unread_results"].is_null(), "{caller}");
    run.host.close();
}

#[test]
fn a_result_starts_no_turn_while_the_user_has_control() {
    let mut run = Hosted::start("coordinator-wake-control");
    let requests = run.env.captured_message_bodies().len();
    let back = run.take_control();
    let paused = "Sub-agent worker caller: paused";
    run.wait_for_pending(paused);
    // The engine looks for a turn to start between two commands.
    for _ in 0..3 {
        let state = run.host.snapshot();
        assert!(state["pending"].to_string().contains(paused), "{state}");
    }
    assert_eq!(run.env.captured_message_bodies().len(), requests);
    run.host.request("_sudocode/session/resume_tools", &back);
    until("the result", || !inputs(&run.env, RESULT).is_empty());
    run.host.close();
}

/// Taking control pauses the queue, so the return resumes it.
#[test]
fn results_start_a_turn_once_the_user_returns_the_tools() {
    let mut run = Hosted::start("coordinator-wake-return");
    run.lead_turn_with_a_result();
    let back = run.take_control();
    assert_eq!(run.host.idle()["paused"], true);
    run.host.request("_sudocode/session/resume_tools", &back);
    until("the result", || !inputs(&run.env, RESULT).is_empty());
    run.host.close();
}

/// An input of the user holds the queue after the return, until it is recalled.
#[test]
fn results_start_a_turn_once_the_user_recalls_its_input() {
    let mut run = Hosted::start("coordinator-wake-recall");
    run.lead_turn_with_a_result();
    let input = run.env.prompt("my next step", "single_turn_text");
    run.host.submit("human", &input, "queue");
    let back = run.take_control();
    run.host.idle();
    run.host.request("_sudocode/session/resume_tools", &back);
    run.wait_for_pending("Sub-agent worker caller: completed");
    assert_eq!(run.host.snapshot()["paused"], true);
    assert_eq!(inputs(&run.env, RESULT).len(), 0);
    let recalled = run.host.input(json!({"action": "recall"}));
    assert_eq!(recalled["recalled"][0]["clientId"], "human", "{recalled}");
    until("the result", || !inputs(&run.env, RESULT).is_empty());
    assert_eq!(run.host.idle()["paused"], false);
    assert_eq!(inputs(&run.env, "my next step").len(), 0);
    run.host.close();
}

/// Only the user goes on with a queue that a cancel paused.
#[test]
fn a_call_waits_behind_a_queue_that_the_user_paused() {
    let mut run = Hosted::start("coordinator-wake-cancelled");
    run.lead_turn_with_a_result();
    run.host.cancel();
    assert_eq!(run.host.idle()["paused"], true);
    // A takeover changes nothing about that, and the caller then calls.
    let calls = json!([post("@coordinator which one?"), block("posted", "end")]);
    let back = run.take_control();
    std::fs::write(&run.script, calls.to_string()).unwrap();
    run.host.request("_sudocode/session/resume_tools", &back);
    run.wait_for_pending("Call for the coordinator: #3 from @caller");
    wait_for(&run.place.0.join("posted"));
    let state = run.host.snapshot();
    assert_eq!(state["paused"], true, "{state}");
    assert_eq!(inputs(&run.env, RESULT).len(), 0);

    // Nobody works after this, and the user learns it.
    release(&run.place, "end");
    run.host.expect_line("\"status\":\"stalled\"").unwrap();
    // The caller was not promised a turn at once.
    let bodies = run.env.captured_message_bodies().concat();
    assert!(
        bodies.contains("unless the user paused the inputs"),
        "{bodies}"
    );
    assert_eq!(inputs(&run.env, CALL_AFTER_OTHER).len(), 0);
    let input = run.env.prompt("go on", "single_turn_text");
    run.host.submit("go-on", &input, "steer");
    until("the call", || {
        !inputs(&run.env, CALL_AFTER_OTHER).is_empty()
    });
    run.host.close();
}

/// The input queue ends with the session, so the result in it gets no turn.
#[test]
fn a_loaded_session_names_the_result_that_waited_in_a_paused_queue() {
    let mut run = Hosted::start("coordinator-wake-lost");
    run.lead_turn_with_a_result();
    run.host.cancel();
    let state = run.host.idle();
    assert_eq!(state["paused"], true, "{state}");
    let waiting = "Sub-agent worker other: completed";
    assert!(state["pending"].to_string().contains(waiting), "{state}");
    let pid = saved_run(&run.env)["members"]["other"]["agent_id"].clone();
    let hint = format!("{UNREAD}: other (pid {}).", pid.as_str().unwrap());

    run.reload();
    let told = run.turn("after the load");
    assert!(told.contains(&hint), "{told}");
    assert_eq!(inputs(&run.env, RESULT).len(), 0);
    let told = run.turn("/swarm resume");
    assert!(told.contains(&hint), "{told}");
    let read = json!([{"id": "read", "name": "pid_output", "input": {"pid": pid}}]);
    let read = run.env.tool_batch_prompt(&read);
    run.host.submit("read", &read, "queue");
    run.host.idle();
    let told = run.turn("after the reading");
    assert!(!told.contains(UNREAD), "{told}");
    run.host.close();
}

/// The run of a loaded session does not have to go on for that.
#[test]
fn a_loaded_session_reads_a_result_before_its_run_goes_on() {
    let mut run = Hosted::start("coordinator-wake-read");
    run.lead_turn_with_a_result();
    run.host.cancel();
    run.host.idle();
    let pid = saved_run(&run.env)["members"]["other"]["agent_id"].clone();
    run.reload();
    let owner = saved_run(&run.env)["owner"].clone();
    let told = run.turn("after the load");
    assert!(told.contains(UNREAD), "{told}");
    let read = json!([{"id": "read", "name": "pid_output", "input": {"pid": pid}}]);
    let read = run.env.tool_batch_prompt(&read);
    run.host.submit("read", &read, "queue");
    run.host.idle();
    let told = run.turn("after the reading");
    assert!(!told.contains(UNREAD), "{told}");
    // The session has not taken over the run by that.
    assert_eq!(saved_run(&run.env)["owner"], owner);
    let told = run.turn("/swarm resume");
    assert!(!told.contains(UNREAD), "{told}");
    run.host.close();
}

/// The turn that gets the result does not have to read it, and neither does a
/// loaded session.
#[test]
fn a_result_that_a_turn_got_is_not_named_as_unread() {
    let mut run = Hosted::start("coordinator-wake-given");
    run.lead_turn_with_a_result();
    run.host.cancel();
    assert_eq!(run.host.idle()["paused"], true);
    let input = run.env.prompt("go on", "single_turn_text");
    run.host.submit("go-on", &input, "steer");
    until("the result", || !inputs(&run.env, RESULT).is_empty());
    run.host.idle();
    let bodies = run.env.captured_message_bodies().concat();
    assert!(!bodies.contains(UNREAD), "{bodies}");
    run.reload();
    let told = run.turn("after the load");
    assert!(!told.contains(UNREAD), "{told}");
    run.host.close();
}

#[test]
fn an_input_of_the_user_stays_in_a_queue_that_a_takeover_paused() {
    let mut run = Hosted::start("coordinator-wake-human");
    run.lead_turn("caller");
    let input = run.env.prompt("my next step", "single_turn_text");
    run.host.submit("human", &input, "queue");
    let back = run.take_control();
    run.host.idle();
    run.host.request("_sudocode/session/resume_tools", &back);
    // The caller continues and ends, and that starts no turn either.
    run.wait_for_pending("Sub-agent worker caller: completed");
    let state = run.host.snapshot();
    assert_eq!(state["paused"], true, "{state}");
    assert!(
        state["pending"].to_string().contains("my next step"),
        "{state}"
    );
    assert_eq!(inputs(&run.env, "my next step").len(), 0);
    run.host.close();
}

/// scode starts the turns of this client, so it also starts an idle member
/// between two of them. The client's record keeps the result until a turn has it.
#[test]
fn a_member_starts_outside_a_turn_and_its_recorded_result_comes_once() {
    let capabilities = json!({"_meta": {"sudocode": {
        "subagentEvents": {"version": 1}, "subagentCompletions": {"version": 1}
    }}});
    let mut run = Hosted::with_capabilities("coordinator-wake-recorded", &capabilities);
    run.add("hold", &json!([block("hold", "end-lead")]));
    let mut wake = post("@caller once more");
    wake["id"] = json!("wake");
    let calls = json!([block("other", "wake"), wake, block("woken", "end-other")]);
    run.add("other", &calls);
    wait_for(&run.place.0.join("other"));
    let results = |env: &TestEnv| inputs(env, RESULT).len();
    release(&run.place, "post");
    release(&run.place, "end");
    until("the first result", || results(&run.env) == 1);
    run.host.idle();

    let again = json!([block("again", "end-again")]);
    std::fs::write(&run.script, again.to_string()).unwrap();
    release(&run.place, "wake");
    wait_for(&run.place.0.join("again"));
    wait_for(&run.place.0.join("woken"));
    // The caller works, and no turn has run since: the other worker still works.
    assert_eq!(run.host.runtime_status()["foreground"]["state"], "idle");
    let members = saved_run(&run.env)["members"].clone();
    assert_eq!(members["caller"]["generation"], 2);
    assert_eq!(members["other"]["status"], "working");
    assert_eq!(results(&run.env), 1);
    release(&run.place, "end-other");
    until("the result of the other worker", || results(&run.env) == 2);
    let receipt = result_of(&run.env, "wake");
    assert!(receipt.contains(r#"\"status\":\"running\""#), "{receipt}");
    run.host.idle();

    // The next result waits in a queue that the user paused when the session ends.
    run.lead_turn("hold");
    let later = run.env.prompt("my next step", "single_turn_text");
    run.host.submit("later", &later, "queue");
    release(&run.place, "end-again");
    until("the end of the caller", || {
        saved_run(&run.env)["members"]["caller"]["status"] == "waiting"
    });
    run.host.cancel();
    let pid = saved_run(&run.env)["members"]["caller"]["agent_id"].clone();
    let pid = pid.as_str().unwrap();
    run.wait_for_pending(&format!("Sub-agent {pid}: completed"));
    assert_eq!(run.host.snapshot()["paused"], true);
    let last = format!("<task-id>{pid}</task-id>");
    assert_eq!(inputs(&run.env, &last).len(), 0);
    run.reload();
    until("the result in the loaded session", || {
        run.host.snapshot();
        !inputs(&run.env, &last).is_empty()
    });
    run.host.idle();
    run.reload();
    let look = run.env.prompt("look around", "single_turn_text");
    run.host.submit("look", &look, "queue");
    until("the last turn", || {
        !inputs(&run.env, "look around").is_empty()
    });
    assert_eq!(run.host.idle()["pending"], json!([]));
    assert_eq!(inputs(&run.env, &last).len(), 1);
    run.host.close();
}

/// A client that starts every turn itself. Its worker `caller` calls the
/// coordinator with a post, a request and another post.
struct Prompting {
    env: TestEnv,
    host: Host,
    place: ReleaseOnDrop,
    turns: u32,
}

impl Prompting {
    fn start(name: &str, capabilities: &Value) -> Self {
        let env = TestEnv::new_mock(name);
        let place = ReleaseOnDrop(env.workspace_root().to_path_buf());
        let experiments = [
            ("SUDOCODE_EXPERIMENT_SWARM", "1"),
            ("SUDOCODE_EXPERIMENT_NONBLOCKING_INTERACTIONS", "1"),
        ];
        let host = Host::with_client_capabilities(&env, true, &experiments, capabilities);
        let mut run = Self {
            env,
            host,
            place,
            turns: 0,
        };
        run.prompt(&format!("/swarm {START}"));
        let ask = json!({"action": "request", "to": "coordinator", "text": "Which color?"});
        run.add(
            "caller",
            &json!([
                block("ready", "post"),
                post("@coordinator which one?"),
                block("posted", "ask"),
                json!({"id": "ask", "name": "handoff", "input": ask}),
                block("asked", "end"),
                json!({"id": "last", "name": "swarm_post_message", "input": {"text": "@coordinator [done] It works."}}),
            ]),
        );
        wait_for(&run.place.0.join("ready"));
        run
    }

    fn prompt(&mut self, text: &str) {
        self.turns += 1;
        let response = self.host.request(
            "session/prompt",
            &json!({
                "sessionId": self.host.session,
                "prompt": [{"type": "text", "text": text}],
                "_meta": {"traceId": format!("turn:{}", self.turns)}
            }),
        );
        assert_eq!(response["stopReason"], "end_turn", "{response}");
    }

    fn use_tool(&mut self, id: &str, name: &str, input: &Value) {
        let call = json!([{"id": id, "name": name, "input": input}]);
        let call = self.env.tool_batch_prompt(&call);
        self.prompt(&call);
    }

    fn add(&mut self, name: &str, calls: &Value) {
        let brief = self.env.tool_batch_prompt(calls);
        let input = json!({"action": "add", "name": name, "brief": brief});
        self.use_tool(&format!("add-{name}"), "swarm", &input);
    }

    /// What the coordinator is told at the start of a new turn.
    fn reminder(&mut self) -> String {
        self.turns += 1;
        let marker = format!("look {}", self.turns);
        let prompt = self.env.prompt(&marker, "single_turn_text");
        self.prompt(&prompt);
        let input = inputs(&self.env, &marker).remove(0);
        assert!(input.contains("Session coordinator."), "{input}");
        input
    }

    /// The updates about calls that the client got so far.
    fn notices(&mut self) -> Vec<Value> {
        self.host.runtime_status();
        let mut notices = self.host.infos.clone();
        notices.retain(|update| update.to_string().contains("\"called\""));
        notices
    }

    fn wait_for_notices(&mut self, expected: &[Value]) {
        until("the notice", || self.notices().len() >= expected.len());
        assert_eq!(self.notices(), expected);
    }

    /// Let the caller call twice while it works on (posts shift by `offset` briefs).
    fn calls_with_offset(&mut self, offset: u64) -> Vec<Value> {
        let mut expected = vec![notice(&json!({"posts": [1 + offset]}))];
        release(&self.place, "post");
        self.wait_for_notices(&expected);
        wait_for(&self.place.0.join("posted"));
        expected.push(notice(&json!({"requests": ["R1"]})));
        release(&self.place, "ask");
        self.wait_for_notices(&expected);
        wait_for(&self.place.0.join("asked"));
        // Nothing starts for them.
        assert_eq!(self.host.runtime_status()["foreground"]["state"], "idle");
        assert_eq!(
            saved_run(&self.env)["members"]["caller"]["status"],
            "working"
        );
        expected
    }

    /// Let the caller end with another call.
    fn end_with_offset(&mut self, expected: &mut Vec<Value>, offset: u64) {
        release(&self.place, "end");
        expected.push(notice(&json!({"posts": [2 + offset]})));
        self.wait_for_notices(expected);
        let env = &self.env;
        until("the end of the caller", || {
            saved_run(env)["members"]["caller"]["status"] == "waiting"
        });
        // Every call told the caller what becomes of it.
        for id in ["post", "ask", "last"] {
            let receipt = result_of(env, id);
            assert!(
                receipt.contains("This client starts no coordinator turn for it. The coordinator sees it in its next turn."),
                "{id}: {receipt}"
            );
        }
    }
}

/// The whole update, so nothing that a member wrote is in it.
fn notice(what: &Value) -> Value {
    let mut run = json!({"mode": "swarm", "status": "called", "startsTurn": false});
    let what = what.as_object().unwrap().clone();
    run.as_object_mut().unwrap().extend(what);
    json!({"sessionUpdate": "session_info_update", "_meta": {"sudocode": {"collaboration": run}}})
}

/// What the call `id` returned to the model.
fn result_of(env: &TestEnv, id: &str) -> String {
    let bodies = env.captured_message_bodies();
    let bodies = bodies
        .iter()
        .map(|body| serde_json::from_str::<Value>(body).unwrap());
    let blocks = bodies.flat_map(|body| {
        let messages = body["messages"].as_array().unwrap().clone();
        messages
            .into_iter()
            .flat_map(|message| message["content"].as_array().cloned().unwrap_or_default())
    });
    let mut results = blocks.filter(|block| block["tool_use_id"] == id);
    let result = results.next().unwrap_or_else(|| panic!("no result: {id}"));
    result["content"].to_string()
}

const UNREAD: &str = "you have not read their results";

#[test]
fn a_client_without_notices_and_queue_learns_of_calls_and_the_coordinator_of_results() {
    let mut run = Prompting::start("coordinator-wake-prompts", &json!({}));
    let mut expected = run.calls_with_offset(1);
    run.end_with_offset(&mut expected, 1);
    // The run saves this after the end of the caller.
    until("the unread result", || {
        saved_run(&run.env)["members"]["caller"]["unread_results"].is_array()
    });

    let pid = saved_run(&run.env)["members"]["caller"]["agent_id"].clone();
    let pid = pid.as_str().unwrap().to_owned();
    let hint = format!("{UNREAD}: caller (pid {pid}). Read each one with pid_output(pid).");
    let told = run.reminder();
    for part in [hint.as_str(), "unread calls #2, #3", "R1"] {
        assert!(told.contains(part), "{part}: {told}");
    }

    // The coordinator still knows it in a loaded session, and the client gets no
    // old call again.
    run.host.close();
    let cwd = run.env.workspace_root();
    let load = json!({"sessionId": run.host.session, "cwd": cwd, "mcpServers": []});
    run.host.request("session/load", &load);
    run.prompt("/swarm resume");
    let told = run.reminder();
    assert!(told.contains(&hint), "{told}");

    let input = json!({"pid": pid, "block": false});
    run.use_tool("read-result", "pid_output", &input);
    let result = result_of(&run.env, "read-result");
    assert!(result.contains("completed"), "{result}");
    let told = run.reminder();
    assert!(!told.contains(UNREAD), "{told}");
    assert!(told.contains("unread calls #2, #3"), "{told}");
    assert_eq!(run.notices(), expected);
    run.host.close();
}

#[test]
fn a_client_with_durable_notices_gets_the_call_and_the_result() {
    let capabilities = json!({"_meta": {"sudocode": {
        "subagentEvents": {"version": 1}, "subagentCompletions": {"version": 1}
    }}});
    let mut run = Prompting::start("coordinator-wake-durable", &capabilities);
    // While others work, a result could be merged into the unread calls.
    run.add("other", &json!([block("other", "end-other")]));
    wait_for(&run.place.0.join("other"));
    let mut expected = run.calls_with_offset(2);
    run.end_with_offset(&mut expected, 2);

    let pid = saved_run(&run.env)["members"]["caller"]["agent_id"].clone();
    let completed = run.host.incoming_request("_sudocode/subagent/completed");
    let params = &completed["params"];
    assert_eq!(params["agentId"], pid, "{completed}");
    assert_eq!(params["status"], "completed", "{completed}");
    assert_eq!(saved_run(&run.env)["members"]["other"]["status"], "working");
    let stored = json!({"completionId": params["completionId"], "disposition": "stored"});
    run.host.respond(&completed, &stored);

    let told = run.reminder();
    assert!(told.contains("unread calls #3, #4"), "{told}");
    assert!(!told.contains(UNREAD), "{told}");
    assert_eq!(run.notices(), expected);
    release(&run.place, "end-other");
    run.host.close();
}

/// It waits for the end of every member that it knows of, also after a stop.
#[test]
fn a_client_with_durable_notices_gets_the_end_of_a_stopped_member() {
    let capabilities = json!({"_meta": {"sudocode": {
        "subagentEvents": {"version": 1}, "subagentCompletions": {"version": 1}
    }}});
    let mut run = Prompting::start("coordinator-wake-stop", &capabilities);
    let pid = saved_run(&run.env)["members"]["caller"]["agent_id"].clone();
    run.prompt("/swarm stop");
    let completed = run.host.incoming_request("_sudocode/subagent/completed");
    let params = &completed["params"];
    assert_eq!(params["agentId"], pid, "{completed}");
    assert_ne!(params["status"], "completed", "{completed}");
    let stored = json!({"completionId": params["completionId"], "disposition": "stored"});
    run.host.respond(&completed, &stored);

    run.prompt(&run.env.prompt("after the stop", "single_turn_text"));
    let told = inputs(&run.env, "after the stop").remove(0);
    let stop = "The user stopped the run with /swarm stop.";
    assert!(told.contains(stop), "{told}");
    run.host.close();
}

/// The answer starts a turn, but the client has not used the input queue. So it
/// still starts every other turn itself.
#[test]
fn an_answer_to_a_question_does_not_make_the_client_a_user_of_the_queue() {
    let capabilities = json!({"_meta": {"sudocode": {
        "subagentEvents": {"version": 1}, "subagentCompletions": {"version": 1}
    }}});
    let mut run = Prompting::start("coordinator-wake-answer", &capabilities);
    let interactions = |run: &mut Prompting, mut action: Value| {
        action["sessionId"] = json!(run.host.session);
        let method = "_sudocode/session/interactions";
        run.host.request(method, &action)["requests"].clone()
    };
    interactions(&mut run, json!({"action": "configure", "enabled": true}));
    let options = json!([{"label": "red", "value": "red"}, {"label": "blue", "value": "blue"}]);
    let question = json!({"id": "q1", "prompt": "Which color?", "options": options});
    let script = run.place.0.join("question.json");
    let ask = json!([{"id": "q", "name": "AskUserQuestion", "input": {"questions": [question]}}]);
    std::fs::write(&script, ask.to_string()).unwrap();
    let batch = format!("TOOL_BATCH:{}", json!({"calls_path": script}));
    let batch = run.env.prompt(&batch, "tool_concurrency");
    run.prompt(&batch);
    std::fs::write(&script, "[]").unwrap();

    let asked = interactions(&mut run, json!({"action": "snapshot"}))[0].clone();
    let blue = json!([{"id": "q1", "value": "blue", "label": "blue"}]);
    let reply = json!({
        "action": "reply", "interaction_id": asked["id"], "revision": asked["revision"],
        "reply": {"kind": "answers", "answers": blue}
    });
    interactions(&mut run, reply);
    until("the turn of the answer", || {
        !inputs(&run.env, "interaction_reply").is_empty()
            && run.host.runtime_status()["foreground"]["state"] == "idle"
    });

    run.reminder();
    let mut expected = run.calls_with_offset(1);
    run.end_with_offset(&mut expected, 1);
    let completed = run.host.incoming_request("_sudocode/subagent/completed");
    assert_eq!(completed["params"]["status"], "completed", "{completed}");
    run.host.close();
}
