//! Exercise named retries and independent review capacity through real child jobs.
mod common;
use common::TestEnv;
use pty_expect::PtySession;
use serde_json::json;
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(20);
const TEXT: &str = "PARITY_SCENARIO:single_turn_text report findings";
const APPROVE: &str = "PARITY_SCENARIO:single_turn_text REVIEW_VERDICT_APPROVED";

fn start(env: &TestEnv) -> PtySession {
    let mut cli = env.spawn_with_env(
        &["--permission-mode", "danger-full-access"],
        &[("SUDOCODE_EXPERIMENT_TEAMWORK", "1")],
    );
    cli.set_default_timeout(TIMEOUT);
    common::expect_input_line_cleared(&cli, TIMEOUT, "ready");
    let before = common::turn_status_marker(&cli);
    cli.send(&format!("/teamwork [skip-interview] {TEXT}\r"))
        .unwrap();
    common::expect_turn_complete_after(&cli, &before, TIMEOUT, "start teamwork");
    cli
}

fn call(env: &TestEnv, cli: &mut PtySession, id: &str, input: &serde_json::Value, expected: &str) {
    let task = env.tool_batch_prompt(&json!([{"id":id,"name":"teamwork","input":input}]));
    cli.send(&format!("{task}\r")).unwrap();
    if let Err(error) = cli.expect(expected) {
        panic!("{id}: {error:?} {}", cli.render(common::screen_contents));
    }
}

fn add(env: &TestEnv, cli: &mut PtySession, name: &str, role: &str, brief: &str, id: &str) {
    call(
        env,
        cli,
        id,
        &json!({"action":"add","name":name,"role":role,"brief":brief}),
        &format!("Sub-agent {role} {name}: completed"),
    );
}

fn check(env: &TestEnv) -> String {
    env.tool_batch_prompt(&json!([{"id":"smoke","name":"bash","input":{"command":"echo checked"}}]))
}

#[test]
fn retry_only_resolves_the_named_check() {
    let env = TestEnv::new_mock("teamwork-retry");
    let mut cli = start(&env);
    add(&env, &mut cli, "writer", "worker", TEXT, "work");
    add(&env, &mut cli, "review", "reviewer", TEXT, "issue");
    add(&env, &mut cli, "review", "reviewer", APPROVE, "fixed");
    for name in ["first", "second"] {
        add(&env, &mut cli, name, "verifier", TEXT, name);
    }
    let verify = check(&env);
    add(&env, &mut cli, "first", "verifier", &verify, "retry1");
    call(
        &env,
        &mut cli,
        "retire",
        &json!({"action":"kill","name":"second"}),
        "Verifier second needs no retiring",
    );
    call(
        &env,
        &mut cli,
        "blocked",
        &json!({"action":"finish"}),
        "reported no failure",
    );
    add(&env, &mut cli, "second", "verifier", &verify, "retry2");
    cli.send("/teamwork status\r").unwrap();
    cli.expect(r"first \(verifier\) prior attempt 1").unwrap();
    cli.expect(r"second \(verifier\) prior attempt 1").unwrap();
    call(
        &env,
        &mut cli,
        "finish",
        &json!({"action":"finish"}),
        "/teamwork Verified",
    );
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
}

#[cfg(unix)]
#[test]
fn removed_files_and_long_output_do_not_block_acceptance() {
    let env = TestEnv::new_mock("teamwork-evidence");
    let mut cli = start(&env);
    let work = env.tool_batch_prompt(&json!([
        {"id":"dir","name":"write_file","input":{"path":".","content":"x"}},
        {"id":"folder","name":"bash","input":{"command":"mkdir assets"}},
        {"id":"asset","name":"write_file","input":{"path":"assets","content":"x"}},
        {"id":"typo","name":"edit_file","input":{"path":"inventry.rs","old_string":"a","new_string":"b"}},
        {"id":"write","name":"write_file","input":{"path":"legacy.rs","content":"old"}},
        {"id":"refused","name":"write_file","input":{"path":"app/[...slug]/page.rs","content":"x"}},
        {"id":"nested","name":"write_file","input":{"path":"legacy.rs/part.rs","content":"x"}},
        {"id":"draft","name":"write_file","input":{"path":"temp_sensor.rs","content":"new"}},
        {"id":"move","name":"bash","input":{"command":"mv legacy.rs current.rs"}}
    ]));
    add(&env, &mut cli, "writer", "worker", &work, "work");
    assert!(env.workspace_root().join("current.rs").exists());
    assert!(!env.workspace_root().join("legacy.rs").exists());
    // Redirected drafts are tracked where they were written.
    cli.send("/teamwork status\r").unwrap();
    cli.expect(r"worker\) delivered[^\n]*legacy\.rs, \.drafts/temp_sensor\.rs")
        .unwrap_or_else(|e| panic!("{e:?} {}", cli.render(common::screen_contents)));
    add(&env, &mut cli, "review", "reviewer", APPROVE, "review");
    let verify = env
        .tool_batch_prompt(&json!([{"id":"long","name":"bash","input":{"command":"seq 1 20000"}}]));
    add(&env, &mut cli, "check", "verifier", &verify, "verify");
    call(
        &env,
        &mut cli,
        "finish",
        &json!({"action":"finish"}),
        "/teamwork Verified",
    );
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
}

#[test]
fn a_failed_edit_keeps_the_claim_of_a_parallel_success() {
    let env = TestEnv::new_mock("teamwork-parallel-edit");
    std::fs::write(env.workspace_root().join("shared.rs"), "alpha beta").unwrap();
    let mut cli = start(&env);
    let edit = |id: &str, old: &str| json!({"id":id,"name":"edit_file","input":{"path":"shared.rs","old_string":old,"new_string":"gamma"}});
    let work = env.tool_batch_prompt(&json!([edit("miss", "absent"), edit("hit", "beta")]));
    add(&env, &mut cli, "writer", "worker", &work, "work");
    assert_eq!(
        std::fs::read_to_string(env.workspace_root().join("shared.rs")).unwrap(),
        "alpha gamma"
    );
    cli.send("/teamwork status\r").unwrap();
    cli.expect(r"worker\) delivered[^\n]*shared\.rs").unwrap();
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
}

#[cfg(unix)]
#[test]
fn every_written_file_is_tracked_where_it_landed() {
    let env = TestEnv::new_mock("teamwork-landed");
    let mut cli = start(&env);
    cli.set_default_timeout(common::DEFAULT_TIMEOUT.max(Duration::from_secs(45)));
    // The draft takes the last claim, and is then redirected.
    let mut writes: Vec<_> = (0..62).map(|i| format!("part{i}.rs")).collect();
    writes.extend(["spaced.rs ".into(), "temp_last.rs".into()]);
    let work = env.tool_batch_prompt(&serde_json::Value::Array(
        writes
            .iter()
            .map(|path| json!({"id":path.trim().replace('.', "_"),"name":"write_file","input":{"path":path,"content":"x"}}))
            .collect(),
    ));
    // Each of the 64 writes is synced to disk, which takes longer on a busy machine.
    cli.set_default_timeout(TIMEOUT * 3);
    add(&env, &mut cli, "writer", "worker", &work, "work");
    cli.set_default_timeout(TIMEOUT);
    assert!(env.workspace_root().join(".drafts/temp_last.rs").exists());
    assert!(env.workspace_root().join("spaced.rs ").exists());
    add(&env, &mut cli, "review", "reviewer", APPROVE, "review");
    add(&env, &mut cli, "check", "verifier", &check(&env), "check");
    for (index, path) in ["spaced.rs ", ".drafts/temp_last.rs"].iter().enumerate() {
        let artifact = env.workspace_root().join(path);
        std::fs::write(&artifact, "changed").unwrap();
        call(
            &env,
            &mut cli,
            &format!("stale{index}"),
            &json!({"action":"finish"}),
            "review no longer holds",
        );
        std::fs::write(&artifact, "x").unwrap();
    }
    call(
        &env,
        &mut cli,
        "finish",
        &json!({"action":"finish"}),
        "/teamwork Verified",
    );
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
}

#[test]
fn edits_from_a_killed_worker_stay_under_review() {
    let env = TestEnv::new_mock("teamwork-killed");
    let mut cli = start(&env);
    let write = env.tool_batch_prompt(&json!([{
        "id":"write","name":"write_file","input":{"path":"src/kept.rs","content":"first"}
    }]));
    add(&env, &mut cli, "former", "worker", &write, "former");
    add(&env, &mut cli, "writer", "worker", TEXT, "writer");
    call(
        &env,
        &mut cli,
        "kill",
        &json!({"action":"kill","name":"former"}),
        "Retired member",
    );
    add(&env, &mut cli, "review", "reviewer", APPROVE, "review");
    add(&env, &mut cli, "check", "verifier", &check(&env), "check");
    let artifact = env.workspace_root().join("src/kept.rs");
    std::fs::write(&artifact, "changed").unwrap();
    call(
        &env,
        &mut cli,
        "stale",
        &json!({"action":"finish"}),
        "review no longer holds",
    );
    std::fs::write(&artifact, "first").unwrap();
    call(
        &env,
        &mut cli,
        "finish",
        &json!({"action":"finish"}),
        "/teamwork Verified",
    );
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
}

#[cfg(unix)]
#[test]
fn a_reused_call_id_does_not_hide_a_failed_check() {
    let env = TestEnv::new_mock("teamwork-call-id");
    let mut cli = start(&env);
    for (name, commands, expected) in [
        ("hidden", ["true", "exit 3"], "evidence missing or failed"),
        ("passing", ["true", "echo ok"], "evidence `true`, `echo ok`"),
    ] {
        let verify = env.tool_batch_prompt(&json!([
            {"id":"same","name":"bash","input":{"command":commands[0]}},
            {"id":"same","name":"bash","input":{"command":commands[1]}}
        ]));
        add(&env, &mut cli, name, "verifier", &verify, name);
        cli.send("/teamwork status\r").unwrap();
        cli.expect(&format!(r"{name} \(verifier\) delivered[^\n]*{expected}"))
            .unwrap_or_else(|e| panic!("{name}: {e:?} {}", cli.render(common::screen_contents)));
    }
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
}

#[test]
fn a_declared_file_must_exist_before_review() {
    let env = TestEnv::new_mock("teamwork-declared");
    let mut cli = start(&env);
    let failed_edit = env.tool_batch_prompt(&json!([{
        "id":"edit","name":"edit_file","input":{"path":"report.txt","old_string":"a","new_string":"b"}
    }]));
    call(
        &env,
        &mut cli,
        "work",
        &json!({"action":"add","name":"writer","files":["report.txt"],"brief":failed_edit}),
        "Sub-agent worker writer: completed",
    );
    call(
        &env,
        &mut cli,
        "review",
        &json!({"action":"add","name":"review","role":"reviewer","brief":APPROVE}),
        "Cannot check \"report.txt\"",
    );
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
}

#[test]
fn retry_cannot_change_role_or_files() {
    let env = TestEnv::new_mock("teamwork-retry-scope");
    let mut cli = start(&env);
    add(&env, &mut cli, "writer", "worker", TEXT, "writer");
    add(&env, &mut cli, "audit", "reviewer", TEXT, "audit");
    call(
        &env,
        &mut cli,
        "change-role",
        &json!({"action":"add","name":"audit","role":"verifier","brief":check(&env)}),
        "Member name already reserved",
    );
    call(
        &env,
        &mut cli,
        "change-files",
        &json!({"action":"add","name":"audit","role":"reviewer","brief":APPROVE,"files":["other.txt"]}),
        "A repeated check keeps its files",
    );
    let failing =
        env.tool_batch_prompt(&json!([{"id":"fails","name":"bash","input":{"command":"false"}}]));
    add(&env, &mut cli, "smoke", "verifier", &failing, "smoke");
    add(&env, &mut cli, "passed", "verifier", &check(&env), "passed");
    add(&env, &mut cli, "repair", "worker", TEXT, "repair");
    // The approval was for other work, and findings stay open after it.
    let verify = check(&env);
    add(
        &env,
        &mut cli,
        "passed",
        "verifier",
        &verify,
        "passed-again",
    );
    add(&env, &mut cli, "audit", "reviewer", APPROVE, "audit-again");
    let verify = check(&env);
    add(&env, &mut cli, "smoke", "verifier", &verify, "smoke-again");
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
}

#[test]
fn full_worker_roster_still_allows_review_and_verification() {
    let env = TestEnv::new_mock("teamwork-capacity");
    let mut cli = start(&env);
    for index in 1..=32 {
        let name = format!("writer{index}");
        add(&env, &mut cli, &name, "worker", TEXT, &name);
    }
    call(
        &env,
        &mut cli,
        "overflow",
        &json!({"action":"add","name":"overflow","role":"worker","brief":TEXT}),
        "worker capacity reached",
    );
    add(&env, &mut cli, "review", "reviewer", APPROVE, "review");
    add(&env, &mut cli, "check", "verifier", &check(&env), "verify");
    call(
        &env,
        &mut cli,
        "finish",
        &json!({"action":"finish"}),
        "/teamwork Verified",
    );
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
}
