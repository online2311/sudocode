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
const CALL: &str = "Board posts that call you: #1 from @caller. Read the board with swarm_read_board. Then decide. If you have already dealt with this, end your turn.";
const RESULT: &str = "<task-notification>";

/// Ends blocked commands even if an assertion fails first.
struct ReleaseOnDrop(PathBuf);

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        for name in ["post", "ask", "end", "end-other", "end-lead"] {
            let _ = std::fs::write(self.0.join(name), "");
        }
    }
}

fn block(marker: &str, release: &str) -> Value {
    let command = format!("touch {marker}; until [ -e {release} ]; do sleep 0.05; done");
    json!({"id": marker, "name": "bash", "input": {"command": command}})
}

fn post(text: &str) -> Value {
    json!({"id": "post", "name": "swarm_post_message", "input": {"text": text}})
}

/// The text of the last message in each request that contains `text` there. A
/// turn has as many of them as inputs, because its later requests end with the
/// results of tools.
fn inputs(env: &TestEnv, text: &str) -> Vec<String> {
    let last = |body: &String| {
        let body: Value = serde_json::from_str(body).unwrap();
        let last = body["messages"].as_array().unwrap().last().unwrap();
        last["content"].as_array().map_or_else(
            || last["content"].as_str().unwrap_or_default().to_owned(),
            |blocks| {
                let texts = blocks.iter().filter_map(|block| block["text"].as_str());
                texts.collect::<Vec<_>>().join("\n")
            },
        )
    };
    let bodies = env.captured_message_bodies();
    let mut found: Vec<_> = bodies.iter().map(last).collect();
    found.retain(|last| last.contains(text));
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
    let env = TestEnv::new_mock(name);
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
    team.expect("Call for the coordinator: #1 from @caller", "the call");
    wait_for(&place.0.join("posted"));
    let told = wait_for_input(&team, CALL);
    assert!(told.ends_with(CALL), "{told}");
    assert_eq!(team.member("caller")["status"], "working");
    team.cli.send("/swarm status\r").unwrap();
    team.expect("coordinator read #0 · unread calls #1", "status");

    // Nobody is at work after this result, so it still gets a turn of its own.
    assert_eq!(inputs(&team.env, RESULT).len(), 0);
    release(&place, "end");
    wait_for_input(&team, RESULT);
    // That turn does nothing about it, and then the user has to act.
    team.expect(STALLED, "the notice");
    assert_eq!(inputs(&team.env, CALL).len(), 1);

    // The call stays unread until the post is really read.
    team = team.killed_and_resumed();
    team.turn("/swarm resume");
    team.cli.send("/swarm status\r").unwrap();
    team.expect("coordinator read #0 · unread calls #1", "after a restart");
    read_board(&mut team);
    team.cli.send("/swarm status\r").unwrap();
    team.expect("coordinator read #1", "after reading");
    let screen = team.cli.render(common::screen_contents);
    let line = screen.lines().find(|line| line.contains("read #1"));
    assert!(!line.unwrap().contains("unread"), "{screen}");
    exit(team.cli);
}

#[test]
fn a_call_and_the_result_of_its_sender_are_one_input() {
    let calls = [post("@coordinator [done] The parser works.")];
    let (mut team, place) = start("coordinator-wake-merge", &calls);
    add(&mut team, "other", &json!([block("other", "end-other")]));
    wait_for(&place.0.join("other"));
    release(&place, "post");
    team.expect("Call for the coordinator: #1 from @caller", "the call");
    wait_for_input(&team, CALL);
    team.wait_for_status("caller", "waiting");

    // Results arrive in order, so that of the caller would be first.
    release(&place, "end-other");
    let result = wait_for_input(&team, RESULT);
    assert_eq!(result.matches(RESULT).count(), 1, "{result}");
    assert!(result.contains("other"), "{result}");
    assert_eq!(inputs(&team.env, RESULT).len(), 1);
    assert_eq!(inputs(&team.env, CALL).len(), 1);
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
    team.expect("Call for the coordinator: #1 from @caller", "the call");
    wait_for_input(&team, CALL);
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
    team.expect("Call for the coordinator: #1 from @caller", "the call");
    assert_eq!(inputs(&team.env, CALL).len(), 0);
    release(&place, "end-other");
    wait_for_input(&team, CALL);
    // It follows the result that the turn waited for.
    let bodies = team.env.captured_message_bodies();
    let body = bodies.iter().find(|body| body.contains(CALL)).unwrap();
    let body: Value = serde_json::from_str(body).unwrap();
    let messages = body["messages"].as_array().unwrap();
    let before = &messages[messages.len() - 2]["content"][0];
    assert_eq!(before["tool_use_id"], "lead", "{before}");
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
    team.expect("Call for the coordinator: #1 from @caller", "the call");
    wait_until_unread(&team, "caller");
    release(&place, "end-other");
    let pid = team.member("caller")["agent_id"].clone();
    let pid = pid.as_str().unwrap();
    let told = wait_for_input(&team, "Results that you have not read");
    let text = format!("Results that you have not read: caller (pid {pid}). Read each one with pid_output(pid). Then decide. If you have already dealt with this, end your turn.");
    assert!(told.ends_with(&text), "{told}");
    // It does nothing about that, and is not told again.
    team.expect(STALLED, "the notice");
    assert_eq!(inputs(&team.env, "Results that you have not read").len(), 1);
    assert_eq!(inputs(&team.env, RESULT).len(), 0);
    exit(team.cli);
}

/// The next input of the user resumes the queue of the REPL, so the call is still
/// on its way.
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
    team.expect("Call for the coordinator: #1 from @caller", "the call");
    wait_for(&place.0.join("posted"));
    team.cli.send("\x03").unwrap();
    team.expect(
        "queued: Call for the coordinator: #1 from @caller",
        "the queue",
    );
    release(&place, "end");
    team.expect("queued: Sub-agent worker caller: completed", "the result");
    team.cli.send("/swarm resume\r").unwrap();
    wait_for_input(&team, CALL);
    // The notice does not come before that, although nobody works.
    team.expect(STALLED, "the notice");
    let screen = team.cli.render(common::screen_contents);
    let call = screen.rfind("Call for the coordinator: #1 from @caller");
    assert!(call.unwrap() < screen.find(STALLED).unwrap(), "{screen}");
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

/// The same start in a client that uses the input queue of the session.
struct Hosted {
    env: TestEnv,
    host: Host,
    script: PathBuf,
    place: ReleaseOnDrop,
}

impl Hosted {
    fn start(name: &str) -> Self {
        let env = TestEnv::new_mock(name);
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
        let mut host = Host::with_options(&env, true, &[("SUDOCODE_EXPERIMENT_SWARM", "1")]);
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
        let block = self
            .env
            .tool_batch_prompt(&json!([block("other", "end-other")]));
        let add = json!({"action": "add", "name": "other", "brief": block});
        let add = json!([{"id": "add-other", "name": "swarm", "input": add}]);
        let add = self.env.tool_batch_prompt(&add);
        self.host.submit("add-other", &add, "queue");
        self.host.idle();
        wait_for(&self.place.0.join("other"));
        self.lead_turn();
        release(&self.place, "end-other");
        until("the end of the other worker", || {
            self.host.runtime_status()["background"]["agents"] == 1
        });
    }

    fn lead_turn(&mut self) {
        let pid = saved_run(&self.env)["members"]["caller"]["agent_id"].clone();
        let input = json!({"pid": pid, "block": true});
        let wait = json!([{"id": "lead", "name": "pid_output", "input": input}]);
        let wait = format!("lead turn {}", self.env.tool_batch_prompt(&wait));
        self.host.submit("lead", &wait, "queue");
        until("the lead turn", || {
            !inputs(&self.env, "lead turn").is_empty()
        });
    }

    fn wait_for_pending(&mut self, text: &str) {
        until(text, || {
            self.host.snapshot()["pending"].to_string().contains(text)
        });
    }
}

/// A call that waits for the running turn when the user takes control.
#[test]
fn a_call_waits_until_the_user_returns_the_tools() {
    let mut run = Hosted::start("coordinator-wake-takeover");
    run.lead_turn();
    release(&run.place, "post");
    run.wait_for_pending("Call for the coordinator: #1 from @caller");

    let back = run.take_control();
    run.host.idle();
    assert_eq!(inputs(&run.env, CALL).len(), 0);
    run.host.request("_sudocode/session/resume_tools", &back);
    until("the call", || !inputs(&run.env, CALL).is_empty());
    until("the result", || !inputs(&run.env, RESULT).is_empty());
    run.host.idle();
    assert_eq!(inputs(&run.env, CALL).len(), 1);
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
    run.wait_for_pending("Call for the coordinator: #1 from @caller");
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
    assert_eq!(inputs(&run.env, CALL).len(), 0);
    let input = run.env.prompt("go on", "single_turn_text");
    run.host.submit("go-on", &input, "steer");
    until("the call", || !inputs(&run.env, CALL).is_empty());
    run.host.close();
}

#[test]
fn an_input_of_the_user_stays_in_a_queue_that_a_takeover_paused() {
    let mut run = Hosted::start("coordinator-wake-human");
    run.lead_turn();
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
        let swarm = [("SUDOCODE_EXPERIMENT_SWARM", "1")];
        let host = Host::with_client_capabilities(&env, true, &swarm, capabilities);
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

    /// Let the caller call twice while it works on.
    fn calls(&mut self) -> Vec<Value> {
        let mut expected = vec![notice(&json!({"posts": [1]}))];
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
    fn end(&mut self, expected: &mut Vec<Value>) {
        release(&self.place, "end");
        expected.push(notice(&json!({"posts": [2]})));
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
    let mut expected = run.calls();
    run.end(&mut expected);

    let pid = saved_run(&run.env)["members"]["caller"]["agent_id"].clone();
    let pid = pid.as_str().unwrap().to_owned();
    let hint = format!("{UNREAD}: caller (pid {pid}). Read each one with pid_output(pid).");
    let told = run.reminder();
    for part in [hint.as_str(), "unread calls #1, #2", "R1"] {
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
    assert!(told.contains("unread calls #1, #2"), "{told}");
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
    let mut expected = run.calls();
    run.end(&mut expected);

    let pid = saved_run(&run.env)["members"]["caller"]["agent_id"].clone();
    let completed = run.host.incoming_request("_sudocode/subagent/completed");
    let params = &completed["params"];
    assert_eq!(params["agentId"], pid, "{completed}");
    assert_eq!(params["status"], "completed", "{completed}");
    assert_eq!(saved_run(&run.env)["members"]["other"]["status"], "working");
    let stored = json!({"completionId": params["completionId"], "disposition": "stored"});
    run.host.respond(&completed, &stored);

    let told = run.reminder();
    assert!(told.contains("unread calls #1, #2"), "{told}");
    assert!(!told.contains(UNREAD), "{told}");
    assert_eq!(run.notices(), expected);
    release(&run.place, "end-other");
    run.host.close();
}
