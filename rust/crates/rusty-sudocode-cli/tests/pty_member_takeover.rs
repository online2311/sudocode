//! The user takes control of the tools while a member works, changes one of its
//! files and returns the tools. The member then continues by itself.
#[path = "support/acp_pty.rs"]
mod acp_pty;
mod common;
#[path = "support/team.rs"]
mod team;

use acp_pty::Host;
use common::TestEnv;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use team::{exit, saved_run, wait_for, Team, APPROVE};

const PAUSED: &str = "The worker builder is paused and keeps its files: the user took control of the tools, and it continues by itself after their return.";
const FINISHED: &str = r#""phase":"finished""#;
const STALLED: &str = r#""status":"stalled""#;

/// Every turn needs its own trace.
static TURN: AtomicUsize = AtomicUsize::new(0);

/// Ends the blocked command even if an assertion fails first.
struct ReleaseOnDrop(PathBuf);

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::write(self.0.join("release"), "");
    }
}

/// A session whose worker has written `own.txt` and is stopped in a command,
/// because the user has control.
struct Interrupted {
    env: TestEnv,
    host: Host,
    epoch: Value,
    /// The generation that the user stopped.
    generation: u64,
    /// What the client received while the tools stopped.
    seen: String,
    _release: ReleaseOnDrop,
}

impl Interrupted {
    /// In its first generation.
    fn new(name: &str, capabilities: &Value) -> Self {
        Self::in_generation(1, name, capabilities)
    }

    /// In the second one it goes on after a result.
    fn in_generation(generation: u64, name: &str, capabilities: &Value) -> Self {
        let env = TestEnv::new_mock(name);
        let root = env.workspace_root().to_path_buf();
        let script = root.join("script.json");
        let calls = json!([
            {"id": "own", "name": "write_file", "input": {"path": "own.txt", "content": "draft"}},
            {"id": "block", "name": "bash", "input": {
                "command": "touch blocked; until [ -e release ]; do sleep 0.05; done"
            }}
        ]);
        let first = json!([
            {"id": "first", "name": "write_file", "input": {"path": "first.txt", "content": "done"}}
        ]);
        let begin = if generation == 1 { &calls } else { &first };
        std::fs::write(&script, begin.to_string()).unwrap();
        let brief = env.prompt(
            &format!("TOOL_BATCH:{}", json!({"calls_path": script})),
            "tool_concurrency",
        );
        let swarm = [("SUDOCODE_EXPERIMENT_SWARM", "1")];
        let mut host = Host::with_client_capabilities(&env, true, &swarm, capabilities);
        let add = env.tool_batch_prompt(&json!([{
            "id": "add", "name": "swarm", "input": {
                "action": "add", "name": "builder", "brief": brief, "files": ["other.txt"],
                "model": "claude-haiku"
            }
        }]));
        prompt(&mut host, "/swarm PARITY_SCENARIO:single_turn_text start");
        prompt(&mut host, &add);
        if generation == 2 {
            wait_for_member(&env, "builder", |m| m["status"] == "waiting");
            std::fs::write(&script, calls.to_string()).unwrap();
            let post = json!({"text": "@builder go on"});
            let call = json!([{"id": "post", "name": "swarm_post_message", "input": post}]);
            prompt(&mut host, &env.tool_batch_prompt(&call));
        }
        wait_for(&root.join("blocked"));

        let epoch = take_control(&mut host);
        let seen = host.last_read.clone();
        let member = saved_run(&env)["members"]["builder"].clone();
        assert_eq!(member["status"], "paused", "{member:#}");
        assert_eq!(member["pause"]["cause"], "user", "{member:#}");

        std::fs::write(root.join("own.txt"), "by the user").unwrap();
        let calls = json!([
            {"id": "more", "name": "write_file", "input": {"path": "more.txt", "content": "done"}}
        ]);
        std::fs::write(&script, calls.to_string()).unwrap();
        // Nothing starts while the user has control.
        std::thread::sleep(Duration::from_millis(500));
        let member = &saved_run(&env)["members"]["builder"];
        assert_eq!(member["generation"], generation);
        Self {
            env,
            host,
            epoch,
            generation,
            seen,
            _release: ReleaseOnDrop(root),
        }
    }

    fn give_back(&mut self) {
        give_back(&mut self.host, &self.epoch);
    }

    /// The worker finishes in its next attempt and knows what the user did.
    fn finishes(&mut self) {
        let member = wait_for_member(&self.env, "builder", |m| m["status"] == "waiting");
        assert_eq!(member["generation"], self.generation + 1, "{member:#}");
        assert_eq!(member["failed_launches"], 0, "{member:#}");
        let root = self.env.workspace_root();
        let read = |file: &str| std::fs::read_to_string(root.join(file)).unwrap();
        assert_eq!(
            (read("own.txt"), read("more.txt")),
            ("by the user".into(), "done".into())
        );
        let told = self.env.captured_message_bodies().into_iter().any(|body| {
            body.contains("The user took control of the tools while you worked")
                && body.contains(r#"changed meanwhile: [\"own.txt\"]"#)
        });
        assert!(told, "the worker did not learn what changed");
        // It keeps the model that the user chose for it.
        let bodies = self.env.captured_message_bodies().into_iter();
        let bodies = bodies.map(|body| serde_json::from_str::<Value>(&body).unwrap());
        let own = bodies.filter(|body| body["messages"][0].to_string().contains("calls_path"));
        let models: Vec<_> = own.map(|body| body["model"].clone()).collect();
        assert!(models.len() > 2, "{models:?}");
        let chosen = |model: &Value| model == "claude-haiku-4-5-20251213";
        assert!(models.iter().all(chosen), "{models:?}");
        self.host.close();
    }
}

/// Give the control back.
fn give_back(host: &mut Host, epoch: &Value) {
    let session = host.session.clone();
    host.request(
        "_sudocode/session/resume_tools",
        &json!({"sessionId": session, "pauseEpoch": epoch}),
    );
}

/// The user takes control. Returns the epoch.
fn take_control(host: &mut Host) -> Value {
    let session = json!({"sessionId": host.session});
    let taken = host.request("_sudocode/session/pause_tools", &session);
    assert_eq!(taken["isQuiescent"], true, "{taken}");
    taken["pauseEpoch"].clone()
}

fn wait_for_member(env: &TestEnv, name: &str, ready: impl Fn(&Value) -> bool) -> Value {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let member = saved_run(env)["members"][name].clone();
        if ready(&member) {
            return member;
        }
        assert!(Instant::now() < deadline, "{name}: {member:#}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn prompt(host: &mut Host, text: &str) {
    let session = host.session.clone();
    let trace = format!("turn:{}", TURN.fetch_add(1, Ordering::Relaxed));
    let response = host.request(
        "session/prompt",
        &json!({
            "sessionId": session,
            "prompt": [{"type": "text", "text": text}],
            "_meta": {"traceId": trace}
        }),
    );
    assert_eq!(response["stopReason"], "end_turn", "{response}");
}

#[test]
fn a_worker_continues_by_itself_after_the_user_had_control() {
    let capabilities = json!({"_meta": {"sudocode": {"subagentEvents": {"version": 1}}}});
    let mut run = Interrupted::new("member-takeover", &capabilities);
    let mut updates = Vec::new();
    if !run.seen.contains(FINISHED) {
        let line = format!("[^\\r\\n]*{FINISHED}[^\\r\\n]*");
        run.seen.push_str(&run.host.expect_line(&line).unwrap());
    }
    for line in run.seen.lines() {
        let message: Value = serde_json::from_str(line.trim()).unwrap_or_default();
        let meta = message["params"]["update"]["_meta"]["sudocode"].clone();
        if let Some(reason) = meta["agentPaused"]["reason"].as_str() {
            assert!(reason.starts_with(PAUSED), "{reason}");
            updates.push("paused");
        }
        if meta["agentSpawn"]["lifecycle"]["phase"] == "finished" {
            assert_eq!(meta["agentSpawn"]["lifecycle"]["status"], "paused");
            updates.push("finished");
        }
    }
    assert_eq!(updates, ["paused", "finished"]);

    // Only the epoch of this pause returns the control.
    let session = run.host.session.clone();
    let stale = json!({"sessionId": session, "pauseEpoch": 7});
    let refused = run.host.response("_sudocode/session/resume_tools", &stale);
    assert!(refused.get("error").is_some(), "{refused}");
    run.give_back();
    run.finishes();
}

/// A result is a checkpoint, and the return continues from it.
#[test]
fn a_worker_continues_its_saved_session_after_the_user_had_control() {
    let mut run = Interrupted::in_generation(2, "member-takeover-session", &json!({}));
    let agents = run.env.workspace_root().join(".sudocode-agents");
    let session = |agent: &Value| {
        let file = format!("{}.session.jsonl", agent.as_str().unwrap());
        runtime::Session::load_from_path(agents.join(file)).unwrap()
    };
    let checkpoint = saved_run(&run.env)["members"]["builder"]["checkpoint"].clone();
    let before = session(&checkpoint);
    run.give_back();
    run.finishes();

    let member = saved_run(&run.env)["members"]["builder"].clone();
    assert_ne!(member["agent_id"], checkpoint, "{member:#}");
    let after = session(&member["agent_id"]);
    assert_eq!(after.session_id, before.session_id);
    // It has all of the first generation and nothing of the stopped one.
    let count = before.messages().len();
    for (kept, saved) in after.messages().iter().zip(before.messages()) {
        assert_eq!((&kept.role, &kept.blocks), (&saved.role, &saved.blocks));
    }
    let later = format!("{:?}", &after.messages()[count..]);
    let told =
        "This continues your last saved session, which does not show the attempt that was stopped.";
    assert!(later.contains(told), "{later}");
    assert!(!later.contains("touch blocked"), "{later}");
}

/// The user can take control again before anybody has continued.
#[test]
fn a_pause_right_after_the_return_loses_nobody() {
    let mut run = Interrupted::new("member-takeover-again", &json!({}));
    let session = run.host.session.clone();
    let root = run.env.workspace_root().to_path_buf();
    // The first attempt after the return learns what changed, and no more.
    let script = root.join("script.json");
    let more = std::fs::read_to_string(&script).unwrap();
    let block = json!([{"id": "again", "name": "bash", "input": {
        "command": "touch blocked-again; until [ -e release ]; do sleep 0.05; done"
    }}]);
    std::fs::write(&script, block.to_string()).unwrap();
    run.give_back();
    wait_for(&root.join("blocked-again"));
    run.epoch = take_control(&mut run.host);
    std::fs::write(&script, more).unwrap();
    for epoch in 2..=6 {
        assert_eq!(run.epoch, epoch);
        let back = json!({"sessionId": session, "pauseEpoch": epoch});
        let resume = "_sudocode/session/resume_tools";
        let back = run.host.send_request(resume, &back);
        run.epoch = take_control(&mut run.host);
        let back = run.host.receive(back);
        assert!(back.get("result").is_some(), "{back}");
    }
    // An evaluation that is late meets the last pause, not its end.
    std::thread::sleep(Duration::from_millis(500));
    run.give_back();
    wait_for_member(&run.env, "builder", |m| m["status"] == "waiting");
    let more = std::fs::read_to_string(root.join("more.txt"));
    assert_eq!(more.unwrap(), "done");
    let bodies = run.env.captured_message_bodies();
    let told = bodies
        .iter()
        .rfind(|body| body.contains("The user took control of the tools while you worked"));
    let told = told.expect("the worker did not learn of the pause");
    assert!(
        told.contains(r#"changed meanwhile: [\"own.txt\"]"#),
        "{told}"
    );
    run.host.close();
}

/// While the user has control, the run refuses a stop like any other prompt. One
/// that comes with the return ends the member, whether or not it has continued.
#[test]
fn a_stop_with_the_return_ends_the_member() {
    let mut run = Interrupted::new("member-takeover-stop", &json!({}));
    let session = run.host.session.clone();
    let stop = json!({"sessionId": session, "prompt": [{"type": "text", "text": "/swarm stop"}]});
    let refused = run.host.response("session/prompt", &stop);
    let error = refused["error"].to_string();
    assert!(error.contains("paused by the user"), "{refused}");
    let back = json!({"sessionId": session, "pauseEpoch": run.epoch});
    let resume = "_sudocode/session/resume_tools";
    let back = run.host.send_request(resume, &back);
    let stopped = run.host.response("session/prompt", &stop);
    assert_eq!(stopped["result"]["stopReason"], "end_turn", "{stopped}");
    assert!(run.host.receive(back).get("result").is_some());
    let ended = wait_for_member(&run.env, "builder", |m| m.get("stopping").is_none());
    assert_eq!(ended["status"], "stopped", "{ended:#}");
    std::thread::sleep(Duration::from_millis(500));
    let saved = saved_run(&run.env);
    assert_eq!(saved["phase"], "Stopped", "{saved:#}");
    assert_eq!(saved["members"]["builder"], ended, "{saved:#}");
    run.host.close();
}

/// The process ends while the user has control.
#[test]
fn a_new_process_asks_the_coordinator() {
    let Interrupted {
        env,
        host,
        _release: release,
        ..
    } = Interrupted::new("member-takeover-crash", &json!({}));
    drop(host);
    let mut team = Team::resume(env, "latest", "swarm");
    team.cli.resize(50, 400).unwrap();
    team.cli.send("/swarm status\r").unwrap();
    team.expect(
        "builder \\(worker\\) paused · .* the user took control of the tools",
        "status",
    );
    team.expect("The process that ran the active members ended", "status");
    team.turn("/swarm resume");
    let member = team.member("builder");
    assert_eq!(member["status"], "failed", "{member:#}");
    assert_eq!(member["reason"], "interrupted", "{member:#}");
    assert_eq!(member["generation"], 1, "{member:#}");
    drop(release);

    // The worker must not overwrite what the user did meanwhile.
    team.call(
        &json!({
            "action": "return", "name": "builder", "scope": ["own.txt"],
            "reason": "PARITY_SCENARIO:single_turn_text go on"
        }),
        "Sub-agent return worker builder: completed",
    );
    let told = team.env.captured_message_bodies().into_iter().any(|body| {
        body.contains("Your earlier attempt was interrupted.")
            && body.contains("The user took control of the tools during an earlier attempt")
            && body.contains(r#"changed meanwhile: [\"own.txt\"]"#)
    });
    assert!(told, "the worker did not learn what changed");
    exit(team.cli);
}

/// Both checks of a Teamwork run start over. The reviewer had reported before,
/// and an attempt that does not approve either answers nothing.
#[test]
fn interrupted_checks_start_over_and_still_owe_their_answer() {
    let env = TestEnv::new_mock("member-takeover-checks");
    let root = env.workspace_root().to_path_buf();
    let _release = ReleaseOnDrop(root.clone());
    let calls = |name: &str, calls: Value| {
        let path = root.join(name);
        std::fs::write(&path, calls.to_string()).unwrap();
        let batch = format!("TOOL_BATCH:{}", json!({"calls_path": path}));
        env.prompt(&batch, "tool_concurrency")
    };
    let teamwork = [("SUDOCODE_EXPERIMENT_TEAMWORK", "1")];
    let mut host = Host::with_client_capabilities(&env, true, &teamwork, &json!({}));
    let add = |host: &mut Host, name: &str, role: &str, brief: &str| {
        let input = json!({"action": "add", "name": name, "role": role, "brief": brief});
        let call = json!([{"id": format!("add-{name}"), "name": "teamwork", "input": input}]);
        prompt(host, &env.tool_batch_prompt(&call));
    };
    let start = "/teamwork [skip-interview] PARITY_SCENARIO:single_turn_text start";
    prompt(&mut host, start);
    let write = json!([
        {"id": "part", "name": "write_file", "input": {"path": "part.txt", "content": "whole"}}
    ]);
    add(&mut host, "builder", "worker", &calls("builder", write));
    wait_for_member(&env, "builder", |m| m["status"] == "waiting");
    let report = "PARITY_SCENARIO:single_turn_text report";
    add(&mut host, "critic", "reviewer", report);
    wait_for_member(&env, "critic", |m| m["status"] == "delivered");

    let read = json!({"path": "part.txt"});
    let look = json!([
        {"id": "look", "name": "read_file", "input": read},
        {"id": "wait", "name": "read_file", "input": read, "stream_wait_for": root.join("release")}
    ]);
    let look = calls("critic", look);
    add(&mut host, "critic", "reviewer", &look);
    let block = json!([{"id": "block", "name": "bash", "input": {
        "command": "touch blocked; until [ -e release ]; do sleep 0.05; done"
    }}]);
    add(&mut host, "verify", "verifier", &calls("verify", block));
    wait_for(&root.join("blocked"));
    let epoch = take_control(&mut host);
    for (name, generation) in [("critic", 2), ("verify", 1)] {
        let member = saved_run(&env)["members"][name].clone();
        assert_eq!(member["status"], "paused", "{member:#}");
        assert_eq!(member["generation"], generation, "{member:#}");
    }

    std::fs::write(root.join("part.txt"), "by the user").unwrap();
    calls(
        "critic",
        json!([{"id": "look", "name": "read_file", "input": read}]),
    );
    let check = json!([
        {"id": "check", "name": "bash", "input": {"command": "grep -q 'by the user' part.txt"}}
    ]);
    calls("verify", check);
    give_back(&mut host, &epoch);
    let critic = wait_for_member(&env, "critic", |m| m["status"] == "delivered");
    assert_eq!(critic["generation"], 3, "{critic:#}");
    let bodies = env.captured_message_bodies();
    let mut critic = bodies.iter().filter(|body| !body.contains("grep -q"));
    let seen = critic.any(|body| body.contains("by the user"));
    assert!(seen, "the reviewer did not read what the user wrote");
    let verify = wait_for_member(&env, "verify", |m| m["status"] == "delivered");
    assert_eq!(verify["generation"], 2, "{verify:#}");
    assert!(verify["evidence"].is_string(), "{verify:#}");

    add(&mut host, "friend", "reviewer", APPROVE);
    let friend = wait_for_member(&env, "friend", |m| m["status"] == "delivered");
    assert!(friend["evidence"].is_string(), "{friend:#}");
    let finish = json!([{"id": "finish", "name": "teamwork", "input": {"action": "finish"}}]);
    let finish = env.tool_batch_prompt(&finish);
    prompt(&mut host, &finish);
    let refused = &host.last_read;
    assert!(refused.contains("critic"), "{refused}");
    assert_eq!(saved_run(&env)["phase"], "Running", "{refused}");
    add(&mut host, "critic", "reviewer", APPROVE);
    wait_for_member(&env, "critic", |m| m["evidence"].is_string());
    prompt(&mut host, &finish);
    assert_eq!(saved_run(&env)["phase"], "Verified", "{}", host.last_read);
    host.close();
}

/// Such a client accepts members only in a coordinator turn. It knows already
/// that the worker stopped, so without a notice nobody would start that turn.
fn hears_who_waits(name: &str, acknowledged_before_the_return: bool) {
    let capabilities = json!({"_meta": {"sudocode": {
        "subagentEvents": {"version": 1}, "subagentCompletions": {"version": 1}
    }}});
    let mut run = Interrupted::new(name, &capabilities);
    let ended = run.host.incoming_request("_sudocode/subagent/completed");
    let message = ended["params"]["message"].as_str().unwrap();
    assert!(message.contains(PAUSED), "{message}");
    let id = &ended["params"]["completionId"];
    let stored = json!({"completionId": id, "disposition": "stored"});
    if acknowledged_before_the_return {
        run.host.respond(&ended, &stored);
        run.give_back();
    } else {
        run.give_back();
        // The engine answers this after it has looked who can continue.
        run.host.runtime_status();
        assert!(!run.host.last_read.contains(STALLED));
        run.host.respond(&ended, &stored);
    }
    let notice = run
        .host
        .expect_line(&format!("[^\\r\\n]*{STALLED}[^\\r\\n]*"));
    let reason =
        "The worker builder stopped when the user took control and continues once the tools are returned, at the latest with the next turn.";
    assert!(
        notice.as_ref().is_ok_and(|n| n.contains(reason)),
        "{notice:?}"
    );
    let member = saved_run(&run.env)["members"]["builder"].clone();
    assert_eq!(member["status"], "paused", "{member:#}");
    prompt(&mut run.host, "/swarm status");
    let status = &run.host.last_read;
    assert!(status.contains("builder (worker) paused · "), "{status}");
    assert!(
        status.contains(" · keeps its files · the user took control"),
        "{status}"
    );
    // Once is enough.
    assert!(!status.contains(STALLED), "{status}");
    prompt(&mut run.host, "PARITY_SCENARIO:single_turn_text next");
    run.finishes();
}

#[test]
fn a_client_that_records_results_hears_who_waits_for_the_next_turn() {
    hears_who_waits("member-takeover-recorded", true);
}

/// The result of the takeover still waits for its acknowledgement when the tools
/// come back. It starts no turn, so the notice follows the acknowledgement.
#[test]
fn a_late_acknowledgement_does_not_hide_who_waits_for_the_next_turn() {
    hears_who_waits("member-takeover-late", false);
}
