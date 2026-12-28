//! A saved result, a call and a stop decide which members work, also while the
//! coordinator does nothing.
#![cfg(unix)]
mod common;
#[path = "support/team.rs"]
mod team;

use common::TestEnv;
use serde_json::{json, Value};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use team::{exit, sh, wait_for, Team};

const TEXT: &str = "PARITY_SCENARIO:single_turn_text report";
const START: &str = "PARITY_SCENARIO:single_turn_text start";
const SETTLE: &str = "PARITY_SCENARIO:single_turn_text settle";
const TIMEOUT: Duration = Duration::from_secs(20);

fn bash(command: &str) -> Value {
    json!({"id": command, "name": "bash", "input": {"command": command}})
}

/// Blocks until [`release`] gets the same name.
fn hold(name: &str) -> Value {
    bash(&format!(
        "touch at-{name}; until [ -e go-{name} ] || [ -e go-all ]; do sleep 0.05; done"
    ))
}

fn release(root: &Path, name: &str) {
    std::fs::write(root.join(format!("go-{name}")), "").unwrap();
}

/// Ends blocked commands even if an assertion fails first.
struct ReleaseOnDrop(PathBuf);

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        for name in ["all", "coordinator"] {
            let _ = std::fs::write(self.0.join(format!("go-{name}")), "");
        }
    }
}

fn post(text: &str) -> Value {
    json!({"id": "post", "name": "swarm_post_message", "input": {"text": text}})
}

fn add(team: &mut Team, name: &str, brief: &str, more: &Value) {
    let mut input = json!({"action": "add", "name": name, "brief": brief});
    for (key, value) in more.as_object().unwrap() {
        input[key] = value.clone();
    }
    team.submit(&input);
}

fn wait_until(context: &str, team: &Team, test: impl Fn() -> bool) {
    let deadline = Instant::now() + TIMEOUT;
    while !test() {
        assert!(
            Instant::now() < deadline,
            "{context}: {:#} {}",
            team.run(),
            team.cli.render(common::screen_contents)
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Keep the coordinator inside one model request, so it cannot start anybody.
fn hold_coordinator(team: &mut Team) {
    let calls = team.env.tool_batch_prompt(&json!([{
        "id": "held", "name": "glob_search", "input": {"pattern": "*.none"},
        "stream_wait_for": team.env.workspace_root().join("go-coordinator"),
        "stream_pause_at": "arguments"
    }]));
    team.cli.send(&format!("HELD {calls}\r")).unwrap();
    wait_until("the coordinator is held", team, || {
        requests(team).contains("HELD ")
    });
}

fn release_coordinator(team: &Team) {
    let before = common::turn_status_marker(&team.cli);
    release(team.env.workspace_root(), "coordinator");
    common::expect_turn_complete_after(&team.cli, &before, TIMEOUT, "the coordinator");
}

fn manifests(root: &Path) -> Vec<Value> {
    std::fs::read_dir(root.join(".sudocode-agents"))
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .filter_map(|path| serde_json::from_slice(&std::fs::read(path).ok()?).ok())
        .filter(|job: &Value| job["status"].is_string())
        .collect()
}

/// A result is saved before its job ends, and the job starts others in between.
fn wait_for_jobs(team: &Team) {
    wait_until("the jobs end", team, || {
        let jobs = manifests(team.env.workspace_root());
        jobs.iter().all(|job| job["status"] != "running")
    });
}

fn session_file(team: &Team, name: &str) -> PathBuf {
    let agent = team.member(name)["agent_id"].as_str().unwrap().to_owned();
    let store = team.env.workspace_root().join(".sudocode-agents");
    store.join(format!("{agent}.session.jsonl"))
}

fn requests(team: &Team) -> String {
    team.env.captured_message_bodies().concat()
}

#[test]
fn a_saved_result_starts_the_members_that_waited_for_it() {
    for tool in ["teamwork", "swarm"] {
        let env = TestEnv::new_mock(&format!("schedule-chain-{tool}"));
        let root = env.workspace_root().to_path_buf();
        let mut team = Team::start(env, tool, START);
        let _release = ReleaseOnDrop(root.clone());
        let brief = team.env.tool_batch_prompt(&json!([hold("first")]));
        add(&mut team, "first", &brief, &json!({"files": ["a.txt"]}));
        wait_for(&root.join("at-first"));
        for (name, more) in [
            ("second", json!({"depends_on": ["first"]})),
            ("third", json!({"depends_on": ["second"]})),
            ("same-file", json!({"files": ["a.txt"]})),
        ] {
            add(&mut team, name, TEXT, &more);
            team.wait_for_status(name, "queued");
        }
        hold_coordinator(&mut team);

        release(&root, "first");
        for name in ["first", "second", "third", "same-file"] {
            team.wait_for_status(name, "waiting");
            assert_eq!(team.member(name)["generation"], 1, "{name}");
        }
        wait_for_jobs(&team);
        assert_eq!(manifests(&root).len(), 4);
        release_coordinator(&team);
        // The coordinator hears of each result once.
        team.turn(SETTLE);
        let last = team.env.captured_message_bodies().pop().unwrap();
        for name in ["first", "second", "third", "same-file"] {
            let agent = team.member(name)["agent_id"].clone();
            let id = format!("<task-id>{}</task-id>", agent.as_str().unwrap());
            assert_eq!(last.matches(&id).count(), 1, "{name}: {last}");
        }
        exit(team.cli);
    }
}

#[test]
fn a_call_to_a_busy_member_is_queued_and_starts_it_after_its_result() {
    let env = TestEnv::new_mock("schedule-busy");
    let root = env.workspace_root().to_path_buf();
    let mut team = Team::start(env, "swarm", START);
    let _release = ReleaseOnDrop(root.clone());
    let brief = team.env.tool_batch_prompt(&json!([hold("busy")]));
    add(&mut team, "busy", &brief, &json!({}));
    wait_for(&root.join("at-busy"));
    let calls = json!([post("@busy look"), hold("poster")]);
    let brief = team.env.tool_batch_prompt(&calls);
    add(&mut team, "poster", &brief, &json!({}));
    wait_for(&root.join("at-poster"));
    assert_eq!(team.member("busy")["generation"], 1);
    hold_coordinator(&mut team);

    release(&root, "busy");
    wait_until("busy continues", &team, || {
        let busy = team.member("busy");
        busy["generation"] == 2 && busy["status"] == "waiting"
    });
    assert_eq!(team.member("poster")["status"], "working");
    release(&root, "poster");
    team.wait_for_status("poster", "waiting");
    let receipt = r#"{\"name\":\"busy\",\"reason\":\"It is at work and continues with this afterwards.\",\"status\":\"queued\"}"#;
    assert!(requests(&team).contains(receipt), "{}", requests(&team));
    release_coordinator(&team);
    exit(team.cli);
}

#[test]
fn a_result_that_could_not_be_saved_starts_nobody() {
    for tool in ["teamwork", "swarm"] {
        let env = TestEnv::new_mock(&format!("schedule-unsaved-{tool}"));
        let root = env.workspace_root().to_path_buf();
        let mut team = Team::start(env, tool, START);
        let _release = ReleaseOnDrop(root.clone());
        let brief = team.env.tool_batch_prompt(&json!([hold("first")]));
        add(&mut team, "first", &brief, &json!({"required": false}));
        wait_for(&root.join("at-first"));
        add(&mut team, "next", TEXT, &json!({"depends_on": ["first"]}));
        team.wait_for_status("next", "queued");
        std::fs::create_dir(session_file(&team, "first")).unwrap();
        hold_coordinator(&mut team);

        release(&root, "first");
        team.wait_for_status("first", "failed");
        wait_for_jobs(&team);
        let next = team.member("next");
        assert_eq!(next["generation"], 0, "{next:#}");
        let failed = json!(manifests(&root)).to_string();
        let reason = "Failed to save the member's checkpoint";
        assert!(failed.contains(reason), "{failed}");
        release_coordinator(&team);
        exit(team.cli);
    }
}

#[test]
fn a_member_that_could_not_start_waits_and_its_caller_learns_why() {
    let env = TestEnv::new_mock("schedule-refused");
    let root = env.workspace_root().to_path_buf();
    let mut team = Team::start(env, "swarm", START);
    let _release = ReleaseOnDrop(root.clone());
    team.add("idle", "worker", TEXT, "completed");
    let (saved, aside) = (session_file(&team, "idle"), root.join("aside"));
    std::fs::rename(&saved, &aside).unwrap();
    let calls = json!([post("@idle look"), hold("poster")]);
    let brief = team.env.tool_batch_prompt(&calls);
    add(&mut team, "poster", &brief, &json!({}));
    wait_for(&root.join("at-poster"));
    let idle = team.member("idle");
    assert_eq!(idle["status"], "waiting", "{idle:#}");
    assert_eq!(idle["pending"], 1, "{idle:#}");
    let reason = idle["reason"].as_str().unwrap();
    assert!(reason.starts_with("Could not start: "), "{reason}");
    hold_coordinator(&mut team);

    std::fs::rename(&aside, &saved).unwrap();
    release(&root, "poster");
    wait_until("idle continues", &team, || {
        let idle = team.member("idle");
        idle["status"] == "waiting" && idle["pending"].is_null()
    });
    let told = requests(&team);
    let receipt = r#"\"wakes\":[{\"name\":\"idle\",\"reason\":\""#;
    let receipt = told.split(receipt).nth(1).expect("a receipt with a reason");
    let receipt = receipt.split('}').next().unwrap();
    assert!(receipt.ends_with(r#"\"status\":\"refused\""#), "{receipt}");
    release_coordinator(&team);
    exit(team.cli);
}

/// `git diff` waits while `armed` exists. A reviewer asks for the changes after
/// the run gave it the work and before the session knows its agent.
fn pausing_git(root: &Path) -> String {
    let found = std::process::Command::new("sh")
        .args(["-c", "command -v git"])
        .output()
        .unwrap();
    let git = String::from_utf8(found.stdout).unwrap();
    let bin = root.join("bin");
    std::fs::create_dir(&bin).unwrap();
    let script = format!(
        "#!/bin/sh\ncase \" $* \" in *\" --relative \"*) if [ -e '{0}/armed' ]; then /usr/bin/touch '{0}/asked'; until [ -e '{0}/answer' ]; do /bin/sleep 0.02; done; fi;; esac\nexec {1} \"$@\"\n",
        root.display(),
        git.trim()
    );
    let shim = bin.join("git");
    std::fs::write(&shim, script).unwrap();
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
    format!("{}:{}", bin.display(), std::env::var("PATH").unwrap())
}

/// A worker finished and started the queued reviewer, which has no agent yet.
fn paused_before_registration(name: &str) -> (Team, ReleaseOnDrop) {
    let env = TestEnv::new_mock(name);
    let root = env.workspace_root().to_path_buf();
    sh(
        &root,
        "git init -q; echo base > base.txt; git add base.txt; git -c user.name=t -c user.email=t@t -c commit.gpgsign=false commit -q -m base",
    );
    let path = pausing_git(&root);
    let cli = env.spawn_with_env(
        &["--permission-mode", "danger-full-access"],
        &[("SUDOCODE_EXPERIMENT_SWARM", "1"), ("PATH", &path)],
    );
    common::expect_input_line_cleared(&cli, TIMEOUT, "ready");
    let mut team = Team::attach(env, cli, "swarm");
    team.turn(&format!("/swarm {START}"));
    let guard = ReleaseOnDrop(root.clone());
    let brief = team.env.tool_batch_prompt(&json!([hold("builder")]));
    add(&mut team, "builder", &brief, &json!({}));
    wait_for(&root.join("at-builder"));
    let brief = format!("{TEXT} LOOK_AT_THE_WORK");
    add(&mut team, "review", &brief, &json!({"role": "reviewer"}));
    team.wait_for_status("review", "queued");
    std::fs::write(root.join("armed"), "").unwrap();
    release(&root, "builder");
    wait_for(&root.join("asked"));
    team.wait_for_status("review", "working");
    (team, guard)
}

#[test]
fn a_stop_before_the_agent_is_known_ends_the_start() {
    let (mut team, _release) = paused_before_registration("schedule-stop-early");
    let root = team.env.workspace_root().to_path_buf();
    team.cli.send("/swarm stop\r").unwrap();
    team.expect("/swarm Stopped", "stop");
    std::fs::write(root.join("answer"), "").unwrap();
    wait_for_jobs(&team);
    team.turn(SETTLE);
    let review = team.member("review");
    assert_ne!(review["status"], "working", "{review:#}");
    assert!(review["evidence"].is_null(), "{review:#}");
    // The assignment reached the coordinator's requests only as a tool call.
    let bodies = team.env.captured_message_bodies();
    let ran = |body: &String| body.contains("You are @review.");
    assert!(!bodies.iter().any(ran));
    exit(team.cli);
}

#[test]
fn a_crash_before_the_agent_is_known_interrupts_the_member() {
    let (team, _release) = paused_before_registration("schedule-crash-early");
    let root = team.env.workspace_root().to_path_buf();
    std::fs::remove_file(root.join("armed")).unwrap();
    let mut team = team.killed_and_resumed();
    std::fs::write(root.join("answer"), "").unwrap();
    team.turn("/swarm resume");
    let review = team.member("review");
    assert_eq!(review["status"], "failed", "{review:#}");
    assert_eq!(review["reason"], "interrupted", "{review:#}");
    assert_eq!(team.member("builder")["status"], "waiting");
    let brief = format!("{TEXT} LOOK_AT_THE_WORK");
    team.add("review-2", "reviewer", &brief, "completed");
    exit(team.cli);
}

/// The session finds a member that another one started by an ID of its own.
#[test]
fn a_stop_reaches_the_members_that_a_result_started() {
    for tool in ["teamwork", "swarm"] {
        let env = TestEnv::new_mock(&format!("schedule-stop-late-{tool}"));
        let root = env.workspace_root().to_path_buf();
        let mut team = Team::start(env, tool, START);
        let _release = ReleaseOnDrop(root.clone());
        let brief = team.env.tool_batch_prompt(&json!([hold("first")]));
        add(&mut team, "first", &brief, &json!({}));
        wait_for(&root.join("at-first"));
        let names = ["left", "right"];
        for name in names {
            let survived = bash(&format!("touch survived-{name}"));
            let calls = json!([hold(name), survived]);
            let brief = team.env.tool_batch_prompt(&calls);
            add(&mut team, name, &brief, &json!({"depends_on": ["first"]}));
            team.wait_for_status(name, "queued");
        }
        release(&root, "first");
        for name in names {
            wait_for(&root.join(format!("at-{name}")));
        }
        team.cli.send(&format!("/{tool} stop\r")).unwrap();
        team.expect(&format!("/{tool} Stopped"), "stop");
        wait_for_jobs(&team);
        for name in names {
            release(&root, name);
            assert_ne!(team.member(name)["status"], "working", "{name}");
        }
        std::thread::sleep(Duration::from_millis(300));
        for name in names {
            assert!(!root.join(format!("survived-{name}")).exists(), "{name}");
        }
        exit(team.cli);
    }
}
