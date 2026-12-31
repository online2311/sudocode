//! Member lineage: resume vs fork (`add(from=...)`) and succession (`add(succeeds=...)`).
#![cfg(unix)]
#[path = "support/acp_pty.rs"]
mod acp_pty;
mod common;
#[path = "support/team.rs"]
mod team;

use common::TestEnv;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use team::{exit, wait_for, Team, APPROVE};

const START: &str = "PARITY_SCENARIO:single_turn_text start";
const SETTLE: &str = "PARITY_SCENARIO:single_turn_text settle";
const TIMEOUT: Duration = Duration::from_secs(20);

fn wait_until(team: &Team, context: &str, test: impl Fn() -> bool) {
    let deadline = Instant::now() + TIMEOUT;
    while !test() {
        assert!(
            Instant::now() < deadline,
            "timed out: {context}\n{:#}",
            team.run()
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn agent_session(env: &TestEnv, agent_id: &str) -> runtime::Session {
    let path = env
        .workspace_root()
        .join(".sudocode-agents")
        .join(format!("{agent_id}.session.jsonl"));
    runtime::Session::load_from_path(path).unwrap()
}

fn bodies_mentioning(env: &TestEnv, needle: &str) -> Vec<String> {
    env.captured_message_bodies()
        .into_iter()
        .filter(|body| body.contains(needle))
        .collect()
}

fn script_brief(env: &TestEnv, path: &Path, calls: &Value) -> String {
    std::fs::write(path, calls.to_string()).unwrap();
    let cfg = json!({"calls_path": path});
    env.prompt(&format!("TOOL_BATCH:{cfg}"), "tool_concurrency")
}

struct GateDrop(PathBuf);
impl Drop for GateDrop {
    fn drop(&mut self) {
        let _ = std::fs::write(&self.0, "");
    }
}

fn setup_worker_with_resume_and_request(
    team: &mut Team,
    root: &Path,
    hold_gate: &Path,
) -> runtime::Session {
    let w1_script = root.join("w1-script.json");
    let w1_brief = script_brief(
        &team.env,
        &w1_script,
        &json!([
            {"id": "w1-write", "name": "write_file", "input": {"path": "w1.txt", "content": "IMPLEMENTER_PRIVATE_NOTE_ALPHA"}},
            {"id": "w1-post", "name": "swarm_post_message", "input": {"text": "Ready IMPLEMENTER_PRIVATE_NOTE_ALPHA"}}
        ]),
    );
    let add_w1 = team.env.tool_batch_prompt(&json!([{
        "id": "add-w1", "name": "swarm", "input": {
            "action": "add", "name": "worker1", "role": "worker",
            "brief": w1_brief, "files": ["w1.txt"]
        }
    }]));
    team.turn(&add_w1);
    wait_until(team, "worker1 finished gen 1", || {
        let m = team.member("worker1");
        m["status"] == "waiting" && m["generation"] == 1
    });
    team.turn(SETTLE);

    let w1_agent_1 = team.member("worker1")["agent_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let w1_ckpt_1 = team.member("worker1")["checkpoint"]
        .as_str()
        .unwrap()
        .to_owned();
    let w1_session_1 = agent_session(&team.env, &w1_ckpt_1);

    // Resume: post @worker1, continuing worker1 in the same Session.session_id.
    std::fs::write(
        &w1_script,
        json!([
            {"id": "w1-resume-note", "name": "swarm_post_message", "input": {"text": "Resumed IMPLEMENTER_PRIVATE_NOTE_RESUMED"}}
        ])
        .to_string(),
    )
    .unwrap();
    let resume_post = team.env.tool_batch_prompt(&json!([{
        "id": "wake-w1", "name": "swarm_post_message", "input": {"text": "@worker1 resume work"}
    }]));
    team.turn(&resume_post);
    wait_until(team, "worker1 finished gen 2", || {
        let m = team.member("worker1");
        m["status"] == "waiting" && m["generation"] == 2
    });
    team.turn(SETTLE);

    let w1_ckpt_2 = team.member("worker1")["checkpoint"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(w1_agent_1, w1_ckpt_2);
    let w1_session_2 = agent_session(&team.env, &w1_ckpt_2);
    assert_eq!(w1_session_1.session_id, w1_session_2.session_id);

    gate_worker1_and_send_request(team, root, &w1_script, hold_gate);
    w1_session_2
}

fn gate_worker1_and_send_request(team: &mut Team, root: &Path, w1_script: &Path, hold_gate: &Path) {
    let gate_name = hold_gate.file_name().unwrap().to_str().unwrap();
    std::fs::write(
        w1_script,
        json!([
            {"id": "w1-hold", "name": "bash", "input": {"command": format!("touch at-fork-w1; until [ -e {gate_name} ]; do sleep 0.05; done")}},
            {"id": "w1-reply-r1", "name": "handoff", "input": {"action": "reply", "request_id": "R1", "revision": 1, "text": "worker1 answered R1"}}
        ])
        .to_string(),
    )
    .unwrap();
    let hold_post = team.env.tool_batch_prompt(&json!([{
        "id": "hold-w1-post", "name": "swarm_post_message", "input": {"text": "@worker1 hold"}
    }]));
    team.turn(&hold_post);
    wait_for(&root.join("at-fork-w1"));

    let requester_script = root.join("req-script.json");
    let req_brief = script_brief(
        &team.env,
        &requester_script,
        &json!([
            {"id": "req-write", "name": "write_file", "input": {"path": "asker.txt", "content": "asker"}},
            {"id": "req-ask", "name": "handoff", "input": {"action": "request", "to": "worker1", "text": "WORKER1_SOLE_REQUEST_DO_NOT_FORK"}}
        ]),
    );
    let add_asker = team.env.tool_batch_prompt(&json!([{
        "id": "add-asker", "name": "swarm", "input": {
            "action": "add", "name": "asker", "role": "worker",
            "brief": req_brief, "files": ["asker.txt"]
        }
    }]));
    team.turn(&add_asker);
    wait_until(team, "asker asked worker1", || {
        !team.run()["requests"]["list"]
            .as_array()
            .unwrap_or(&vec![])
            .is_empty()
            && team.member("asker")["status"] == "waiting"
    });
    std::fs::write(
        &requester_script,
        json!([
            {"id": "req-resolve", "name": "handoff", "input": {"action": "resolve", "request_id": "R1", "revision": 1, "text": "asker resolved"}}
        ])
        .to_string(),
    )
    .unwrap();
    team.turn(SETTLE);
}

fn verify_fork_isolation_and_restricted_refusal(
    team: &mut Team,
    root: &Path,
    w1_session_2: &runtime::Session,
) {
    let post_before_fork = team.env.tool_batch_prompt(&json!([{
        "id": "post-before-fork", "name": "swarm_post_message", "input": {"text": "UNREAD_BEFORE_FORK_MARKER"}
    }]));
    team.turn(&post_before_fork);

    // Reject mutual exclusion `from` + `succeeds`.
    let bad_both = team.env.tool_batch_prompt(&json!([{
        "id": "bad-both", "name": "swarm", "input": {
            "action": "add", "name": "bad", "role": "worker",
            "brief": "Bad both", "files": ["bad.txt"],
            "from": "worker1", "succeeds": "asker"
        }
    }]));
    team.turn(&bad_both);
    assert_ne!(
        bodies_mentioning(&team.env, "cannot be used together").len(),
        0,
        "expected mutual exclusion refusal"
    );

    let head_before_fork = team.run()["post_index"].as_array().unwrap().len() as u64;
    let fork_script = root.join("fork-script.json");
    let fork_brief_text = script_brief(
        &team.env,
        &fork_script,
        &json!([
            {"id": "fork-write", "name": "write_file", "input": {"path": "fork.txt", "content": "FORK_OUTPUT"}}
        ]),
    );
    let fork_brief = format!("FORK_ASSIGNMENT_BRIEF_KEEP_ME\n{fork_brief_text}");
    let add_fork = team.env.tool_batch_prompt(&json!([{
        "id": "add-fork", "name": "swarm", "input": {
            "action": "add", "name": "forked", "role": "worker",
            "brief": fork_brief, "files": ["fork.txt"],
            "from": "worker1"
        }
    }]));
    team.turn(&add_fork);
    wait_until(team, "forked finished gen 1", || {
        let m = team.member("forked");
        m["status"] == "waiting" && m["generation"] == 1
    });
    team.turn(SETTLE);

    let forked = team.member("forked");
    let forked_agent = forked["agent_id"].as_str().unwrap().to_owned();
    assert_ne!(forked_agent, team.member("worker1")["agent_id"]);
    assert_eq!(forked["read"], head_before_fork);
    assert!(forked["pending"].is_null());

    let forked_session = agent_session(&team.env, &forked_agent);
    assert_ne!(forked_session.session_id, w1_session_2.session_id);
    let forked_prompt_bodies = bodies_mentioning(&team.env, "You are @forked");
    assert_ne!(
        forked_prompt_bodies.len(),
        0,
        "forked worker never received You are @forked"
    );
    let latest_fork_body = forked_prompt_bodies.last().unwrap();
    assert!(
        latest_fork_body.contains("FORK_ASSIGNMENT_BRIEF_KEEP_ME"),
        "fork dropped brief: {latest_fork_body}"
    );
    assert!(
        latest_fork_body.contains("IMPLEMENTER_PRIVATE_NOTE_ALPHA"),
        "fork missing source checkpoint context: {latest_fork_body}"
    );
    assert!(
        !latest_fork_body.contains("WORKER1_SOLE_REQUEST_DO_NOT_FORK"),
        "fork leaked source requests: {latest_fork_body}"
    );
    assert!(
        !latest_fork_body.contains("UNREAD_BEFORE_FORK_MARKER"),
        "fork leaked pre-fork unread post: {latest_fork_body}"
    );
}

#[test]
fn resume_vs_fork_isolates_requests_and_read_cursor_preserves_brief_and_blocks_restricted() {
    let env = TestEnv::new_mock("lineage-fork");
    let root = env.workspace_root().to_path_buf();
    let hold_gate = root.join("release-fork-w1");
    let _drop = GateDrop(hold_gate.clone());
    let mut team = Team::start(env, "swarm", START);

    let w1_session_2 = setup_worker_with_resume_and_request(&mut team, &root, &hold_gate);
    verify_fork_isolation_and_restricted_refusal(&mut team, &root, &w1_session_2);

    // Release gated worker1 so R1 settles before independent reviewer runs.
    std::fs::write(&hold_gate, "").unwrap();
    wait_until(&team, "worker1 finished gen 3 and R1 resolved", || {
        team.member("worker1")["status"] == "waiting"
            && team.run()["requests"]["list"]
                .as_array()
                .is_some_and(|list| list.iter().all(|r| r["state"] == "resolved"))
    });
    team.turn(SETTLE);

    // S5 restricted channel check: once worker1 has access to a restricted post,
    // forking from worker1 is refused.
    let secret = team.env.tool_batch_prompt(&json!([
        {"id": "ch-create", "name": "swarm_channel", "input": {"action": "create", "name": "secret", "topic": "Restricted", "members": ["worker1"]}},
        {"id": "ch-post", "name": "swarm_post_message", "input": {"text": "RESTRICTED_CHANNEL_PAYLOAD", "channel": "secret"}}
    ]));
    team.turn(&secret);
    wait_until(&team, "worker1 ran secret post", || {
        team.member("worker1")["status"] == "waiting"
    });
    team.turn(SETTLE);

    let refused_fork = team.env.tool_batch_prompt(&json!([{
        "id": "refused-fork", "name": "swarm", "input": {
            "action": "add", "name": "fork_blocked", "role": "worker",
            "brief": "Should be refused", "files": ["blocked.txt"],
            "from": "worker1"
        }
    }]));
    team.turn(&refused_fork);
    assert!(team.member("fork_blocked").is_null());
    assert_ne!(
        bodies_mentioning(&team.env, "may have read restricted channel posts").len(),
        0,
        "expected restricted fork refusal"
    );

    // Independent reviewer receives zero implementer private session history.
    let review_brief = format!("REVIEW_ISOLATION_CHECK\n{APPROVE}");
    let add_reviewer = team.env.tool_batch_prompt(&json!([{
        "id": "add-rev", "name": "swarm", "input": {
            "action": "add", "name": "rev", "role": "reviewer",
            "brief": review_brief, "files": []
        }
    }]));
    team.turn(&add_reviewer);
    wait_until(&team, "reviewer delivered", || {
        team.member("rev")["status"] == "delivered"
    });
    team.turn(SETTLE);

    let rev_bodies: Vec<_> = bodies_mentioning(&team.env, "REVIEW_ISOLATION_CHECK")
        .into_iter()
        .filter(|body| body.contains("You are @rev."))
        .collect();
    assert_ne!(rev_bodies.len(), 0, "reviewer did not run");
    for body in &rev_bodies {
        assert!(
            !body.contains("IMPLEMENTER_PRIVATE_NOTE_RESUMED"),
            "reviewer leaked implementer session history: {body}"
        );
        assert!(
            !body.contains("RESTRICTED_CHANNEL_PAYLOAD"),
            "reviewer leaked restricted channel post: {body}"
        );
    }

    exit(team.cli);
}

fn start_helper_and_gated_w1(team: &mut Team, root: &Path) {
    let helper_script = root.join("helper-script.json");
    let helper_brief = script_brief(
        &team.env,
        &helper_script,
        &json!([
            {"id": "h-write", "name": "write_file", "input": {"path": "helper.txt", "content": "helper"}},
            {"id": "h-reply", "name": "handoff", "input": {"action": "reply", "request_id": "R1", "revision": 1, "text": "HELPER_ANSWER_R1"}}
        ]),
    );
    let add_helper = team.env.tool_batch_prompt(&json!([{
        "id": "add-helper", "name": "swarm", "input": {
            "action": "add", "name": "helper", "role": "worker",
            "brief": helper_brief, "files": ["helper.txt"]
        }
    }]));
    team.turn(&add_helper);
    wait_until(team, "helper waiting", || {
        team.member("helper")["status"] == "waiting"
    });
    team.turn(SETTLE);

    let w1_script = root.join("w1-script.json");
    let w1_brief = format!(
        "PRIV_W1_SESSION_MARKER\n{}",
        script_brief(
            &team.env,
            &w1_script,
            &json!([
                {"id": "w1-legacy", "name": "write_file", "input": {"path": "legacy.txt", "content": "legacy"}},
                {"id": "w1-ask-helper", "name": "handoff", "input": {"action": "request", "to": "helper", "text": "R1_FROM_W1_TO_HELPER"}},
                {"id": "w1-hold", "name": "bash", "input": {"command": "touch at-w1; until [ -e release-w1 ]; do sleep 0.05; done"}}
            ]),
        )
    );
    let add_w1_and_rev = team.env.tool_batch_prompt(&json!([
        {"id": "add-w1", "name": "swarm", "input": {
            "action": "add", "name": "w1", "role": "worker",
            "brief": w1_brief, "files": ["w1.txt"]
        }},
        {"id": "add-rev", "name": "swarm", "input": {
            "action": "add", "name": "rev", "role": "reviewer",
            "brief": format!("REVIEW_S9_VERIFY\n{APPROVE}"), "files": [],
            "depends_on": ["w1"]
        }}
    ]));
    team.turn(&add_w1_and_rev);
    wait_for(&root.join("at-w1"));
}

fn setup_succession_gated_workers(team: &mut Team, root: &Path, gate_path: &Path) -> PathBuf {
    start_helper_and_gated_w1(team, root);

    // Add ann while w1 is gated (`working`), so ann submits R2 to w1 before w1 fails.
    let ann_script = root.join("ann-script.json");
    let ann_brief = script_brief(
        &team.env,
        &ann_script,
        &json!([
            {"id": "ann-write", "name": "write_file", "input": {"path": "ann.txt", "content": "ann"}},
            {"id": "ann-ask", "name": "handoff", "input": {"action": "request", "to": "w1", "text": "R2_ASK_FOR_W1_THEN_W2"}}
        ]),
    );
    let add_ann = team.env.tool_batch_prompt(&json!([{
        "id": "add-ann", "name": "swarm", "input": {
            "action": "add", "name": "ann", "role": "worker",
            "brief": ann_brief, "files": ["ann.txt"]
        }
    }]));
    team.turn(&add_ann);
    wait_until(team, "ann waiting and R2 submitted to w1", || {
        team.member("ann")["status"] == "waiting"
            && team.run()["requests"]["list"]
                .as_array()
                .is_some_and(|list| list.len() >= 2)
    });

    // While w1 is working, succession MUST be refused.
    let while_working = team.env.tool_batch_prompt(&json!([{
        "id": "succeed-working", "name": "swarm", "input": {
            "action": "add", "name": "w2", "role": "worker",
            "brief": "Too early", "succeeds": "w1"
        }
    }]));
    team.turn(&while_working);
    assert!(team.member("w2").is_null());
    assert_ne!(
        bodies_mentioning(&team.env, "while it is at work").len(),
        0,
        "expected refusal while w1 is working"
    );
    team.turn(SETTLE);

    std::fs::write(
        &ann_script,
        json!([
            {"id": "ann-resolve-r2", "name": "handoff", "input": {"action": "resolve", "request_id": "R2", "revision": 2, "text": "ann confirmed w2"}}
        ])
        .to_string(),
    )
    .unwrap();
    // Force w1's checkpoint write to fail (mimicking session persistence failure) so
    // w1 ends with status="failed", held writes, blocked `rev`, and R2 in Exception.
    let w1_pid = team.member("w1")["agent_id"].as_str().unwrap().to_owned();
    let w1_session = root
        .join(".sudocode-agents")
        .join(format!("{w1_pid}.session.jsonl"));
    std::fs::create_dir_all(&w1_session).unwrap();
    std::fs::write(gate_path, "").unwrap();
    wait_until(team, "w1 failed and rev blocked", || {
        team.member("w1")["status"] == "failed" && team.member("rev")["status"] == "blocked"
    });
    team.turn(SETTLE);
    root.join("w2-script.json")
}

#[test]
fn succession_refuses_while_working_transfers_state_retires_old_and_isolates_reviewer() {
    let env = TestEnv::new_mock("lineage-succeed");
    let root = env.workspace_root().to_path_buf();
    let gate_path = root.join("release-w1");
    let _drop = GateDrop(gate_path.clone());
    let mut team = Team::start(env, "swarm", START);

    let w2_script = setup_succession_gated_workers(&mut team, &root, &gate_path);
    let w2_brief = format!(
        "PRIV_W2_SESSION_MARKER\n{}",
        script_brief(
            &team.env,
            &w2_script,
            &json!([
                {"id": "w2-file", "name": "write_file", "input": {"path": "w1.txt", "content": "by w2"}},
                {"id": "w2-resolve-r1", "name": "handoff", "input": {"action": "resolve", "request_id": "R1", "revision": 1, "text": "w2 resolved R1"}},
                {"id": "w2-reply-r2", "name": "handoff", "input": {"action": "reply", "request_id": "R2", "revision": 2, "text": "w2 answered R2"}}
            ]),
        )
    );
    let add_w2 = team.env.tool_batch_prompt(&json!([{
        "id": "add-w2", "name": "swarm", "input": {
            "action": "add", "name": "w2", "role": "worker",
            "brief": w2_brief, "succeeds": "w1"
        }
    }]));
    team.turn(&add_w2);

    wait_until(&team, "w2 waiting, R2 resolved, rev delivered", || {
        team.member("w2")["status"] == "waiting"
            && team.member("rev")["status"] == "delivered"
            && team.run()["requests"]["list"]
                .as_array()
                .is_some_and(|list| list.iter().all(|r| r["state"] == "resolved"))
    });
    team.turn(SETTLE);

    let run = team.run();
    assert_eq!(run["members"]["w1"]["status"], "killed");
    assert!(run["members"]["w1"]["pending"].is_null());
    assert!(run["members"]["w1"]["held"].is_null());
    assert_eq!(run["members"]["rev"]["depends_on"], json!(["w2"]));
    assert_eq!(run["members"]["w2"]["files"], json!(["w1.txt"]));
    assert_eq!(
        run["members"]["w2"]["written"],
        json!(["legacy.txt", "w1.txt"])
    );
    let r1 = run["requests"]["list"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["number"] == 1)
        .unwrap();
    let r2 = run["requests"]["list"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["number"] == 2)
        .unwrap();
    assert_eq!(r1["from"], "w2");
    assert_eq!(r1["state"], "resolved");
    assert_eq!(r2["to"], "w2");
    assert_eq!(r2["round"], 2);
    assert_eq!(r2["former"], json!([[1, "w1"]]));
    assert_eq!(r2["state"], "resolved");

    let verifier_brief = team.runs("test -f w1.txt && test -f legacy.txt");
    let finish_calls = team.env.tool_batch_prompt(&json!([{
        "id": "add-ver", "name": "swarm", "input": {
            "action": "add", "name": "ver", "role": "verifier",
            "brief": verifier_brief, "files": []
        }
    }]));
    team.turn(&finish_calls);
    wait_until(&team, "ver delivered", || {
        team.member("ver")["status"] == "delivered"
    });
    team.turn(SETTLE);

    let do_finish = team.env.tool_batch_prompt(&json!([{
        "id": "fin", "name": "swarm", "input": {"action": "finish"}
    }]));
    team.turn(&do_finish);
    assert_eq!(team.run()["phase"], "Verified", "{:#}", team.run());

    let rev_bodies: Vec<_> = bodies_mentioning(&team.env, "REVIEW_S9_VERIFY")
        .into_iter()
        .filter(|body| body.contains("You are @rev."))
        .collect();
    assert_ne!(rev_bodies.len(), 0);
    for body in &rev_bodies {
        assert!(
            !body.contains("PRIV_W1_SESSION_MARKER") && !body.contains("PRIV_W2_SESSION_MARKER"),
            "reviewer leaked implementer prompt/session: {body}"
        );
    }
    exit(team.cli);
}
