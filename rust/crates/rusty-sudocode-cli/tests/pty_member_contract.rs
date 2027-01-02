//! Members judge the work by the task that the user approved, not only by the
//! coordinator's brief.
#[path = "support/capture_server.rs"]
mod capture_server;
mod common;
#[path = "support/team.rs"]
mod team;

use capture_server::CaptureServer;
use common::TestEnv;
use serde_json::{json, Value};
use team::{exit, sh, spawn, wait_for, Team, APPROVE};

const CONTRACT: &str = "Approved task for the whole run.";

/// The first user message of the member whose brief holds `marker`.
fn brief(team: &Team, marker: &str) -> String {
    team.env
        .captured_message_bodies()
        .iter()
        .filter_map(|body| serde_json::from_str::<Value>(body).ok())
        .map(|body| body["messages"][0].to_string())
        .find(|message| message.contains(marker) && message.contains(CONTRACT))
        .unwrap_or_else(|| panic!("no member request for {marker}"))
}

fn revise(team: &mut Team, how_to_verify: &str, shown: &str) {
    let spec = json!({"constraints": "KEEP_THE_API", "how_to_verify": how_to_verify});
    team.cli.send(&format!("/teamwork spec {spec}\r")).unwrap();
    team.expect(shown, "approval view");
    team.turn("/teamwork approve 2");
}

#[test]
fn members_receive_the_approved_task() {
    let env = TestEnv::new_mock("member-contract");
    let mut team = Team::start(env, "teamwork", "PARITY_SCENARIO:single_turn_text start");
    revise(
        &mut team,
        "The title is centred. Run `test -f a.txt`.",
        "Required checks . `test -f a.txt`",
    );
    let work = team.env.tool_batch_prompt(&json!([
        {"id": "w", "name": "write_file", "input": {"path": "a.txt", "content": "a"}}
    ]));
    team.add(
        "builder",
        "worker",
        &format!("BUILD_IT {work}"),
        "completed",
    );
    let worker = brief(&team, "BUILD_IT");
    for part in ["KEEP_THE_API", "The title is centred.", "follow this task"] {
        assert!(worker.contains(part), "{part}: {worker}");
    }
    team.add(
        "review",
        "reviewer",
        &format!("REVIEW_IT {APPROVE}"),
        "completed",
    );
    let reviewer = brief(&team, "REVIEW_IT");
    for part in [
        "The title is centred.",
        "each acceptance condition",
        "a.txt",
    ] {
        assert!(reviewer.contains(part), "{part}: {reviewer}");
    }

    // Another command does not stand in for the required one.
    let other = team.runs("true");
    team.add("other", "verifier", &other, "completed");
    team.finish("reported no failure");
    let results = team.env.captured_message_bodies().join("");
    assert!(results.contains("`test -f a.txt` did not run by itself"));
    // Models often move to the workspace first, where every call starts.
    let required = team.runs("cd . && test -f a.txt");
    team.add("other", "verifier", &required, "completed");
    team.finish("/teamwork Verified");
    assert_eq!(team.member("other")["evidence"], "`test -f a.txt`");
    exit(team.cli);
}

/// Conditions that no command can check are for the reviewer.
#[test]
fn a_condition_in_words_does_not_block_the_finish() {
    let env = TestEnv::new_mock("member-contract-words");
    let mut team = Team::start(env, "teamwork", "PARITY_SCENARIO:single_turn_text start");
    revise(&mut team, "The title is centred.", "Required checks . none");
    team.add(
        "builder",
        "worker",
        "PARITY_SCENARIO:single_turn_text report",
        "completed",
    );
    team.check("", "true");
    team.finish("/teamwork Verified");
    exit(team.cli);
}

/// The todo list of a member is its own. It was written to the file of the project,
/// where it stayed and showed as the list of the user after a restart.
#[test]
fn the_todo_list_of_a_member_stays_in_its_session() {
    const DOING: &str = "Verifying wrap.py";
    let env = TestEnv::new_mock("member-contract-todos");
    let root = env.workspace_root().to_path_buf();
    let mut team = Team::start(env, "swarm", "PARITY_SCENARIO:single_turn_text start");
    let todos = json!([
        {"content": "Verify wrap.py", "status": "in_progress", "activeForm": DOING},
        {"content": "Report", "status": "pending", "activeForm": "Reporting"}
    ]);
    let list = json!([{"id": "todo", "name": "TodoWrite", "input": {"todos": todos}}]);
    let list = team.env.tool_batch_prompt(&list);
    team.add("builder", "worker", &list, "completed");
    // The member got its list back as the result of the call.
    let told = team.env.captured_message_bodies().join("");
    assert!(told.contains(DOING), "{told}");

    let mut team = team.killed_and_resumed();
    team.turn("PARITY_SCENARIO:single_turn_text again");
    let screen = team.cli.render(common::screen_contents);
    assert!(!screen.contains(DOING), "{screen}");
    assert!(!root.join(".sudocode-todos.json").exists());
    exit(team.cli);
}

#[test]
fn a_swarm_member_receives_the_request() {
    let env = TestEnv::new_mock("member-contract-swarm");
    let mut team = Team::start(
        env,
        "swarm",
        "PARITY_SCENARIO:single_turn_text SPLIT_THE_PARSER",
    );
    team.add(
        "builder",
        "worker",
        "PARITY_SCENARIO:single_turn_text BUILD_IT",
        "completed",
    );
    assert!(brief(&team, "BUILD_IT").contains("SPLIT_THE_PARSER"));
    exit(team.cli);
}

/// `echo` succeeds after a failed test, so exit code 0 says nothing here.
#[test]
fn a_check_that_hides_its_exit_code_is_no_evidence() {
    let env = TestEnv::new_mock("member-contract-hidden");
    let mut team = Team::start(env, "swarm", "PARITY_SCENARIO:single_turn_text start");
    let report = "PARITY_SCENARIO:single_turn_text report";
    team.add("builder", "worker", report, "completed");
    team.check("", "false; echo exit=$?");
    team.finish("reported no failure");
    let bodies = team.env.captured_message_bodies();
    for part in [
        "can hide a failure: a later command",
        "Next, add this check again under the same name",
    ] {
        assert!(bodies.join("").contains(part), "{part}");
    }

    // A shell that is not installed is not offered.
    let shells = if cfg!(windows) {
        ["pwsh.exe", "powershell.exe"]
    } else {
        ["pwsh", "powershell"]
    };
    let installed = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .any(|dir| shells.iter().any(|shell| dir.join(shell).is_file()));
    let tools = bodies
        .iter()
        .find(|body| body.contains("Run the required foreground checks"))
        .and_then(|body| serde_json::from_str::<Value>(body).ok())
        .unwrap()["tools"]
        .to_string();
    assert!(tools.contains("\"bash\""), "{tools}");
    assert_eq!(tools.contains("\"PowerShell\""), installed);

    team.call(
        &json!({"action": "kill", "name": "verify"}),
        "Retired member",
    );
    team.check("-again", "true");
    team.finish("/swarm Verified");
    exit(team.cli);
}

/// A reviewer has no shell, so it cannot ask Git what changed.
#[test]
fn a_reviewer_receives_the_changes_it_judges() {
    let env = TestEnv::new_mock("member-contract-diff");
    sh(
        env.workspace_root(),
        "printf 'OLD_LINE\\n' > a.txt; printf 'x\\n' > notes.txt; git init -q; git add a.txt notes.txt
         printf 'tool-batch-*\\nconfig-home\\n.nexus\\n' > .git/info/exclude; printf 'UNTRACKED_TEXT\\n' > conftest.py
         git -c user.name=t -c user.email=t@example.org -c commit.gpgsign=false commit -qm base
         printf 'MY_PRIVATE_NOTE\\n' > notes.txt
         mkdir -p .sandbox-home/.npm .sandbox-tmp .sudocode
         for n in $(seq 30); do touch .sandbox-home/.npm/$n .sandbox-tmp/$n .sudocode/$n.plan.md; done
         touch .sudocode/project.md .sandbox-home/.profile",
    );
    let mut team = Team::start(
        env,
        "teamwork",
        "PARITY_SCENARIO:single_turn_text SPLIT_THE_PARSER",
    );
    let work = team.env.tool_batch_prompt(&json!([
        {"id": "r", "name": "read_file", "input": {"path": "a.txt"}},
        {"id": "w", "name": "write_file", "input": {"path": "a.txt", "content": "NEW_LINE\n"}},
        {"id": "n", "name": "write_file", "input": {"path": "new.txt", "content": "n"}}
    ]));
    team.add("builder", "worker", &work, "completed");
    team.add(
        "review",
        "reviewer",
        &format!("REVIEW_IT {APPROVE}"),
        "completed",
    );
    let reviewer = brief(&team, "REVIEW_IT");
    for part in [
        "-OLD_LINE",
        "+NEW_LINE",
        "notes.txt",
        "not run commands",
        "no diff here, so read them: [\\\"new.txt\\\"]",
        // Not the files that Sudo Code itself keeps in the workspace.
        "which can be older than this task (3): [\\\".sandbox-home/.profile\\\",\\\".sudocode/project.md\\\",\\\"conftest.py\\\"]",
        "Files that Git ignores are not in this list.",
        ".sandbox-home and .sandbox-tmp, which can influence the checks too",
    ] {
        assert!(reviewer.contains(part), "{part}: {reviewer}");
    }
    assert!(!reviewer.contains("UNTRACKED_TEXT"), "{reviewer}");
    // Other work can be the user's own.
    assert!(!reviewer.contains("MY_PRIVATE_NOTE"), "{reviewer}");
    // Every tool of a member is loaded, so a search only names ones it lacks.
    let request = team
        .env
        .captured_message_bodies()
        .into_iter()
        .find(|body| body.contains("REVIEW_IT") && body.contains(CONTRACT))
        .and_then(|body| serde_json::from_str::<Value>(&body).ok())
        .unwrap();
    let tools = request["tools"].to_string();
    assert!(tools.contains("\"read_file\""), "{tools}");
    assert!(!tools.contains("\"ToolSearch\""), "{tools}");
    exit(team.cli);
}

/// The coordinator can ask for a member that started since it last looked.
#[test]
fn waking_a_working_member_reports_its_state() {
    let env = TestEnv::new_mock("member-contract-wake");
    let mut team = Team::start(env, "swarm", "PARITY_SCENARIO:single_turn_text start");
    let root = team.env.workspace_root().to_path_buf();
    let slow = team.runs("touch working; until [ -e release ]; do sleep 0.05; done");
    team.submit(&json!({"action": "add", "name": "slow", "role": "worker", "brief": slow}));
    wait_for(&root.join("working"));
    let agent = team.member("slow")["agent_id"].clone();
    team.turn("PARITY_SCENARIO:single_turn_text settle");
    team.submit(&json!({"action": "wake", "name": "slow"}));
    team.expect("status.*working", "wake result");
    assert_eq!(team.member("slow")["agent_id"], agent);
    std::fs::write(root.join("release"), "").unwrap();
    team.expect("Sub-agent worker slow: completed", "worker result");
    let bodies = team.env.captured_message_bodies().join("");
    assert!(!bodies.contains("no pending wake"));
    exit(team.cli);
}

/// Looking at the work through a pipe takes nothing from the required checks.
#[test]
fn a_required_check_can_start_with_cd_and_stand_beside_others() {
    let env = TestEnv::new_mock("member-contract-cd");
    let mut team = Team::start(env, "teamwork", "PARITY_SCENARIO:single_turn_text start");
    let required = "cd . && test -d .";
    revise(
        &mut team,
        &format!("Run `{required}`."),
        "Required checks . `cd",
    );
    let report = "PARITY_SCENARIO:single_turn_text report";
    team.add("builder", "worker", report, "completed");
    team.add("review", "reviewer", APPROVE, "completed");
    let failing = team.runs("false");
    team.add("verify", "verifier", &failing, "completed");
    team.finish("reported no failure");
    let results = team.env.captured_message_bodies().join("");
    let advice = "return it to its worker, then add this check again under the same name";
    assert!(results.contains(advice), "{results}");
    let brief = team.env.tool_batch_prompt(&json!([
        {"id": "look", "name": "bash", "input": {"command": "test -d / | head -3"}},
        {"id": "run", "name": "bash", "input": {"command": required}}
    ]));
    team.add("verify", "verifier", &brief, "completed");
    team.finish("/teamwork Verified");
    let evidence = "`test -d .` · Can hide a failure, so not counted: `test -d / | head -3`.";
    assert_eq!(team.member("verify")["evidence"], evidence);
    exit(team.cli);
}

/// The advice after a failed check has to work.
#[test]
fn returned_work_is_checked_under_a_new_name() {
    let env = TestEnv::new_mock("member-contract-return");
    let mut team = Team::start(env, "teamwork", "PARITY_SCENARIO:single_turn_text start");
    let write = team.env.tool_batch_prompt(&json!([
        {"id": "w", "name": "write_file", "input": {"path": "a.txt", "content": "a"}}
    ]));
    team.add("builder", "worker", &write, "completed");
    team.check("", "test -f b.txt");
    team.finish("reported no failure");
    let correction = team.env.tool_batch_prompt(&json!([
        {"id": "r", "name": "read_file", "input": {"path": "a.txt"}},
        {"id": "w", "name": "write_file", "input": {"path": "a.txt", "content": "b"}}
    ]));
    // A delivery without a change leaves the failed check open.
    for (suffix, reason, shown) in [
        (
            "-unchanged",
            "PARITY_SCENARIO:single_turn_text report",
            "reported no failure",
        ),
        ("-again", correction.as_str(), "/teamwork Verified"),
    ] {
        team.call(
            &json!({"action": "return", "name": "builder", "reason": reason, "scope": ["a.txt"]}),
            "Sub-agent return worker builder: completed",
        );
        team.check(suffix, "test -f a.txt");
        team.finish(shown);
    }
    exit(team.cli);
}

fn wait_for_flag(flag: &(std::sync::Mutex<bool>, std::sync::Condvar), label: &str) {
    let (lock, cv) = flag;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    let mut ready = lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    while !*ready {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        assert!(!remaining.is_zero(), "timed out waiting for {label}");
        ready = cv
            .wait_timeout(ready, remaining)
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .0;
    }
}

fn server_member_reply(
    messages: &str,
    server_up: &std::path::Path,
    bg_failed: &(std::sync::Mutex<bool>, std::sync::Condvar),
    first_step: &std::sync::atomic::AtomicUsize,
    second_step: &std::sync::atomic::AtomicUsize,
) -> Value {
    use std::sync::atomic::Ordering;
    let tool_use = |id: &str, name: &str, input: &Value| json!({"type": "tool_use", "id": id, "name": name, "input": input});
    let text = |reply: &str| json!({"type": "text", "text": reply});
    if messages.contains("FIRST_CHECK") {
        return match first_step.fetch_add(1, Ordering::SeqCst) {
            0 => tool_use(
                "bg-fail",
                "bash",
                &json!({"command": "exit 3", "run_in_background": true}),
            ),
            1 => {
                wait_for_flag(bg_failed, "background exit 3 notification");
                tool_use("ok-dir", "bash", &json!({"command": "test -d ."}))
            }
            _ => text("FIRST_DONE"),
        };
    }
    if messages.contains("SECOND_CHECK") {
        return match second_step.fetch_add(1, Ordering::SeqCst) {
            0 => tool_use(
                "bg-srv",
                "bash",
                &json!({
                    "command": "touch server_up; until [ -e release ]; do sleep 0.05; done",
                    "run_in_background": true
                }),
            ),
            1 => {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
                while !server_up.exists() {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "timed out waiting for server_up"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                tool_use("srv-check", "bash", &json!({"command": "test -d ."}))
            }
            _ => text("SECOND_DONE"),
        };
    }
    text("WORKER_DONE")
}

fn server_verifier_capture(
    server_up: std::path::PathBuf,
    bg_failed: std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
) -> CaptureServer {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let tool_use = |id: &str, name: &str, input: &Value| json!({"type": "tool_use", "id": id, "name": name, "input": input});
    let text = |reply: &str| json!({"type": "text", "text": reply});
    let sent_worker = AtomicBool::new(false);
    let sent_first = AtomicBool::new(false);
    let sent_fin1 = AtomicBool::new(false);
    let sent_kill = AtomicBool::new(false);
    let sent_second = AtomicBool::new(false);
    let sent_fin2 = AtomicBool::new(false);
    let first_step = AtomicUsize::new(0);
    let second_step = AtomicUsize::new(0);

    CaptureServer::new(Box::new(move |request, _| {
        let is_coordinator = request["tools"].to_string().contains("\"swarm\"");
        let messages = request["messages"].to_string();
        if !is_coordinator {
            return server_member_reply(
                &messages,
                &server_up,
                &bg_failed,
                &first_step,
                &second_step,
            );
        }
        if !sent_worker.swap(true, Ordering::SeqCst) {
            return tool_use(
                "add-w",
                "swarm",
                &json!({"action": "add", "name": "builder", "role": "worker", "brief": "WORK_IT"}),
            );
        }
        if messages.contains("WORKER_DONE") && !sent_first.swap(true, Ordering::SeqCst) {
            return tool_use(
                "add-f",
                "swarm",
                &json!({"action": "add", "name": "first", "role": "verifier", "brief": "FIRST_CHECK"}),
            );
        }
        if messages.contains("FIRST_DONE") && !sent_fin1.swap(true, Ordering::SeqCst) {
            return tool_use("fin-1", "swarm", &json!({"action": "finish"}));
        }
        if sent_fin1.load(Ordering::SeqCst)
            && messages.contains("failed in the background")
            && !sent_kill.swap(true, Ordering::SeqCst)
        {
            return tool_use(
                "kill-f",
                "swarm",
                &json!({"action": "kill", "name": "first"}),
            );
        }
        if sent_kill.load(Ordering::SeqCst)
            && messages.contains("Retired member")
            && !sent_second.swap(true, Ordering::SeqCst)
        {
            return tool_use(
                "add-s",
                "swarm",
                &json!({"action": "add", "name": "second", "role": "verifier", "brief": "SECOND_CHECK"}),
            );
        }
        if messages.contains("SECOND_DONE") && !sent_fin2.swap(true, Ordering::SeqCst) {
            return tool_use("fin-2", "swarm", &json!({"action": "finish"}));
        }
        if sent_fin2.load(Ordering::SeqCst) && messages.contains("\"tool_use_id\":\"fin-2\"") {
            return text("SERVER_VERIFY_DONE");
        }
        text("COORDINATOR_WAITING")
    }))
}

/// A server has to stay up while another command checks it.
#[test]
fn a_verifier_can_check_a_server_that_it_started() {
    struct NotifyOnDrop(std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>);
    impl Drop for NotifyOnDrop {
        fn drop(&mut self) {
            let (lock, cv) = &*self.0;
            *lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
            cv.notify_all();
        }
    }
    struct ReleaseOnDrop(std::path::PathBuf);
    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            let _ = std::fs::write(self.0.join("release"), "");
        }
    }

    let env = TestEnv::new_mock("member-contract-server");
    let root = env.workspace_root().to_path_buf();
    let server_up = root.join("server_up");
    let bg_failed = std::sync::Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let _release = ReleaseOnDrop(root.clone());
    let capture = server_verifier_capture(server_up.clone(), std::sync::Arc::clone(&bg_failed));
    // Declare after `capture` so `_notify` unblocks `wait_for_flag` before
    // `CaptureServer::drop` joins `worker`.
    let _notify = NotifyOnDrop(std::sync::Arc::clone(&bg_failed));
    capture.configure_env(env.config_home());

    let mut cli = spawn(&env, &[]);
    cli.send("/swarm START_SWARM\r").unwrap();
    // Wait until BackgroundShell::monitor has recorded exit 3 and emitted its
    // update before allowing `first` to run `ok-dir` and complete verification.
    cli.expect(r#"Background task "exit 3" failed \(exit 3\)"#)
        .unwrap_or_else(|error| panic!("{error:?}\n{}", cli.render(common::screen_contents)));
    {
        let (lock, cv) = &*bg_failed;
        *lock.lock().unwrap() = true;
        cv.notify_all();
    }
    cli.expect("SERVER_VERIFY_DONE")
        .unwrap_or_else(|error| panic!("{error:?}\n{}", cli.render(common::screen_contents)));
    let joined: String = capture
        .bodies()
        .into_iter()
        .map(|body| body.to_string())
        .collect();
    assert!(
        joined.contains("failed in the background"),
        "first verifier background exit 3 must be reported:\n{joined}"
    );
    assert!(
        joined.contains("/swarm Verified"),
        "second verifier with live server must verify:\n{joined}"
    );
    assert!(server_up.exists(), "background server must have started");
    let sessions = env.workspace_root().join(".scode/sessions");
    let tasks_path = common::find_session_transcript(&sessions)
        .unwrap()
        .with_extension("tasks.json");
    let state: Value = serde_json::from_slice(&std::fs::read(tasks_path).unwrap()).unwrap();
    assert_eq!(
        state["collaboration"]["members"]["second"]["evidence"],
        json!("`test -d .`")
    );
    std::fs::write(root.join("release"), "").unwrap();
    exit(cli);
}

/// A verifier that inspects with a passing command and reports failure must not
/// count as passing evidence.
#[test]
fn a_verifier_that_reports_failure_gives_no_evidence() {
    let env = TestEnv::new_mock("member-contract-rejected");
    let tool_use = |id: &str, name: &str, input: &Value| json!({"type": "tool_use", "id": id, "name": name, "input": input});
    let text = |reply: &str| json!({"type": "text", "text": reply});
    let capture = CaptureServer::new(Box::new(move |request, _| {
        let is_coordinator = request["tools"].to_string().contains("\"swarm\"");
        let messages = request["messages"].to_string();
        if !is_coordinator {
            if messages.contains("REJECT_CHECK") {
                let ran = messages.matches("\"tool_result\"").count();
                return if ran == 0 {
                    tool_use("ls", "bash", &json!({"command": "ls"}))
                } else {
                    text("VERIFICATION_FAILED: output does not match the specification")
                };
            }
            return text("WORKER_DONE");
        }
        let results = messages.matches("\"tool_result\"").count();
        if !messages.contains("WORK_IT") {
            return tool_use(
                "w",
                "swarm",
                &json!({"action": "add", "name": "builder", "role": "worker", "brief": "WORK_IT"}),
            );
        }
        if messages.contains("WORKER_DONE") && !messages.contains("REJECT_CHECK") {
            return tool_use(
                "v",
                "swarm",
                &json!({"action": "add", "name": "verify", "role": "verifier", "brief": "REJECT_CHECK"}),
            );
        }
        if messages.contains("VERIFICATION_FAILED") && !messages.contains("\"action\":\"finish\"") {
            return tool_use("f", "swarm", &json!({"action": "finish"}));
        }
        if messages.contains("\"action\":\"finish\"") && results >= 3 {
            return text("FINISH_SETTLED");
        }
        text("COORDINATOR_WAITING")
    }));
    capture.configure_env(env.config_home());
    let mut cli = spawn(&env, &[]);
    cli.send("/swarm START_SWARM\r").unwrap();
    cli.expect("FINISH_SETTLED").unwrap();
    let joined: String = capture
        .bodies()
        .into_iter()
        .map(|body| body.to_string())
        .collect();
    assert!(
        joined.contains("Verifier verify has open findings on all deliverables. Return the work"),
        "{joined}"
    );
    assert!(
        joined.contains("the verifier reported a failure"),
        "{joined}"
    );
    assert!(!joined.contains("a shell call did not end"), "{joined}");
    let sessions = env.workspace_root().join(".scode/sessions");
    let tasks_path = common::find_session_transcript(&sessions)
        .unwrap()
        .with_extension("tasks.json");
    let state: Value = serde_json::from_slice(&std::fs::read(tasks_path).unwrap()).unwrap();
    assert!(state["collaboration"]["members"]["verify"]["evidence"].is_null());
    exit(cli);
}

/// An early readiness probe that fails before the target is ready does not
/// poison the check when the verifier re-runs the exact same foreground command
/// and it passes.
#[test]
fn a_retried_foreground_check_counts_by_its_latest_run() {
    let env = TestEnv::new_mock("member-contract-retry-probe");
    let mut team = Team::start(env, "swarm", "PARITY_SCENARIO:single_turn_text start");
    team.add(
        "builder",
        "worker",
        "PARITY_SCENARIO:single_turn_text report",
        "completed",
    );
    let check =
        |id: &str, command: &str| json!({"id": id, "name": "bash", "input": {"command": command}});
    let probe_and_retry = team.env.tool_batch_prompt(&json!([
        check("early", "test -f ready"),
        check("prepare", "touch ready"),
        check("ready", "test -f ready"),
    ]));
    team.add("verify", "verifier", &probe_and_retry, "completed");
    team.finish("/swarm Verified");
    assert_eq!(
        team.member("verify")["evidence"],
        "`test -f ready`, `touch ready`"
    );
    exit(team.cli);
}

/// Unapproved `PowerShell` calls cannot bypass `shell_check` to count as proof.
#[test]
fn unapproved_powershell_check_is_no_evidence() {
    let env = TestEnv::new_mock("member-contract-powershell");
    let path_env = {
        let path_env = std::env::var_os("PATH").unwrap_or_default();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let bin = env.config_home().join("pwsh-bin");
            std::fs::create_dir_all(&bin).unwrap();
            let stub = bin.join("pwsh");
            std::fs::write(&stub, "#!/bin/sh\nprintf 'ok\\n'\n").unwrap();
            std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
            let mut paths = vec![bin];
            paths.extend(std::env::split_paths(&path_env));
            std::env::join_paths(paths).unwrap()
        }
        #[cfg(not(unix))]
        {
            path_env
        }
    };
    let mut cli = env.spawn_with_env(
        &["--permission-mode", "danger-full-access"],
        &[
            ("SUDOCODE_EXPERIMENT_TEAMWORK", "1"),
            ("SUDOCODE_EXPERIMENT_SWARM", "1"),
            ("PATH", path_env.to_str().unwrap()),
        ],
    );
    let timeout = std::time::Duration::from_secs(20);
    cli.set_default_timeout(timeout);
    common::expect_input_line_cleared(&cli, timeout, "ready");
    let before = common::turn_status_marker(&cli);
    cli.send("/swarm PARITY_SCENARIO:single_turn_text start\r")
        .unwrap();
    common::expect_turn_complete_after(&cli, &before, timeout, "start swarm");

    let ps_check = env.tool_batch_prompt(&json!([
        {"id": "ps", "name": "PowerShell", "input": {"command": "Write-Output ok"}}
    ]));
    for (id, input, expected) in [
        (
            "c1",
            json!({"action": "add", "name": "builder", "role": "worker", "brief": "PARITY_SCENARIO:single_turn_text report"}),
            "Sub-agent worker builder: completed",
        ),
        (
            "c2",
            json!({"action": "add", "name": "verify", "role": "verifier", "brief": ps_check}),
            "Sub-agent verifier verify: completed",
        ),
        ("c3", json!({"action": "finish"}), "reported no failure"),
    ] {
        let prompt = env.tool_batch_prompt(&json!([{"id": id, "name": "swarm", "input": input}]));
        cli.send(&format!("{prompt}\r")).unwrap();
        cli.expect(expected).unwrap();
    }
    let bodies = env.captured_message_bodies().join("");
    assert!(bodies.contains("PowerShell can hide a failure"), "{bodies}");
    exit(cli);
}
