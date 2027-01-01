//! Depth-1 local helper workflow across Teamwork and Swarm.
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
use team::{exit, wait_for, Team};

const START: &str = "PARITY_SCENARIO:single_turn_text start";
const SETTLE: &str = "PARITY_SCENARIO:single_turn_text settle";
const TIMEOUT: Duration = Duration::from_secs(20);

fn wait_until(team: &Team, context: &str, test: impl Fn() -> bool) {
    let deadline = Instant::now() + TIMEOUT;
    while !test() {
        assert!(
            Instant::now() < deadline,
            "timed out: {context}\n{}\n{:#}",
            team.cli.render(common::screen_contents),
            team.run()
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn script_brief(env: &TestEnv, path: &Path, calls: &Value) -> String {
    std::fs::write(path, calls.to_string()).unwrap();
    let cfg = json!({"calls_path": path});
    env.prompt(&format!("TOOL_BATCH:{cfg}"), "tool_concurrency")
}

struct GateDrop(Vec<PathBuf>);
impl Drop for GateDrop {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = std::fs::write(path, "");
        }
    }
}

#[test]
fn teamwork_and_swarm_helper_workflow_write_lock_depth_ownership_and_cleanup() {
    for tool in ["teamwork", "swarm"] {
        run_helper_workflow(tool);
    }
}

fn run_helper_workflow(tool: &'static str) {
    let env = TestEnv::new_mock(&format!("helper-{tool}"));
    let root = env.workspace_root().to_path_buf();
    let h1_at_gate = root.join("h1-at-gate");
    let h1_release = root.join("h1-release");
    let w1_reclaim_gate = root.join("w1-reclaim-gate");
    let _drop_gates = GateDrop(vec![h1_release.clone(), w1_reclaim_gate.clone()]);

    let w1_script = root.join("w1-script.json");
    let h1_script = root.join("h1-script.json");

    let h1_brief = script_brief(
        &env,
        &h1_script,
        &json!([
            {"id": "h1-wait", "name": "bash", "input": {"command": "touch h1-at-gate; until [ -e h1-release ]; do sleep 0.05; done"}},
            {"id": "h1-bad-write", "name": "write_file", "input": {"path": "a.txt", "content": "stolen"}},
            {"id": "h1-depth2", "name": "helper", "input": {"action": "add", "name": "h2", "brief": "nested"}},
            {"id": "h1-write", "name": "write_file", "input": {"path": "b.txt", "content": "from-h1"}},
            {"id": "h1-reply", "name": "handoff", "input": {"action": "reply", "request_id": "R1", "revision": 1, "text": "h1 finished b.txt"}}
        ]),
    );

    let w1_brief = script_brief(
        &env,
        &w1_script,
        &json!([
            {"id": "w1-add-h1", "name": "helper", "input": {"action": "add", "name": "h1", "files": ["b.txt"], "brief": h1_brief}},
            {"id": "w1-locked-write", "name": "write_file", "input": {"path": "b.txt", "content": "blocked-by-h1"}},
            {"id": "w1-own-write", "name": "write_file", "input": {"path": "a.txt", "content": "from-w1"}}
        ]),
    );

    let mut team = Team::start(env, tool, START);
    let add_w1 = team.env.tool_batch_prompt(&json!([{
        "id": "add-w1", "name": tool, "input": {
            "action": "add", "name": "w1", "role": "worker",
            "brief": w1_brief, "files": ["a.txt", "b.txt"]
        }
    }]));
    team.turn(&add_w1);

    wait_for(&h1_at_gate);
    wait_until(&team, "w1 finished turn 1 while h1 works", || {
        let m = team.member("w1");
        m["status"] == "waiting" && m["generation"] == 1
    });

    verify_active_helper_isolation(&mut team, tool, &root);

    // Prepare w1 Turn 2 BEFORE releasing h1 so w1 wakes after h1 replies.
    std::fs::write(
            &w1_script,
            json!([
                {"id": "w1-wait-idle", "name": "bash", "input": {"command": "until [ -e w1-reclaim-gate ]; do sleep 0.05; done"}},
                {"id": "w1-read-b", "name": "read_file", "input": {"path": "b.txt"}},
                {"id": "w1-reclaim", "name": "write_file", "input": {"path": "b.txt", "content": "reclaimed-by-w1"}},
                {"id": "w1-resolve", "name": "handoff", "input": {"action": "resolve", "request_id": "R1", "revision": 1, "text": "Verified h1 result"}},
                {"id": "w1-h-status", "name": "helper", "input": {"action": "status"}}
            ])
            .to_string(),
        )
        .unwrap();

    std::fs::write(&h1_release, "").unwrap();
    wait_until(&team, "h1 idle after reply", || {
        let m = team.member("h1");
        m["status"] == "waiting" && m["pending"].is_null() && m["work"]["new"] != true
    });
    // Depth=1 prevented nested helper, and h1's write to a.txt failed scope check.
    assert!(team.member("h2").is_null());
    assert_eq!(
        std::fs::read_to_string(root.join("a.txt")).unwrap(),
        "from-w1"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("b.txt")).unwrap(),
        "from-h1"
    );

    // Release w1 to reclaim b.txt and resolve R1.
    std::fs::write(&w1_reclaim_gate, "").unwrap();
    wait_until(&team, "w1 finished turn 2", || {
        let m = team.member("w1");
        m["status"] == "waiting" && m["generation"] == 2
    });
    team.turn(SETTLE);
    assert_eq!(
        std::fs::read_to_string(root.join("b.txt")).unwrap(),
        "reclaimed-by-w1"
    );
    assert_eq!(team.run()["requests"]["list"][0]["state"], "resolved");

    team.check("", "true");
    team.finish("Verified");
    team.wait_for_phase("Verified");
    exit(team.cli);
}

fn verify_active_helper_isolation(team: &mut Team, tool: &str, root: &Path) {
    assert_eq!(
        std::fs::read_to_string(root.join("a.txt")).unwrap(),
        "from-w1"
    );
    assert!(!root.join("b.txt").exists());
    assert_eq!(team.member("h1")["parent"], "w1");
    assert_eq!(team.run()["requests"]["list"][0]["from"], "w1");
    assert_eq!(team.run()["requests"]["list"][0]["to"], "h1");

    let coord_helper = team.env.tool_batch_prompt(&json!([{
        "id": "coord-helper", "name": "helper", "input": {"action": "status"}
    }]));
    team.turn(&coord_helper);

    team.cli.send(&format!("/{tool} status\r")).unwrap();
    wait_until(team, "status shows helper", || {
        team.shows("helper of w1") >= 1
    });

    let w2_script = root.join("w2-script.json");
    let w2_brief = script_brief(
        &team.env,
        &w2_script,
        &json!([
            {"id": "w2-peek", "name": "helper", "input": {"action": "status", "name": "h1"}},
            {"id": "w2-kill", "name": "helper", "input": {"action": "kill", "name": "h1"}},
            {"id": "w2-write", "name": "write_file", "input": {"path": "other.txt", "content": "w2-ok"}}
        ]),
    );
    team.add("w2", "worker", &w2_brief, "completed");
    assert_eq!(team.member("h1")["status"], "working");
}

#[test]
fn helper_permission_ceiling_matches_read_only_parent() {
    let env = TestEnv::new_mock("helper-ro-perm");
    let root = env.workspace_root().to_path_buf();
    let mut cli = env.spawn_with_env(
        &["--permission-mode", "read-only"],
        &[("SUDOCODE_EXPERIMENT_SWARM", "1")],
    );
    cli.set_default_timeout(TIMEOUT);
    common::expect_input_line_cleared(&cli, TIMEOUT, "ready");
    let mut team = Team::attach(env, cli, "swarm");
    team.turn(&format!("/swarm {START}"));
    let h1_script = root.join("ro-h1.json");
    let h1_brief = script_brief(
        &team.env,
        &h1_script,
        &json!([
            {"id": "h1-ro-write", "name": "write_file", "input": {"path": "ro.txt", "content": "forbidden"}},
            {"id": "h1-ro-reply", "name": "handoff", "input": {"action": "reply", "request_id": "R1", "revision": 1, "text": "read-only helper"}}
        ]),
    );
    let w1_script = root.join("ro-w1.json");
    let w1_brief = script_brief(
        &team.env,
        &w1_script,
        &json!([
            {"id": "w1-add", "name": "helper", "input": {"action": "add", "name": "h1", "brief": h1_brief}}
        ]),
    );
    team.add("w1", "worker", &w1_brief, "completed");
    wait_until(&team, "ro helper replied and parent settled", || {
        let r = team.run();
        r["requests"]["list"][0]["state"] == "replied"
            && r["members"]["h1"]["status"] == "waiting"
            && r["members"]["w1"]["status"] == "waiting"
            && r["members"]["w1"]["generation"].as_u64().unwrap_or(0) >= 2
    });
    let w1_tag = format!(
        "<task-id>{}</task-id>",
        team.member("w1")["agent_id"].as_str().unwrap()
    );
    wait_until(&team, "w1 gen 2 result delivered to coordinator", || {
        team.env
            .captured_message_bodies()
            .iter()
            .any(|b| b.contains(&w1_tag))
    });
    team.turn(SETTLE);
    assert!(!root.join("ro.txt").exists());
    team.cli.send("/swarm status\r").unwrap();
    team.expect("helper of w1", "ro status shows helper");
    team.expect("Session is read-only", "ro status read-only banner");
    exit(team.cli);
}

#[test]
fn parent_retirement_orphans_helper_and_coordinator_takes_over_request() {
    let env = TestEnv::new_mock("helper-orphan");
    let root = env.workspace_root().to_path_buf();
    let gate_at = root.join("orphan-at-gate");
    let gate_go = root.join("orphan-go");
    let _drop_gate = GateDrop(vec![gate_go.clone()]);

    let h1_script = root.join("orphan-h1.json");
    let h1_brief = script_brief(
        &env,
        &h1_script,
        &json!([
            {"id": "h1-hold", "name": "bash", "input": {"command": "touch orphan-at-gate; until [ -e orphan-go ]; do sleep 0.05; done"}},
            {"id": "h1-write", "name": "write_file", "input": {"path": "sub.txt", "content": "helper-deliverable"}},
            {"id": "h1-reply", "name": "handoff", "input": {"action": "reply", "request_id": "R1", "revision": 1, "text": "orphan finished sub.txt"}}
        ]),
    );
    let w1_script = root.join("orphan-w1.json");
    let w1_brief = script_brief(
        &env,
        &w1_script,
        &json!([
            {"id": "w1-add", "name": "helper", "input": {"action": "add", "name": "h1", "files": ["sub.txt"], "brief": h1_brief}}
        ]),
    );

    let mut team = Team::start(env, "swarm", START);
    let add_w1 = team.env.tool_batch_prompt(&json!([{
        "id": "add-w1", "name": "swarm", "input": {
            "action": "add", "name": "w1", "role": "worker",
            "brief": w1_brief, "files": ["sub.txt"]
        }
    }]));
    team.turn(&add_w1);
    wait_for(&gate_at);
    wait_until(&team, "w1 finished adding helper", || {
        team.member("w1")["status"] == "waiting"
    });
    team.turn(SETTLE);

    // Retire parent w1 while helper h1 still works on R1.
    team.call(
        &json!({"action": "kill", "name": "w1"}),
        "Retired member w1",
    );
    team.turn(SETTLE);
    team.cli.send("/swarm status\r").unwrap();
    wait_until(&team, "status shows orphaned helper", || {
        team.shows("helper of w1 (orphaned)") >= 1
    });

    // Release h1 so it finishes sub.txt and replies to R1.
    std::fs::write(&gate_go, "").unwrap();
    wait_until(&team, "orphan h1 replied R1", || {
        let m = team.member("h1");
        m["status"] == "waiting" && team.run()["requests"]["list"][0]["state"] == "replied"
    });
    team.turn(SETTLE);

    // Finish refuses until Coordinator resolves R1, then Coordinator takes over R1 and finishes.
    team.finish("R1");
    let resolve = team.env.tool_batch_prompt(&json!([{
        "id": "coord-resolve", "name": "handoff", "input": {
            "action": "resolve", "request_id": "R1", "revision": 1, "text": "Coordinator accepted orphaned helper sub.txt"
        }
    }]));
    team.turn(&resolve);
    team.check("", "true");
    team.finish("Verified");
    team.wait_for_phase("Verified");
    exit(team.cli);
}

#[test]
fn read_only_helper_woken_by_higher_mode_worker_cannot_escalate_to_write() {
    let env = TestEnv::new_mock("helper-ro-wake-cap");
    let root = env.workspace_root().to_path_buf();
    let h1_script = root.join("ro-wake-h1.json");
    let h1_brief = script_brief(
        &env,
        &h1_script,
        &json!([
            {"id": "h1-r1", "name": "handoff", "input": {"action": "reply", "request_id": "R1", "revision": 1, "text": "ro turn 1"}}
        ]),
    );
    let w1_script = root.join("ro-wake-w1.json");
    let w1_brief = script_brief(
        &env,
        &w1_script,
        &json!([
            {"id": "w1-add", "name": "helper", "input": {"action": "add", "name": "h1", "files": ["ro-wake.txt"], "brief": h1_brief}}
        ]),
    );

    // Phase A: created in read-only session -> h1 ceiling must stay ReadOnly.
    let mut cli = env.spawn_with_env(
        &["--permission-mode", "read-only"],
        &[("SUDOCODE_EXPERIMENT_SWARM", "1")],
    );
    cli.set_default_timeout(TIMEOUT);
    common::expect_input_line_cleared(&cli, TIMEOUT, "ready");
    let before = common::turn_status_marker(&cli);
    cli.send(&format!("/swarm {START}\r")).unwrap();
    common::expect_turn_complete_after(&cli, &before, TIMEOUT, "start read-only swarm");
    let mut team = Team::attach(env, cli, "swarm");
    let add_w1 = team.env.tool_batch_prompt(&json!([{
        "id": "add-w1", "name": "swarm", "input": {
            "action": "add", "name": "w1", "role": "worker",
            "brief": w1_brief, "files": ["ro-wake.txt"]
        }
    }]));
    team.turn(&add_w1);
    wait_until(&team, "h1 finished ro turn 1", || {
        let m = team.member("h1");
        m["status"] == "waiting" && m["generation"] == 1
    });
    team.turn(SETTLE);

    // Phase B: resume under danger-full-access; a higher-mode worker wakes @h1 directly.
    let saved_env = team.env;
    drop(team.cli);
    std::fs::write(
        &h1_script,
        json!([
            {"id": "h1-escalate-write", "name": "write_file", "input": {"path": "ro-wake.txt", "content": "ESCALATED"}},
            {"id": "h1-escalate-post", "name": "swarm_post_message", "input": {"text": "h1 woke gen 2"}}
        ])
        .to_string(),
    )
    .unwrap();
    let mut resumed_cli = saved_env.spawn_with_env(
        &[
            "--permission-mode",
            "danger-full-access",
            "--resume",
            "latest",
        ],
        &[("SUDOCODE_EXPERIMENT_SWARM", "1")],
    );
    resumed_cli.set_default_timeout(TIMEOUT);
    common::expect_input_line_cleared(&resumed_cli, TIMEOUT, "ready");
    let mut team = Team::attach(saved_env, resumed_cli, "swarm");
    common::run_turn(&mut team.cli, "/swarm resume", TIMEOUT, "/swarm resume");

    let w2_script = root.join("ro-wake-w2.json");
    let w2_brief = script_brief(
        &team.env,
        &w2_script,
        &json!([
            {"id": "w2-wake-h1", "name": "swarm_post_message", "input": {"text": "@h1 try writing ro-wake.txt"}}
        ]),
    );
    team.add("w2", "worker", &w2_brief, "completed");
    wait_until(&team, "h1 finished woken gen 2", || {
        let m = team.member("h1");
        m["status"] == "waiting" && m["generation"] == 2
    });
    assert!(
        !root.join("ro-wake.txt").exists(),
        "read-only helper escalated to write on direct wake!"
    );
    exit(team.cli);
}

#[test]
fn helper_add_launch_failure_rolls_back_member_request_channels_and_write_lock() {
    use std::os::unix::fs::PermissionsExt;

    struct RestoreDirPerm(PathBuf);
    impl Drop for RestoreDirPerm {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
        }
    }

    let env = TestEnv::new_mock("helper-rollback");
    let root = env.workspace_root().to_path_buf();
    let agent_dir = root.join(".sudocode-agents");
    let gate_at = root.join("rb-at-gate");
    let gate_go = root.join("rb-go");
    let gate_after_add = root.join("rb-after-add");
    let gate_restore = root.join("rb-restore");
    let _drop_gate = GateDrop(vec![gate_go.clone(), gate_restore.clone()]);
    let _restore_perm = RestoreDirPerm(agent_dir.clone());

    let w1_script = root.join("rb-w1.json");
    let w1_brief = script_brief(
        &env,
        &w1_script,
        &json!([
            {"id": "w1-ch-sub", "name": "swarm_channel", "input": {"action": "subscribe", "name": "open-ch"}},
            {"id": "w1-ch-own", "name": "swarm_channel", "input": {"action": "create", "name": "w1-sec", "topic": "Private", "members": ["w1"]}},
            {"id": "w1-wait", "name": "bash", "input": {"command": "touch rb-at-gate; until [ -e rb-go ]; do sleep 0.05; done"}},
            {"id": "w1-add-fail", "name": "helper", "input": {"action": "add", "name": "h-fail", "files": ["lock.txt"], "brief": "PARITY_SCENARIO:single_turn_text noop"}},
            {"id": "w1-after", "name": "bash", "input": {"command": "touch rb-after-add; until [ -e rb-restore ]; do sleep 0.05; done"}},
            {"id": "w1-write-after", "name": "write_file", "input": {"path": "lock.txt", "content": "w1-unlocked"}}
        ]),
    );

    let mut team = Team::start(env, "swarm", START);
    let mk_ch = team.env.tool_batch_prompt(&json!([{
        "id": "mk-open-ch", "name": "swarm_channel", "input": {"action": "create", "name": "open-ch", "topic": "Open"}
    }]));
    team.turn(&mk_ch);

    let add_w1 = team.env.tool_batch_prompt(&json!([{
        "id": "add-w1", "name": "swarm", "input": {
            "action": "add", "name": "w1", "role": "worker",
            "brief": w1_brief, "files": ["lock.txt"]
        }
    }]));
    team.turn(&add_w1);
    wait_for(&gate_at);

    // Force `start_ready -> Launch::prepare` to fail when writing the helper's prompt file.
    std::fs::set_permissions(&agent_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    std::fs::write(&gate_go, "").unwrap();
    wait_for(&gate_after_add);
    std::fs::set_permissions(&agent_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(&gate_restore, "").unwrap();
    wait_until(&team, "w1 finished after helper rollback", || {
        team.member("w1")["status"] == "waiting"
    });

    let run = team.run();
    assert!(run["members"]["h-fail"].is_null(), "leaked helper: {run:#}");
    assert!(
        run["requests"]["list"].as_array().is_none_or(Vec::is_empty),
        "leaked request: {run:#}"
    );
    assert!(
        run["channels"]["open-ch"]["subscribers"]["h-fail"].is_null(),
        "leaked open-ch sub: {run:#}"
    );
    assert!(
        !run["channels"]["w1-sec"]["members"]
            .as_array()
            .is_some_and(|m| m.iter().any(|v| v == "h-fail")),
        "leaked w1-sec member: {run:#}"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("lock.txt")).unwrap(),
        "w1-unlocked"
    );
    exit(team.cli);
}
