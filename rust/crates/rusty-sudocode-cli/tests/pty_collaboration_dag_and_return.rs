//! Exercise `/teamwork` dependency DAG (`depends_on`), scoped return (`action="return"`),
//! preserved unit reviewer evidence, and `verifier` `environment_blocked` protection.
#[path = "support/acp_pty.rs"]
mod acp_pty;
mod common;

use common::TestEnv;
use pty_expect::PtySession;
use serde_json::json;
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(20);
const APPROVE: &str = "PARITY_SCENARIO:single_turn_text REVIEW_VERDICT_APPROVED";

fn spawn(env: &TestEnv, mode: &str, args: &[&str]) -> PtySession {
    let mut all = vec!["--permission-mode", mode];
    all.extend(args);
    let mut cli = env.spawn_with_env(
        &all,
        &[
            ("SUDOCODE_EXPERIMENT_TEAMWORK", "1"),
            ("SUDOCODE_EXPERIMENT_SWARM", "1"),
        ],
    );
    cli.set_default_timeout(TIMEOUT);
    common::expect_input_line_cleared(&cli, TIMEOUT, "ready");
    cli
}

fn start(env: &TestEnv) -> PtySession {
    let mut cli = spawn(env, "danger-full-access", &[]);
    let before = common::turn_status_marker(&cli);
    cli.send("/teamwork [skip-interview] PARITY_SCENARIO:single_turn_text start\r")
        .unwrap();
    common::expect_turn_complete_after(&cli, &before, TIMEOUT, "start teamwork");
    cli
}

fn call(env: &TestEnv, cli: &mut PtySession, id: &str, input: &serde_json::Value, expected: &str) {
    let task = env.tool_batch_prompt(&json!([{"id": id, "name": "teamwork", "input": input}]));
    cli.send(&format!("{task}\r")).unwrap();
    if let Err(error) = cli.expect(expected) {
        panic!("{id}: {error:?} {}", cli.render(common::screen_contents));
    }
}

#[test]
fn dag_depends_on_auto_runs_and_scoped_return_preserves_unit_review() {
    let env = TestEnv::new_mock("teamwork-dag-return");
    std::fs::create_dir_all(env.workspace_root().join("src")).unwrap();
    std::fs::create_dir_all(env.workspace_root().join("docs")).unwrap();
    let mut cli = start(&env);

    // Worker 1 writes src/a.rs; Worker 2 depends on worker-code and writes docs/a.md.
    let write_code = env.tool_batch_prompt(&json!([
        {"id": "wc", "name": "write_file", "input": {"path": "src/a.rs", "content": "pub fn ok() {}\n"}}
    ]));
    let write_doc = env.tool_batch_prompt(&json!([
        {"id": "wd", "name": "write_file", "input": {"path": "docs/a.md", "content": "initial doc\n"}}
    ]));
    call(
        &env,
        &mut cli,
        "add-code",
        &json!({"action": "add", "name": "worker-code", "role": "worker", "files": ["src/a.rs"], "brief": write_code}),
        "Sub-agent worker worker-code: completed",
    );
    call(
        &env,
        &mut cli,
        "add-doc",
        &json!({"action": "add", "name": "worker-doc", "role": "worker", "files": ["docs/a.md"], "depends_on": ["worker-code"], "brief": write_doc}),
        "Sub-agent worker worker-doc: completed",
    );
    assert!(env.workspace_root().join("src/a.rs").exists());
    assert!(env.workspace_root().join("docs/a.md").exists());

    // Unit reviewer approves src/a.rs.
    call(
        &env,
        &mut cli,
        "rev-code",
        &json!({"action": "add", "name": "reviewer-code", "role": "reviewer", "files": ["src/a.rs"], "brief": APPROVE}),
        "Sub-agent reviewer reviewer-code: completed",
    );

    // Targeted return on worker-doc with scope ["docs/a.md"].
    // Out-of-scope write to src/a.rs is refused; in-scope edit succeeds.
    let rework = env.tool_batch_prompt(&json!([
        {"id": "bad-scope", "name": "write_file", "input": {"path": "src/a.rs", "content": "pub fn broken() {}\n"}},
        {"id": "look", "name": "read_file", "input": {"path": "docs/a.md"}},
        {"id": "ok-scope", "name": "write_file", "input": {"path": "docs/a.md", "content": "updated doc\n"}}
    ]));
    call(
        &env,
        &mut cli,
        "ret-doc",
        &json!({
            "action": "return",
            "name": "worker-doc",
            "reason": rework,
            "scope": ["docs/a.md"]
        }),
        "Sub-agent return worker worker-doc: completed",
    );
    assert_eq!(
        std::fs::read_to_string(env.workspace_root().join("src/a.rs")).unwrap(),
        "pub fn ok() {}\n",
        "out-of-scope write must be refused"
    );
    assert_eq!(
        std::fs::read_to_string(env.workspace_root().join("docs/a.md")).unwrap(),
        "updated doc\n",
        "in-scope write must succeed"
    );
    let ledger =
        std::fs::read_to_string(env.config_home().join("cache/run-stats/events.jsonl")).unwrap();
    assert!(
        ledger
            .lines()
            .any(|row| row.contains("write_file") && row.contains("policy_denied")),
        "{ledger}"
    );
    // The review of src/a.rs still holds, because only docs/a.md was returned.
    let reviewer = &members(&env)["reviewer-code"];
    assert!(reviewer["evidence"].is_string(), "{reviewer}");
    call(
        &env,
        &mut cli,
        "rev-doc",
        &json!({"action": "add", "name": "reviewer-doc", "role": "reviewer", "files": ["docs/a.md"], "brief": APPROVE}),
        "Sub-agent reviewer reviewer-doc: completed",
    );

    // Final assembly verifier passes and finish succeeds.
    let verify = env.tool_batch_prompt(&json!([
        {"id": "v1", "name": "bash", "input": {"command": "test -f src/a.rs && test -f docs/a.md"}}
    ]));
    call(
        &env,
        &mut cli,
        "ver",
        &json!({"action": "add", "name": "verifier-all", "role": "verifier", "brief": verify}),
        "Sub-agent verifier verifier-all: completed",
    );
    let review = json!({"role": "reviewer", "brief": APPROVE});
    add(&env, &mut cli, "reviewer-all", review);
    call(
        &env,
        &mut cli,
        "fin",
        &json!({"action": "finish"}),
        "/teamwork Verified",
    );
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
}

#[test]
fn verifier_environment_failure_blocks_returning_work_to_worker() {
    let env = TestEnv::new_mock("teamwork-env-blocked");
    let mut cli = start(&env);
    let write_code = env.tool_batch_prompt(&json!([
        {"id": "wc", "name": "write_file", "input": {"path": "app.rs", "content": "fn main() {}\n"}}
    ]));
    call(
        &env,
        &mut cli,
        "add-w",
        &json!({"action": "add", "name": "writer", "role": "worker", "files": ["app.rs"], "brief": write_code}),
        "Sub-agent worker writer: completed",
    );
    let env_fail_check = env.tool_batch_prompt(&json!([
        {"id": "envchk", "name": "bash", "input": {"command": "scode_missing_verifier_bin_88888"}}
    ]));
    call(
        &env,
        &mut cli,
        "ver-env",
        &json!({"action": "add", "name": "check", "role": "verifier", "brief": env_fail_check}),
        "Sub-agent verifier check: completed",
    );
    cli.send("/teamwork status\r").unwrap();
    cli.expect("environment_blocked").unwrap();
    call(
        &env,
        &mut cli,
        "bad-ret",
        &json!({"action": "return", "name": "writer", "reason": "try rewrite", "scope": ["app.rs"]}),
        "Resolve the environment_blocked check",
    );
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
}

/// Send a request and wait for its turn to end, without requiring other text.
fn request(env: &TestEnv, cli: &mut PtySession, id: &str, input: &serde_json::Value) {
    request_with(env, cli, "teamwork", id, input);
}

fn request_with(
    env: &TestEnv,
    cli: &mut PtySession,
    tool: &str,
    id: &str,
    input: &serde_json::Value,
) {
    let before = common::turn_status_marker(cli);
    let task = env.tool_batch_prompt(&json!([{"id": id, "name": tool, "input": input}]));
    cli.send(&format!("{task}\r")).unwrap();
    common::expect_turn_complete_after(cli, &before, TIMEOUT, id);
}

fn batch(env: &TestEnv, name: &str, input: &serde_json::Value) -> String {
    env.tool_batch_prompt(&json!([{"id": "step", "name": name, "input": input}]))
}

fn shell(env: &TestEnv, command: &str) -> String {
    batch(env, "bash", &json!({"command": command}))
}

fn write(env: &TestEnv, path: &str) -> String {
    batch(
        env,
        "write_file",
        &json!({"path": path, "content": "done\n"}),
    )
}

/// Supply the command that a check could not run.
fn probe(env: &TestEnv) {
    let probe = env.workspace_root().join("probe");
    std::fs::write(&probe, "#!/bin/sh\nexit 0\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

/// The run as the engine saved it.
fn members(env: &TestEnv) -> serde_json::Value {
    fn find(dir: &std::path::Path) -> Option<std::path::PathBuf> {
        std::fs::read_dir(dir).ok()?.flatten().find_map(|entry| {
            let path = entry.path();
            if path.is_dir() {
                find(&path)
            } else {
                path.to_string_lossy()
                    .ends_with("tasks.json")
                    .then_some(path)
            }
        })
    }
    [env.workspace_root(), env.config_home()]
        .into_iter()
        .find_map(find)
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .unwrap_or_default()["collaboration"]["members"]
        .clone()
}

fn wait_status(env: &TestEnv, cli: &PtySession, name: &str, status: &str) {
    let deadline = std::time::Instant::now() + TIMEOUT;
    while members(env)[name]["status"] != status {
        assert!(
            std::time::Instant::now() < deadline,
            "{name} never became {status}: {:#}\n{}",
            members(env),
            cli.render(common::screen_contents)
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn exit(mut cli: PtySession) {
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
}

#[test]
fn members_queue_behind_dependencies_and_file_conflicts_then_start() {
    let env = TestEnv::new_mock("teamwork-queue");
    let mut cli = start(&env);
    let slow = shell(
        &env,
        "while [ ! -f go ]; do sleep 0.1; done; echo up > up.txt",
    );
    request(
        &env,
        &mut cli,
        "up",
        &json!({"action":"add","name":"up","files":["up.txt"],"brief":slow}),
    );
    wait_status(&env, &cli, "up", "working");
    // One waits for its dependency, one for a file and one for all work to end.
    request(
        &env,
        &mut cli,
        "down",
        &json!({"action":"add","name":"down","files":["down.txt"],"depends_on":["up"],"brief":write(&env, "down.txt")}),
    );
    request(
        &env,
        &mut cli,
        "same",
        &json!({"action":"add","name":"same","files":["up.txt"],"brief":write(&env, "up.txt")}),
    );
    request(
        &env,
        &mut cli,
        "check",
        &json!({"action":"add","name":"check","role":"verifier","brief":shell(&env, "test -f down.txt")}),
    );
    for name in ["down", "same", "check"] {
        assert_eq!(members(&env)[name]["status"], "queued", "{name}");
    }
    call(
        &env,
        &mut cli,
        "finish-early",
        &json!({"action":"finish"}),
        "Unverified work|Cannot check \"up.txt\"",
    );
    call(
        &env,
        &mut cli,
        "loop",
        &json!({"action":"add","name":"loop","depends_on":["loop"],"brief":"x"}),
        "Unknown dependency: loop",
    );

    std::fs::write(env.workspace_root().join("go"), "").unwrap();
    wait_status(&env, &cli, "check", "delivered");
    let members = members(&env);
    assert_eq!(members["down"]["status"], "waiting");
    assert_eq!(members["same"]["status"], "waiting");
    assert!(members["check"]["evidence"].is_string(), "{members:#}");
    exit(cli);
}

#[test]
fn retiring_a_member_blocks_or_releases_its_dependents() {
    let env = TestEnv::new_mock("teamwork-killed-upstream");
    let mut cli = start(&env);
    let hang = shell(&env, "sleep 60");
    for (name, required) in [("must", true), ("may", false)] {
        request(
            &env,
            &mut cli,
            name,
            &json!({"action":"add","name":name,"files":[format!("{name}.txt")],"required":required,"brief":hang}),
        );
    }
    request(
        &env,
        &mut cli,
        "stuck",
        &json!({"action":"add","name":"stuck","depends_on":["must"],"brief":write(&env, "stuck.txt")}),
    );
    request(
        &env,
        &mut cli,
        "later",
        &json!({"action":"add","name":"later","depends_on":["stuck"],"brief":write(&env, "later.txt")}),
    );
    request(
        &env,
        &mut cli,
        "free",
        &json!({"action":"add","name":"free","depends_on":["may"],"brief":write(&env, "free.txt")}),
    );

    request(
        &env,
        &mut cli,
        "kill-may",
        &json!({"action":"kill","name":"may"}),
    );
    wait_status(&env, &cli, "free", "waiting");
    request(
        &env,
        &mut cli,
        "kill-must",
        &json!({"action":"kill","name":"must"}),
    );
    wait_status(&env, &cli, "stuck", "blocked");
    wait_status(&env, &cli, "later", "blocked");
    cli.send("/teamwork status\r").unwrap();
    cli.expect(r"blocked\s+by\s+must\s+\(killed\)").unwrap();
    assert!(!env.workspace_root().join("stuck.txt").exists());
    exit(cli);
}

#[test]
fn a_repaired_environment_releases_blocked_dependents() {
    let env = TestEnv::new_mock("teamwork-env-repaired");
    let mut cli = start(&env);
    request(
        &env,
        &mut cli,
        "code",
        &json!({"action":"add","name":"code","files":["a.txt"],"brief":write(&env, "a.txt")}),
    );
    wait_status(&env, &cli, "code", "waiting");
    let check =
        json!({"action":"add","name":"check","role":"verifier","brief":shell(&env, "./probe")});
    request(&env, &mut cli, "check", &check);
    wait_status(&env, &cli, "check", "environment_blocked");
    request(
        &env,
        &mut cli,
        "next",
        &json!({"action":"add","name":"next","depends_on":["check"],"brief":write(&env, "next.txt")}),
    );
    wait_status(&env, &cli, "next", "blocked");

    probe(&env);
    request(&env, &mut cli, "recheck", &check);
    wait_status(&env, &cli, "next", "waiting");
    // The mock repeats its last call in each turn that a result starts. After
    // the work of `next`, that call repeats the check.
    assert!(members(&env)["check"]["checkpoint"].is_string());
    exit(cli);
}

#[test]
fn queued_members_survive_a_restart_and_use_the_current_permissions() {
    let env = TestEnv::new_mock("teamwork-queue-restart");
    let mut cli = start(&env);
    let slow = shell(&env, "sleep 60");
    request(
        &env,
        &mut cli,
        "up",
        &json!({"action":"add","name":"up","files":["up.txt"],"required":false,"brief":slow}),
    );
    request(
        &env,
        &mut cli,
        "down",
        &json!({"action":"add","name":"down","depends_on":["up"],"brief":write(&env, "down.txt")}),
    );
    wait_status(&env, &cli, "down", "queued");
    exit(cli);
    // Closing stops the running member. The one behind it never had its turn.
    assert_eq!(members(&env)["down"]["status"], "queued");

    // The next session may only read, so the member it starts may too.
    let mut resumed = spawn(&env, "read-only", &["--resume"]);
    let before = common::turn_status_marker(&resumed);
    resumed.send("/teamwork resume\r").unwrap();
    common::expect_turn_complete_after(&resumed, &before, TIMEOUT, "resume");
    wait_status(&env, &resumed, "down", "waiting");
    assert!(!env.workspace_root().join("down.txt").exists());
    exit(resumed);
}

#[test]
fn a_swarm_check_can_run_again_after_its_environment_is_repaired() {
    let env = TestEnv::new_mock("swarm-env-repaired");
    let mut cli = spawn(&env, "danger-full-access", &[]);
    let before = common::turn_status_marker(&cli);
    cli.send("/swarm PARITY_SCENARIO:single_turn_text start\r")
        .unwrap();
    common::expect_turn_complete_after(&cli, &before, TIMEOUT, "start swarm");
    let check =
        json!({"action":"add","name":"check","role":"verifier","brief":shell(&env, "./probe")});
    request_with(&env, &mut cli, "swarm", "check", &check);
    wait_status(&env, &cli, "check", "environment_blocked");
    probe(&env);
    request_with(&env, &mut cli, "swarm", "recheck", &check);
    wait_status(&env, &cli, "check", "delivered");
    assert!(members(&env)["check"]["evidence"].is_string());
    exit(cli);
}

#[test]
fn failed_check_launch_rolls_back_for_same_brief_retry() {
    let env = TestEnv::new_mock("teamwork-failed-launch-rollback");
    let mut cli = start(&env);

    // Worker declares out.txt, but finishes without creating it yet.
    add(
        &env,
        &mut cli,
        "writer",
        json!({
            "files": ["out.txt"],
            "brief": "PARITY_SCENARIO:single_turn_text skipped creating out.txt"
        }),
    );

    let rev = json!({"action": "add", "name": "rev", "role": "reviewer", "brief": APPROVE});
    let ver = json!({
        "action": "add",
        "name": "ver",
        "role": "verifier",
        "brief": shell(&env, "test -f out.txt")
    });
    call(&env, &mut cli, "rev-missing", &rev, "Cannot check");
    call(&env, &mut cli, "ver-missing", &ver, "Cannot check");

    let current = members(&env);
    assert!(
        current["rev"].is_null(),
        "unstarted reviewer must be withdrawn: {current:#}"
    );
    assert!(
        current["ver"].is_null(),
        "unstarted verifier must be withdrawn: {current:#}"
    );

    // Have the worker create out.txt, then retry the exact same reviewer and verifier definitions.
    call(
        &env,
        &mut cli,
        "fix-out",
        &json!({
            "action": "return",
            "name": "writer",
            "reason": write(&env, "out.txt"),
            "scope": ["out.txt"]
        }),
        "Sub-agent return worker writer: completed",
    );
    call(
        &env,
        &mut cli,
        "rev-ok",
        &rev,
        "Sub-agent reviewer rev: completed",
    );
    call(
        &env,
        &mut cli,
        "ver-ok",
        &ver,
        "Sub-agent verifier ver: completed",
    );
    call(
        &env,
        &mut cli,
        "finish",
        &json!({"action": "finish"}),
        "/teamwork Verified",
    );
    exit(cli);
}

#[test]
fn findings_outweigh_an_earlier_approval_of_the_same_files() {
    let env = TestEnv::new_mock("teamwork-review-veto");
    let mut cli = start(&env);
    let reject = "PARITY_SCENARIO:single_turn_text Finding in a.txt";
    for (name, input) in [
        ("a", json!({"files":["a.txt"],"brief":write(&env, "a.txt")})),
        (
            "ok",
            json!({"role":"reviewer","files":["a.txt"],"brief":APPROVE}),
        ),
        ("veto", json!({"role":"reviewer","brief":reject})),
        ("d", json!({"files":["d.txt"],"brief":write(&env, "d.txt")})),
        (
            "ok-d",
            json!({"role":"reviewer","files":["d.txt"],"brief":APPROVE}),
        ),
        (
            "check",
            json!({"role":"verifier","brief":shell(&env, "test -f a.txt")}),
        ),
    ] {
        let mut input = input;
        input["action"] = json!("add");
        input["name"] = json!(name);
        request(&env, &mut cli, name, &input);
        wait_status(&env, &cli, name, finished(&input));
    }
    for approval in ["ok", "ok-d"] {
        assert!(members(&env)[approval]["evidence"].is_string());
    }
    call(
        &env,
        &mut cli,
        "finish",
        &json!({"action":"finish"}),
        "Reviewer veto has open findings on",
    );
    exit(cli);
}

#[test]
fn a_returned_worker_holds_only_the_files_it_corrects() {
    let env = TestEnv::new_mock("teamwork-return-scope");
    let mut cli = start(&env);
    let both = env.tool_batch_prompt(&json!([
        {"id": "w1", "name": "write_file", "input": {"path": "a.txt", "content": "a\n"}},
        {"id": "w2", "name": "write_file", "input": {"path": "b.txt", "content": "b\n"}}
    ]));
    request(
        &env,
        &mut cli,
        "one",
        &json!({"action":"add","name":"one","files":["a.txt","b.txt"],"brief":both}),
    );
    wait_status(&env, &cli, "one", "waiting");
    let slow = shell(&env, "while [ ! -f go ]; do sleep 0.1; done");
    request(
        &env,
        &mut cli,
        "return",
        &json!({"action":"return","name":"one","reason":slow,"scope":["a.txt","new.txt"]}),
    );
    wait_status(&env, &cli, "one", "working");
    // b.txt is free again, but the new file in the scope is taken.
    request(
        &env,
        &mut cli,
        "free",
        &json!({"action":"add","name":"free","files":["b.txt"],"brief":write(&env, "b.txt")}),
    );
    wait_status(&env, &cli, "free", "waiting");
    request(
        &env,
        &mut cli,
        "taken",
        &json!({"action":"add","name":"taken","files":["new.txt"],"brief":write(&env, "new.txt")}),
    );
    wait_status(&env, &cli, "taken", "queued");
    std::fs::write(env.workspace_root().join("go"), "").unwrap();
    wait_status(&env, &cli, "taken", "waiting");
    exit(cli);
}

#[test]
fn a_real_failure_is_not_hidden_by_a_missing_command() {
    let env = TestEnv::new_mock("teamwork-real-failure");
    let mut cli = start(&env);
    request(
        &env,
        &mut cli,
        "code",
        &json!({"action":"add","name":"code","files":["a.txt"],"brief":write(&env, "a.txt")}),
    );
    wait_status(&env, &cli, "code", "waiting");
    let checks = env.tool_batch_prompt(&json!([
        {"id": "c1", "name": "bash", "input": {"command": "scode_missing_checker_42"}},
        {"id": "c2", "name": "bash", "input": {"command": "grep -q expected a.txt"}}
    ]));
    request(
        &env,
        &mut cli,
        "check",
        &json!({"action":"add","name":"check","role":"verifier","brief":checks}),
    );
    wait_status(&env, &cli, "check", "delivered");
    assert!(members(&env)["check"]["evidence"].is_null());
    exit(cli);
}

/// A client that records completions accepts a member only from an admitted turn.
#[test]
fn an_acp_client_with_durable_completions_can_start_a_queued_member() {
    let env = TestEnv::new_mock("teamwork-queue-acp");
    let mut host = acp_pty::Host::with_client_capabilities(
        &env,
        true,
        &[("SUDOCODE_EXPERIMENT_TEAMWORK", "1")],
        &json!({"_meta":{"sudocode":{
            "subagentEvents":{"version":1},"subagentCompletions":{"version":1}
        }}}),
    );
    let mut turn = 0;
    let mut prompt = |host: &mut acp_pty::Host, text: &str| {
        turn += 1;
        let response = host.request(
            "session/prompt",
            &json!({
                "sessionId": host.session,
                "prompt": [{"type": "text", "text": text}],
                "_meta": {"traceId": format!("queue-turn:{turn}")}
            }),
        );
        assert_eq!(response["stopReason"], "end_turn", "{response}");
    };
    let wait = |name: &str, status: &str| {
        let deadline = std::time::Instant::now() + TIMEOUT;
        while members(&env)[name]["status"] != status {
            assert!(
                std::time::Instant::now() < deadline,
                "{name} never became {status}: {:#}",
                members(&env)
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    prompt(
        &mut host,
        "/teamwork [skip-interview] PARITY_SCENARIO:single_turn_text start",
    );
    let slow = shell(&env, "while [ ! -f go ]; do sleep 0.1; done");
    let add = env.tool_batch_prompt(&json!([
        {"id": "up", "name": "teamwork", "input": {"action":"add","name":"up","brief":slow}},
        {"id": "down", "name": "teamwork", "input": {"action":"add","name":"down","depends_on":["up"],"brief":write(&env, "down.txt")}}
    ]));
    prompt(&mut host, &add);
    wait("down", "queued");
    std::fs::write(env.workspace_root().join("go"), "").unwrap();
    wait("up", "waiting");
    prompt(&mut host, "PARITY_SCENARIO:single_turn_text continue");
    wait("down", "waiting");
    assert!(env.workspace_root().join("down.txt").exists());
    host.close();
}

/// Add a member and wait for its result.
fn add(env: &TestEnv, cli: &mut PtySession, name: &str, mut input: serde_json::Value) {
    input["action"] = json!("add");
    input["name"] = json!(name);
    request(env, cli, name, &input);
    wait_status(env, cli, name, finished(&input));
}

/// The saved state of a member that reported. A worker can continue.
fn finished(input: &serde_json::Value) -> &'static str {
    if input["role"].is_null() {
        "waiting"
    } else {
        "delivered"
    }
}

#[test]
fn deleting_an_edited_file_still_needs_a_review() {
    let env = TestEnv::new_mock("teamwork-unreviewed-delete");
    std::fs::write(env.workspace_root().join("old.txt"), "keep\n").unwrap();
    let mut cli = start(&env);
    let remove = env.tool_batch_prompt(&json!([
        {"id": "w", "name": "write_file", "input": {"path": "old.txt", "content": "x\n"}},
        {"id": "d", "name": "bash", "input": {"command": "rm old.txt"}}
    ]));
    add(&env, &mut cli, "code", json!({ "brief": remove }));
    let pass = shell(&env, "true");
    add(
        &env,
        &mut cli,
        "check",
        json!({"role": "verifier", "brief": pass}),
    );
    assert!(members(&env)["check"]["evidence"].is_string());
    let finish = json!({"action": "finish"});
    call(
        &env,
        &mut cli,
        "early",
        &finish,
        "Missing or failed reviewer evidence",
    );
    add(
        &env,
        &mut cli,
        "review",
        json!({"role": "reviewer", "brief": APPROVE}),
    );
    call(&env, &mut cli, "finish", &finish, "Verified");
    exit(cli);
}

#[test]
fn a_revised_spec_voids_scoped_reviews_and_drops_members_that_never_started() {
    let env = TestEnv::new_mock("teamwork-revised-spec");
    let mut cli = start(&env);
    let code = write(&env, "a.txt");
    add(
        &env,
        &mut cli,
        "code",
        json!({"files": ["a.txt"], "brief": code}),
    );
    let review = json!({"role": "reviewer", "files": ["a.txt"], "brief": APPROVE});
    add(&env, &mut cli, "review", review);
    assert!(members(&env)["review"]["evidence"].is_string());
    let fail = shell(&env, "exit 1");
    request(
        &env,
        &mut cli,
        "bad",
        &json!({"action": "add", "name": "bad", "brief": fail}),
    );
    request(
        &env,
        &mut cli,
        "kill",
        &json!({"action": "kill", "name": "bad"}),
    );
    let late = write(&env, "late.txt");
    request(
        &env,
        &mut cli,
        "late",
        &json!({"action": "add", "name": "late", "depends_on": ["bad"], "brief": late}),
    );
    wait_status(&env, &cli, "late", "blocked");

    cli.send("/teamwork spec {\"how_to_verify\":\"`printf checked`\"}\r")
        .unwrap();
    cli.expect("spec 2").unwrap();
    let before = common::turn_status_marker(&cli);
    cli.send("/teamwork approve 2\r").unwrap();
    common::expect_turn_complete_after(&cli, &before, TIMEOUT, "approve the new spec");
    assert!(members(&env)["late"].is_null(), "{:#}", members(&env));
    assert!(members(&env)["review"]["evidence"].is_null());
    let pass = shell(&env, "true");
    add(
        &env,
        &mut cli,
        "check",
        json!({"role": "verifier", "brief": pass}),
    );
    call(
        &env,
        &mut cli,
        "finish",
        &json!({"action": "finish"}),
        "No valid review covers",
    );
    exit(cli);
}

#[test]
fn curdir_paths_normalize_and_parent_child_directories_conflict() {
    let env = TestEnv::new_mock("teamwork-curdir-overlap");
    std::fs::create_dir_all(env.workspace_root().join("dir")).unwrap();
    let mut cli = start(&env);

    // Bare "." is still rejected as empty workspace root.
    call(
        &env,
        &mut cli,
        "dot-root",
        &json!({"action": "add", "name": "invalid", "files": ["."], "brief": "x"}),
        "Expected up to 64 relative files paths",
    );

    // "./dir" normalizes to "dir" and blocks "./dir/file.txt" while active.
    let hold = shell(&env, "while [ ! -f go ]; do sleep 0.05; done");
    request(
        &env,
        &mut cli,
        "parent",
        &json!({
            "action": "add",
            "name": "parent",
            "files": ["./dir"],
            "required": false,
            "brief": hold
        }),
    );
    wait_status(&env, &cli, "parent", "working");
    assert_eq!(members(&env)["parent"]["files"], json!(["dir"]));

    request(
        &env,
        &mut cli,
        "child",
        &json!({
            "action": "add",
            "name": "child",
            "files": ["./dir/file.txt"],
            "brief": write(&env, "./dir/file.txt")
        }),
    );
    assert_eq!(
        members(&env)["child"]["status"],
        "queued",
        "child path under claimed directory must queue behind parent: {:#}",
        members(&env)
    );
    assert_eq!(members(&env)["child"]["files"], json!(["dir/file.txt"]));

    // Unscoped active worker trying to write inside "./dir/other.txt" is also denied while parent works.
    request(
        &env,
        &mut cli,
        "intruder",
        &json!({
            "action": "add",
            "name": "intruder",
            "required": false,
            "brief": write(&env, "dir/other.txt")
        }),
    );
    wait_status(&env, &cli, "intruder", "waiting");
    assert!(
        !env.workspace_root().join("dir/other.txt").exists(),
        "write inside active parent directory claim must be denied"
    );

    request(
        &env,
        &mut cli,
        "retire-parent",
        &json!({"action": "kill", "name": "parent"}),
    );
    std::fs::write(env.workspace_root().join("go"), "").unwrap();
    wait_status(&env, &cli, "child", "waiting");
    assert!(env.workspace_root().join("dir/file.txt").exists());
    exit(cli);
}
