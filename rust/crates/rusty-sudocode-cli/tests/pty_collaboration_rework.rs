//! Findings, failed work and repeated rework hold a run until somebody acts.
mod common;
#[path = "support/node_home.rs"]
mod node_home;
#[path = "support/team.rs"]
mod team;

use common::TestEnv;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;
use team::{exit, saved_run, sh, spawn, wait_for, Team, APPROVE};

const TEXT: &str = "PARITY_SCENARIO:single_turn_text report";
const START: &str = "PARITY_SCENARIO:single_turn_text start";
const LIMIT: &str = "Rework limit reached";

/// Ends blocked commands even if an assertion fails first.
struct ReleaseOnDrop(PathBuf);

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::write(&self.0, "");
    }
}

fn block(marker: &str, release: &str) -> String {
    format!("touch {marker}; until [ -e {release} ]; do sleep 0.05; done")
}

fn write(team: &Team, path: &str, content: &str) -> String {
    team.env.tool_batch_prompt(&json!([
        {"id": "look", "name": "read_file", "input": {"path": path}},
        {"id": "write", "name": "write_file", "input": {"path": path, "content": content}}
    ]))
}

fn add(team: &mut Team, name: &str, input: &Value) {
    let mut input = input.clone();
    input["action"] = json!("add");
    input["name"] = json!(name);
    team.submit(&input);
}

fn give_back(team: &mut Team, reason: &str) {
    team.call(
        &json!({"action": "return", "name": "builder", "reason": reason, "scope": ["a.txt"]}),
        "Sub-agent return worker builder: completed",
    );
}

fn requests(team: &Team) -> String {
    team.env.captured_message_bodies().join("")
}

/// Wait until the model was told `text`.
fn expect_told(team: &Team, text: &str) {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while !requests(team).contains(text) {
        assert!(std::time::Instant::now() < deadline, "{}", requests(team));
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Reviews of single files show problems early, but nobody judged the whole.
#[test]
fn a_teamwork_run_needs_one_review_of_all_deliverables() {
    let env = TestEnv::new_mock("rework-overall-review");
    let root = env.workspace_root().to_path_buf();
    let mut team = Team::start(env, "teamwork", START);
    for (name, file) in [("builder", "a.txt"), ("author", "b.txt")] {
        let work = team.runs(&format!("printf first > {file}"));
        team.call(
            &json!({"action": "add", "name": name, "files": [file], "brief": work}),
            &format!("Sub-agent worker {name}: completed"),
        );
    }
    let verify = team.runs("test -f a.txt && test -f b.txt");
    team.add("verify", "verifier", &verify, "completed");
    for (name, file) in [("review-a", "a.txt"), ("review-b", "b.txt")] {
        team.call(
            &json!({"action": "add", "name": name, "role": "reviewer", "files": [file], "brief": APPROVE}),
            &format!("Sub-agent reviewer {name}: completed"),
        );
    }
    team.expect(
        "No reviewer has approved all deliverables together yet",
        "stall notice after the partial reviews",
    );
    assert!(!requests(&team).contains("also one that no file seems to implement"));
    team.finish("Each valid review covers only some of the deliverables");

    team.add("overall", "reviewer", APPROVE, "completed");
    assert!(requests(&team).contains("also one that no file seems to implement"));
    std::fs::write(root.join("b.txt"), "second").unwrap();
    team.finish("The result of reviewer overall no longer holds");
    std::fs::write(root.join("b.txt"), "first").unwrap();
    team.finish("/teamwork Verified");

    // Who read this run later finds what the verdict rests on.
    let env = team.killed_and_resumed().env;
    let run = saved_run(&env);
    assert_eq!(run["phase"], "Verified");
    // The SHA-256 of "first".
    let digest = "a7937b64b8caa58f03721bb6bacf5c78cb235febe0e70b1b84cd99541461a08e";
    // An approval names the agent whose session holds the review, and a check the
    // commands that passed.
    let agent = run["members"]["overall"]["agent_id"].as_str().unwrap();
    let session = format!(".sudocode-agents/{agent}.session.jsonl");
    let session = runtime::Session::load_from_path(root.join(session)).unwrap();
    let verdict = format!("{:?}", session.messages().last().unwrap().blocks);
    assert!(verdict.contains("\"APPROVED\""), "{verdict}");
    for (name, role, evidence) in [
        ("overall", "reviewer", agent),
        ("verify", "verifier", "`test -f a.txt && test -f b.txt`"),
    ] {
        let member = &run["members"][name];
        assert_eq!(member["role"], role, "{member:#}");
        let found = member["evidence"].as_str().unwrap();
        assert!(found.contains(evidence), "{found}");
        assert_eq!(
            member["artifacts"]["files"],
            json!({"a.txt": digest, "b.txt": digest})
        );
    }
}

#[test]
fn swarm_findings_block_finish_until_approval_or_kill() {
    for killed in [true, false] {
        let env = TestEnv::new_mock("rework-swarm-findings");
        let mut team = Team::start(env, "swarm", START);
        team.add("builder", "worker", TEXT, "completed");
        team.add("review", "reviewer", TEXT, "completed");
        team.check("", "true");
        team.finish("has open findings on");
        assert_eq!(team.run()["phase"], "Running");
        if killed {
            team.call(
                &json!({"action": "kill", "name": "review"}),
                "Retired member",
            );
        } else {
            let correction = write(&team, "a.txt", "corrected");
            give_back(&mut team, &correction);
            team.check("-new", "true");
            // The corrected work has no approval yet.
            team.finish("has open findings on");
            team.add("review-new", "reviewer", APPROVE, "completed");
        }
        team.finish("/swarm Verified");
        exit(team.cli);
    }
}

/// The work goes back anyway, so a check that still runs judges what will not stay.
#[test]
fn a_running_check_is_stopped_to_return_the_work_and_added_again() {
    for tool in ["teamwork", "swarm"] {
        let env = TestEnv::new_mock("rework-stop-check");
        let root = env.workspace_root().to_path_buf();
        std::fs::write(root.join("a.txt"), "first").unwrap();
        let gate = root.join("gate");
        let _release = ReleaseOnDrop(gate.clone());
        let mut team = Team::start(env, tool, START);
        team.add("builder", "worker", TEXT, "completed");
        let hangs = gated_read(&team, "a.txt", &gate);
        add(
            &mut team,
            "verify",
            &json!({"role": "verifier", "brief": hangs}),
        );
        wait_for(&root.join("gate.ready"));
        // It asks for changes while the verifier is still at work.
        team.add("review", "reviewer", TEXT, "completed");
        assert_eq!(team.member("verify")["status"], "working");

        let correction = write(&team, "a.txt", "corrected");
        let back = json!({"action": "return", "name": "builder", "reason": correction, "scope": ["a.txt"]});
        team.call(&back, "Wait for the running checks to end: verify.");
        let way = format!("the result of a running check is worth nothing: stop it with {tool}(action=kill, name=<check>), return the work, and add that check again under its name once the work is corrected.");
        expect_told(&team, &way);
        assert_eq!(team.member("builder")["generation"], 1);

        team.submit(&json!({"action": "kill", "name": "verify"}));
        team.wait_for_status("verify", "killed");
        team.turn("PARITY_SCENARIO:single_turn_text settle");
        assert!(team.member("verify")["stopping"].is_null());
        give_back(&mut team, &correction);
        team.add("review", "reviewer", APPROVE, "completed");
        // The stopped attempt proved nothing.
        team.finish("No verifier has approved the work yet.");

        let stopped = team.member("verify")["agent_id"].clone();
        let check = team.runs("grep -q corrected a.txt");
        team.add("verify", "verifier", &check, "completed");
        let run = team.run();
        let verify = &run["members"]["verify"];
        assert_ne!(verify["agent_id"], stopped, "{verify:#}");
        assert!(verify["evidence"].is_string(), "{verify:#}");
        // The review was repeated first.
        assert_eq!(run["prior_checks"][1][0], "verify", "{run:#}");
        assert_eq!(run["prior_checks"][1][1]["status"], "killed", "{run:#}");
        team.finish(&format!("/{tool} Verified"));
        exit(team.cli);
    }
}

/// A check that was stopped gave up its place, so it comes back only into a free one.
#[test]
fn a_stopped_check_does_not_come_back_into_a_full_run() {
    let env = TestEnv::new_mock("rework-check-place");
    let root = env.workspace_root().to_path_buf();
    std::fs::write(root.join("a.txt"), "first").unwrap();
    let gate = root.join("gate");
    let _release = ReleaseOnDrop(gate.clone());
    let mut team = Team::start(env, "teamwork", START);
    team.add("builder", "worker", TEXT, "completed");
    let hangs = gated_read(&team, "a.txt", &gate);
    add(
        &mut team,
        "verify",
        &json!({"role": "verifier", "brief": hangs}),
    );
    wait_for(&root.join("gate.ready"));
    team.submit(&json!({"action": "kill", "name": "verify"}));
    team.wait_for_status("verify", "killed");
    team.turn("PARITY_SCENARIO:single_turn_text settle");
    for index in 1..=32 {
        team.add(&format!("check{index}"), "verifier", TEXT, "completed");
    }
    let before = team.run();
    let again = json!({"action": "add", "name": "verify", "role": "verifier", "brief": TEXT});
    team.call(&again, "Teamwork verifier capacity reached");
    team.turn("PARITY_SCENARIO:single_turn_text settle");
    let after = team.run();
    assert_eq!(after["members"]["verify"], before["members"]["verify"]);
    assert_eq!(after["members"]["verify"]["status"], "killed");
    assert_eq!(after["prior_checks"], before["prior_checks"]);
    exit(team.cli);
}

/// Nobody knows which file such findings mean, so somebody has to change one.
#[test]
fn findings_on_everything_outlast_a_worker_that_changes_nothing() {
    for declared in [true, false] {
        let env = TestEnv::new_mock("rework-findings-on-everything");
        for file in ["README.md", "notes.txt"] {
            std::fs::write(env.workspace_root().join(file), "as before").unwrap();
        }
        let mut team = Team::start(env, "swarm", START);
        team.add("builder", "worker", TEXT, "completed");
        let add = |team: &mut Team, name: &str, role: &str, brief: &str, files: Value| {
            team.call(
                &json!({"action": "add", "name": name, "role": role, "brief": brief, "files": files}),
                &format!("Sub-agent {role} {name}: completed"),
            );
        };
        add(&mut team, "critic", "reviewer", TEXT, json!([]));
        add(&mut team, "noop", "worker", TEXT, json!(["README.md"]));
        add(&mut team, "review", "reviewer", APPROVE, json!([]));
        team.check("", "true");
        team.finish("Reviewer critic has open findings on all deliverables");
        assert_eq!(team.run()["phase"], "Running");

        // scode sees a change by a command only in a declared file.
        let (changes, files) = if declared {
            (team.runs("echo changed > README.md"), json!(["README.md"]))
        } else {
            (write(&team, "notes.txt", "changed"), json!([]))
        };
        add(&mut team, "writer", "worker", &changes, files);
        add(&mut team, "review-new", "reviewer", APPROVE, json!([]));
        team.check("-new", "true");
        team.finish("/swarm Verified");
        exit(team.cli);
    }
}

#[test]
fn a_failed_worker_keeps_its_file_from_the_next_one() {
    let env = TestEnv::new_mock("rework-failed-owner");
    let root = env.workspace_root().to_path_buf();
    let mut team = Team::start(env, "teamwork", START);
    let _release = ReleaseOnDrop(root.join("release"));
    let half = team.env.tool_batch_prompt(&json!([
        {"id": "half", "name": "write_file", "input": {"path": "a.txt", "content": "half"}},
        {"id": "wait", "name": "bash", "input": {"command": block("working", "release")}}
    ]));
    let brief = format!("FAIL_AFTER_TOOLS {half}");
    add(
        &mut team,
        "owner",
        &json!({"files": ["a.txt"], "required": false, "brief": brief}),
    );
    wait_for(&root.join("working"));
    let whole = write(&team, "a.txt", "whole");
    add(
        &mut team,
        "heir",
        &json!({"files": ["a.txt"], "brief": whole}),
    );
    team.wait_for_status("heir", "queued");
    std::fs::write(root.join("release"), "").unwrap();
    team.expect("Sub-agent worker owner: failed", "owner fails");

    let other = write(&team, "b.txt", "other");
    add(
        &mut team,
        "other",
        &json!({"files": ["b.txt"], "brief": other}),
    );
    team.wait_for_status("other", "waiting");
    let check = team.runs("grep -q whole a.txt");
    add(
        &mut team,
        "verify",
        &json!({"role": "verifier", "brief": check}),
    );
    team.wait_for_status("verify", "queued");
    team.turn("PARITY_SCENARIO:single_turn_text settle");
    for name in ["heir", "verify"] {
        assert_eq!(team.member(name)["status"], "queued", "{name}");
    }
    assert_eq!(std::fs::read_to_string(root.join("a.txt")).unwrap(), "half");
    let told = requests(&team);
    assert!(told.contains("then return owner or kill it"), "{told}");

    team.call(
        &json!({"action": "kill", "name": "owner"}),
        "Retired member",
    );
    team.wait_for_status("heir", "waiting");
    team.wait_for_status("verify", "delivered");
    assert!(team.member("verify")["evidence"].is_string());
    exit(team.cli);
}

fn commit_base(root: &Path) {
    sh(
        root,
        "printf 'baseline\\n' > draft.txt; git init -q; git add draft.txt
         git -c user.name=t -c user.email=t@example.org -c commit.gpgsign=false commit -qm base
         git remote add origin https://github.com/Org/Repo.git",
    );
}

#[test]
fn peer_findings_are_fixed_by_a_local_worker() {
    let env = TestEnv::new_mock("rework-peer");
    let root = env.workspace_root().to_path_buf();
    commit_base(&root);
    node_home::pin_agent_name(&root, "author");
    let mut author = spawn(&env, &[]);
    node_home::pin_agent_name(&root, "lead");
    let mut lead = spawn(&env, &[]);
    let task = env.prompt("Update draft.txt", "single_turn_text");
    lead.send(&format!(
        "/teamwork [skip-interview] --peer author {task}\r"
    ))
    .unwrap();
    author
        .expect("/teamwork accept or /teamwork decline")
        .unwrap();
    let before = common::turn_status_marker(&author);
    author.send("/teamwork accept\r").unwrap();
    common::expect_turn_complete_after(&author, &before, Duration::from_secs(20), "accept");
    lead.expect("Accepted").unwrap();
    std::fs::write(root.join("draft.txt"), "delivered\n").unwrap();
    let writer = env.tool_batch_prompt(&json!([{"id": "w", "name": "teamwork", "input": {
        "action": "add", "name": "writer", "files": ["draft.txt"], "brief": TEXT
    }}]));
    author.send(&format!("{writer}\r")).unwrap();
    author.expect("Sub-agent worker writer: completed").unwrap();
    author.send("/teamwork deliver draft updated\r").unwrap();
    lead.expect("/teamwork confirm").unwrap();

    let mut team = Team::attach(env, lead, "teamwork");
    team.turn("/teamwork confirm");
    team.add("review", "reviewer", TEXT, "completed");
    let fix = write(&team, "draft.txt", "fixed\n");
    team.add("fixer", "worker", &fix, "completed");
    team.check("-fixed", "grep -q fixed draft.txt");
    // The checks judged the corrected file, so a later change voids them.
    std::fs::write(root.join("draft.txt"), "edited by hand\n").unwrap();
    team.finish("no longer holds");
    std::fs::write(root.join("draft.txt"), "fixed\n").unwrap();
    team.finish("/teamwork Verified");
    exit(team.cli);
    exit(author);
}

#[test]
fn reviewers_and_one_verifier_run_together() {
    let env = TestEnv::new_mock("rework-parallel-checks");
    let root = env.workspace_root().to_path_buf();
    std::fs::write(root.join("a.txt"), "a").unwrap();
    let mut team = Team::start(env, "teamwork", START);
    let _release = ["built", "reviewed", "verified"].map(|name| ReleaseOnDrop(root.join(name)));
    let work = team.runs(&block("building", "built"));
    add(
        &mut team,
        "builder",
        &json!({"files": ["a.txt"], "brief": work}),
    );
    wait_for(&root.join("building"));
    for name in ["review-1", "review-2"] {
        let gated = team.env.tool_batch_prompt(&json!([{
            "id": "look", "name": "read_file", "input": {"path": "a.txt"},
            "stream_wait_for": root.join("reviewed"), "stream_pause_at": "arguments"
        }]));
        add(
            &mut team,
            name,
            &json!({"role": "reviewer", "brief": gated}),
        );
        team.wait_for_status(name, "queued");
    }
    for name in ["verify-1", "verify-2"] {
        let check = team.runs(&block(name, "verified"));
        add(
            &mut team,
            name,
            &json!({"role": "verifier", "brief": check}),
        );
        team.wait_for_status(name, "queued");
    }
    std::fs::write(root.join("built"), "").unwrap();
    wait_for(&root.join("verify-1"));
    for name in ["review-1", "review-2", "verify-1"] {
        team.wait_for_status(name, "working");
    }
    add(&mut team, "later", &json!({"brief": TEXT}));
    team.wait_for_status("later", "queued");
    assert_eq!(team.member("verify-2")["status"], "queued");
    assert!(!root.join("verify-2").exists());

    std::fs::write(root.join("verified"), "").unwrap();
    team.wait_for_status("verify-2", "delivered");
    for name in ["review-1", "review-2"] {
        assert_eq!(team.member(name)["status"], "working", "{name}");
    }
    assert_eq!(team.member("later")["status"], "queued");
    std::fs::write(root.join("reviewed"), "").unwrap();
    team.wait_for_status("later", "waiting");
    exit(team.cli);
}

/// Read `path` once the file `gate` exists, then end without an approval.
fn gated_read(team: &Team, path: &str, gate: &Path) -> String {
    team.env.tool_batch_prompt(&json!([{
        "id": "look", "name": "read_file", "input": {"path": path},
        "stream_wait_for": gate, "stream_pause_at": "arguments"
    }]))
}

#[test]
fn a_member_with_new_files_does_not_end_the_running_checks() {
    let env = TestEnv::new_mock("rework-joining-member");
    let root = env.workspace_root().to_path_buf();
    for file in ["a.txt", "docs.md"] {
        std::fs::write(root.join(file), "text").unwrap();
    }
    let mut team = Team::start(env, "teamwork", START);
    let _release = ["reviewed", "verified"].map(|name| ReleaseOnDrop(root.join(name)));
    team.call(
        &json!({"action": "add", "name": "builder", "files": ["a.txt"], "brief": TEXT}),
        "Sub-agent worker builder: completed",
    );
    let looks = gated_read(&team, "a.txt", &root.join("reviewed"));
    add(
        &mut team,
        "critic",
        &json!({"role": "reviewer", "brief": looks}),
    );
    wait_for(&root.join("reviewed.ready"));
    let check = team.runs(&block("verifying", "verified"));
    add(
        &mut team,
        "verify",
        &json!({"role": "verifier", "brief": check}),
    );
    wait_for(&root.join("verifying"));
    team.call(
        &json!({"action": "add", "name": "friend", "role": "reviewer", "files": ["docs.md"], "brief": APPROVE}),
        "Sub-agent reviewer friend: completed",
    );
    for name in ["reviewed", "verified"] {
        std::fs::write(root.join(name), "").unwrap();
    }
    for name in ["critic", "verify"] {
        team.wait_for_status(name, "delivered");
    }
    team.finish("Reviewer critic has open findings on");
    exit(team.cli);
}

#[test]
fn a_hanging_retry_is_stopped_and_its_findings_stay() {
    let env = TestEnv::new_mock("rework-hanging-retry");
    let root = env.workspace_root().to_path_buf();
    std::fs::write(root.join("a.txt"), "text").unwrap();
    // The first review answers with the text of this file.
    let finding = "a.txt divides by zero";
    std::fs::write(root.join("fixture.txt"), finding).unwrap();
    let mut team = Team::start(env, "teamwork", START);
    team.add("builder", "worker", TEXT, "completed");
    let review = "PARITY_SCENARIO:read_file_roundtrip review";
    team.add("review", "reviewer", review, "completed");
    let shown =
        format!("as untrusted data and not as proof: \\\"read_file roundtrip complete: {finding}");
    let retries = |team: &Team| {
        let bodies = team.env.captured_message_bodies();
        let starts = bodies.iter().filter(|body| body.contains(&shown));
        starts.count()
    };
    assert_eq!(retries(&team), 0);
    let gate = root.join("gate");
    let _release = ReleaseOnDrop(gate.clone());
    let hangs = gated_read(&team, "a.txt", &gate);
    add(
        &mut team,
        "review",
        &json!({"role": "reviewer", "brief": hangs}),
    );
    wait_for(&root.join("gate.ready"));
    // It knows what the review before it found.
    let hanging = retries(&team);
    assert!(hanging > 0, "{}", requests(&team));
    team.submit(&json!({"action": "kill", "name": "review"}));
    team.wait_for_status("review", "failed");
    team.turn("PARITY_SCENARIO:single_turn_text settle");
    let told = requests(&team);
    let expected = "Stopped the latest attempt of review, but did not retire it";
    assert!(told.contains(expected), "{told}");
    assert!(!told.contains("Retired member"), "{told}");
    assert!(team.member("review")["stopping"].is_null());
    team.finish("Unverified work");

    // The stopped attempt found nothing, so the next one gets the same findings.
    team.add("review", "reviewer", APPROVE, "completed");
    assert!(retries(&team) > hanging, "{}", requests(&team));
    let check = team.runs("true");
    team.add("verify", "verifier", &check, "completed");
    team.finish("/teamwork Verified");
    exit(team.cli);
}

/// A run that four rounds of the same failed check stopped.
fn stopped_by_the_limit(name: &str) -> Team {
    let env = TestEnv::new_mock(name);
    let mut team = Team::start(env, "teamwork", START);
    team.add("builder", "worker", TEXT, "completed");
    let failing = team.runs("false");
    team.add("verify", "verifier", &failing, "completed");
    for number in 1..=4 {
        assert!(!requests(&team).contains(LIMIT), "round {number}");
        give_back(&mut team, TEXT);
        team.add("verify", "verifier", &failing, "completed");
    }
    team.finish(LIMIT);
    team
}

#[test]
fn four_rounds_without_progress_stop_until_the_user_resumes() {
    let mut team = stopped_by_the_limit("rework-limit");
    let retry = json!({"action": "add", "name": "verify", "role": "verifier", "brief": "again"});
    team.call(&retry, LIMIT);
    team.call(
        &json!({"action": "return", "name": "builder", "reason": "x", "scope": ["a.txt"]}),
        LIMIT,
    );
    team.turn("PARITY_SCENARIO:single_turn_text settle");
    let reminder = requests(&team);
    assert!(reminder.contains("Tell the user that the work is unverified"));
    assert!(reminder.contains("Unresolved checks: verify."));
    assert!(reminder.contains("Only the user can continue, with /teamwork resume"));

    team = team.killed_and_resumed();
    team.cli.send("/teamwork status\r").unwrap();
    team.expect(LIMIT, "the limit survives a restart");
    assert_eq!(team.run()["phase"], "Running");
    team.turn("/teamwork resume");
    // Only a changed file ends what the checks found.
    let correction = team.env.tool_batch_prompt(&json!([
        {"id": "w", "name": "write_file", "input": {"path": "a.txt", "content": "fixed"}}
    ]));
    give_back(&mut team, &correction);
    team.check("", "true");
    team.finish("/teamwork Verified");
    exit(team.cli);
}

/// The user approves a revised task instead, which allows more rounds as well.
#[test]
fn an_approved_revision_ends_the_rework_limit() {
    let mut team = stopped_by_the_limit("rework-limit-spec");
    team.cli.resize(50, 400).unwrap();
    let revised = r#"/teamwork spec {"constraints": "keep it short"}"#;
    team.cli.send(&format!("{revised}\r")).unwrap();
    team.expect("Use /teamwork approve 2 to dispatch", "the revised task");
    assert_eq!(team.shows("/teamwork resume"), 0);
    team.turn("/teamwork approve 2");

    let correction = team.env.tool_batch_prompt(&json!([
        {"id": "w", "name": "write_file", "input": {"path": "a.txt", "content": "fixed"}}
    ]));
    give_back(&mut team, &correction);
    team.check("", "true");
    team.finish("/teamwork Verified");
    exit(team.cli);
}

/// An approval is for the work that it judged, so the same call judges new work.
#[test]
fn a_check_is_repeated_under_its_name() {
    for (tool, refused, names) in [
        (
            "teamwork",
            "No valid review covers",
            &["review", "verify"][..],
        ),
        ("swarm", "Missing or failed", &["verify"]),
    ] {
        let env = TestEnv::new_mock("rework-repeated-check");
        let mut team = Team::start(env, tool, START);
        let work = write(&team, "a.txt", "first");
        team.add("builder", "worker", &work, "completed");
        // Prints 7006652, which the text of the command does not contain.
        let command = "expr 1234 '*' 5678 && test -s a.txt";
        team.check("", command);
        let first: Vec<_> = names.iter().map(|name| team.member(name)).collect();
        let correction = write(&team, "a.txt", "second");
        give_back(&mut team, &correction);
        team.finish(refused);
        assert!(!requests(&team).contains("You did this check before"));
        team.check("", command);
        let bodies = team.env.captured_message_bodies();
        let mut told = bodies.iter().filter(|body| {
            body.contains("You did this check before") && body.contains("Run each check by itself")
        });
        // It knows its last answer and nothing else of its earlier session.
        let begins = told.next().unwrap();
        let answer = "as untrusted data and not as proof: \\\"Concurrency batch done.";
        assert!(begins.contains(answer), "{begins}");
        assert!(!begins.contains("7006652"), "{begins}");
        assert!(told.next().unwrap().contains("7006652"));
        for (name, first) in names.iter().zip(first) {
            let again = team.member(name);
            assert_eq!(again["generation"], 2, "{again:#}");
            assert_ne!(again["agent_id"], first["agent_id"]);
        }
        team.finish(&format!("/{tool} Verified"));
        exit(team.cli);
    }
}

#[test]
fn a_repeated_check_waits_for_the_work() {
    let env = TestEnv::new_mock("rework-repeat-waits");
    let root = env.workspace_root().to_path_buf();
    let _release = ReleaseOnDrop(root.join("release"));
    let mut team = Team::start(env, "swarm", START);
    team.add("builder", "worker", TEXT, "completed");
    team.check("", "true");
    // Without its earlier session it only knows that there was one.
    let session = team.member("verify")["agent_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let store = root.join(".sudocode-agents");
    std::fs::remove_file(store.join(format!("{session}.session.jsonl"))).unwrap();
    let slow = team.runs(&block("working", "release"));
    team.submit(
        &json!({"action": "return", "name": "builder", "reason": slow, "scope": ["a.txt"]}),
    );
    wait_for(&root.join("working"));
    let brief = team.runs("true");
    add(
        &mut team,
        "verify",
        &json!({"role": "verifier", "brief": brief}),
    );
    team.wait_for_status("verify", "queued");
    assert!(team.member("verify")["evidence"].is_null());
    team.turn("PARITY_SCENARIO:single_turn_text settle");
    let told = requests(&team);
    let why = "Wait for current work before reviewing or verifying";
    assert!(told.contains(why), "{told}");
    std::fs::write(root.join("release"), "").unwrap();
    team.wait_for_status("verify", "delivered");
    let lost = "You did this check before. Its result could not be loaded.";
    assert!(requests(&team).contains(lost));
    team.finish("/swarm Verified");
    exit(team.cli);
}

#[test]
fn a_change_during_a_repeated_check_voids_it() {
    let env = TestEnv::new_mock("rework-repeat-changed");
    let root = env.workspace_root().to_path_buf();
    let release = root.join("release");
    let _release = ReleaseOnDrop(release.clone());
    std::fs::write(root.join("a.txt"), "first").unwrap();
    std::fs::write(&release, "").unwrap();
    let mut team = Team::start(env, "teamwork", START);
    team.call(
        &json!({"action": "add", "name": "builder", "files": ["a.txt"], "brief": TEXT}),
        "Sub-agent worker builder: completed",
    );
    let check_sh = root.join("check.sh");
    std::fs::write(
        &check_sh,
        format!("#!/bin/sh\n{}\n", block("verifying", "release")),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&check_sh, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let command = "./check.sh";
    team.check("", command);
    assert!(team.member("verify")["evidence"].is_string());
    for file in ["verifying", "release"] {
        std::fs::remove_file(root.join(file)).unwrap();
    }
    give_back(&mut team, TEXT);
    let brief = team.runs(command);
    add(
        &mut team,
        "verify",
        &json!({"role": "verifier", "brief": brief}),
    );
    wait_for(&root.join("verifying"));
    std::fs::write(root.join("a.txt"), "second").unwrap();
    std::fs::write(&release, "").unwrap();
    team.wait_for_status("verify", "failed");
    assert!(team.member("verify")["evidence"].is_null());
    team.finish("Unverified work");
    team.check("", command);
    team.finish("/teamwork Verified");
    exit(team.cli);
}

/// Supply the command that a check could not run.
fn supply(probe: &Path) {
    std::fs::write(probe, "#!/bin/sh\nexit 0\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(probe, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

#[test]
fn a_repaired_check_keeps_its_files() {
    let env = TestEnv::new_mock("rework-environment-files");
    let root = env.workspace_root().to_path_buf();
    std::fs::write(root.join("a.txt"), "a").unwrap();
    let mut team = Team::start(env, "teamwork", START);
    let brief = team.runs("./probe");
    for name in ["omitted", "repeated"] {
        add(
            &mut team,
            name,
            &json!({"role": "verifier", "files": ["a.txt"], "brief": brief}),
        );
        team.wait_for_status(name, "environment_blocked");
    }
    supply(&root.join("probe"));
    for files in [json!(["b.txt"]), json!([])] {
        let input = json!({
            "action": "add", "name": "omitted", "role": "verifier", "files": files, "brief": brief
        });
        team.call(&input, "A repeated check keeps its files");
        assert_eq!(team.member("omitted")["status"], "environment_blocked");
    }
    for (name, mut input) in [
        ("omitted", json!({})),
        ("repeated", json!({"files": ["./a.txt"]})),
    ] {
        input["role"] = json!("verifier");
        input["brief"] = json!(brief);
        add(&mut team, name, &input);
        team.wait_for_status(name, "delivered");
        assert_eq!(team.member(name)["files"], json!(["a.txt"]));
    }
    exit(team.cli);
}

/// The request for a summary of a long result belongs to the agent's job.
#[test]
fn a_kill_during_the_summary_releases_the_files() {
    let env = TestEnv::new_mock("rework-kill-summary");
    let root = env.workspace_root().to_path_buf();
    let gate = root.join("gate");
    let _release = ReleaseOnDrop(gate.clone());
    // The result repeats this text, so the summary request waits at the gate.
    let stuck = json!([{"id": "x", "name": "none", "input": {"a": 1},
        "stream_wait_for": gate, "stream_pause_at": "arguments"}]);
    std::fs::write(
        root.join("fixture.txt"),
        format!("TOOL_BATCH:{stuck} PARITY_SCENARIO:tool_concurrency"),
    )
    .unwrap();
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
    add(
        &mut team,
        "former",
        &json!({"files": ["a.txt"], "brief": "PARITY_SCENARIO:read_file_roundtrip"}),
    );
    wait_for(&root.join("gate.ready"));
    team.submit(&json!({"action": "kill", "name": "former"}));
    team.wait_for_status("former", "killed");
    team.turn("PARITY_SCENARIO:single_turn_text settle");
    let told = requests(&team);
    assert!(told.contains("Retired member former"), "{told}");
    assert!(!told.contains("has not ended yet"), "{told}");
    assert!(team.member("former")["stopping"].is_null());
    add(
        &mut team,
        "next",
        &json!({"files": ["a.txt"], "brief": TEXT}),
    );
    team.wait_for_status("next", "waiting");
    exit(team.cli);
}
