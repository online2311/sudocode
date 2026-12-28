//! A run whose process was killed continues, but never repeats work by itself.
mod common;
#[path = "support/team.rs"]
mod team;

use common::TestEnv;
use serde_json::json;
use team::{exit, spawn, wait_for, Team, APPROVE};

const GUIDANCE: &str = "The process of the members marked interrupted ended.";

struct ReleaseOnDrop(std::path::PathBuf);

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::write(self.0.join("release"), "");
    }
}

fn block(marker: &str) -> String {
    format!("touch {marker}; until [ -e release ]; do sleep 0.05; done")
}

fn continues_after_a_crash(tool: &'static str) {
    let env = TestEnv::new_mock(&format!("interrupted-{tool}"));
    let root = env.workspace_root().to_path_buf();
    let mut team = Team::start(env, tool, "PARITY_SCENARIO:single_turn_text start");
    let _release = ReleaseOnDrop(root.clone());
    let work = team.env.tool_batch_prompt(&json!([
        {"id": "half", "name": "write_file", "input": {"path": "part.txt", "content": "half"}},
        {"id": "wait", "name": "bash", "input": {"command": block("working")}}
    ]));
    team.submit(&json!({"action": "add", "name": "builder", "files": ["part.txt"], "brief": work}));
    wait_for(&root.join("working"));
    team.submit(&json!({
        "action": "add", "name": "later", "depends_on": ["builder"],
        "brief": "PARITY_SCENARIO:single_turn_text REVIEW_VERDICT_APPROVED"
    }));
    // The screen also says "queued" for input that waits for the turn.
    team.wait_for_status("later", "queued");

    team = team.killed_and_resumed();
    team.cli.send(&format!("/{tool} status\r")).unwrap();
    team.expect(
        &format!(
            "The process that ran the active members ended. Use /{tool} resume to continue without them, or /{tool} stop."
        ),
        "retired owner status notice",
    );
    team.turn(&format!("/{tool} resume"));
    let builder = team.member("builder");
    assert_eq!(builder["status"], "failed", "{builder:#}");
    assert_eq!(builder["reason"], "interrupted");
    assert_eq!(team.member("later")["status"], "blocked");
    let request = team.env.captured_message_bodies().pop().unwrap();
    assert!(request.contains(GUIDANCE), "{request}");
    assert!(request.contains("part.txt"), "{request}");

    let redo = team.env.tool_batch_prompt(&json!([
        {"id": "look", "name": "read_file", "input": {"path": "part.txt"}},
        {"id": "whole", "name": "write_file", "input": {"path": "part.txt", "content": "whole"}}
    ]));
    team.call(
        &json!({"action": "return", "name": "builder", "reason": redo, "scope": ["part.txt"]}),
        "Sub-agent return worker builder: completed",
    );
    team.expect("Sub-agent worker later: completed", "later runs");
    assert!(team
        .env
        .captured_message_bodies()
        .iter()
        .any(|body| body.contains("Your earlier attempt was interrupted.")));

    // An interrupted check must not run again before somebody looked.
    if tool == "teamwork" {
        team.add("review", "reviewer", APPROVE, "completed");
    }
    let brief = team.runs(&block("checking"));
    team.submit(&json!({"action": "add", "name": "verify", "role": "verifier", "brief": brief}));
    wait_for(&root.join("checking"));
    std::fs::remove_file(root.join("checking")).unwrap();
    team = team.killed_and_resumed();
    team.turn(&format!("/{tool} resume"));
    team.finish("Unverified work");
    let verify = team.member("verify");
    assert_eq!(verify["status"], "failed", "{verify:#}");
    assert_eq!(verify["generation"], 1);
    assert!(!root.join("checking").exists());

    let brief = team.runs("grep -q whole part.txt");
    if tool == "teamwork" {
        team.add("verify", "verifier", &brief, "completed");
    } else {
        team.call(
            &json!({"action": "kill", "name": "verify"}),
            "Retired member",
        );
        team.add("verify-again", "verifier", &brief, "completed");
    }
    team.finish(&format!("/{tool} Verified"));
    // End the commands that outlived their process.
    std::fs::write(root.join("release"), "").unwrap();
    exit(team.cli);
}

#[test]
fn teamwork_continues_after_a_crash() {
    continues_after_a_crash("teamwork");
}

#[test]
fn swarm_continues_after_a_crash() {
    continues_after_a_crash("swarm");
}

#[test]
fn a_live_run_cannot_be_taken_over() {
    let env = TestEnv::new_mock("interrupted-live");
    let root = env.workspace_root().to_path_buf();
    std::fs::write(
        env.config_home().join("settings.json"),
        r#"{"experimental":{"sharedSessionHistory":true}}"#,
    )
    .unwrap();
    let mut team = Team::start(env, "swarm", "PARITY_SCENARIO:single_turn_text start");
    let _release = ReleaseOnDrop(root.clone());
    let brief = team.runs(&block("working"));
    team.submit(&json!({"action": "add", "name": "builder", "brief": brief}));
    wait_for(&root.join("working"));
    let mut other = spawn(&team.env, &["--resume", "latest"]);
    for cmd in ["/swarm resume", "/swarm stop"] {
        other.send(&format!("{cmd}\r")).unwrap();
        other
            .expect("Another session owns this collaboration")
            .unwrap();
    }
    assert_eq!(team.member("builder")["status"], "working");
    std::fs::write(root.join("release"), "").unwrap();
    team.expect("Sub-agent worker builder: completed", "still running");
    exit(other);
    exit(team.cli);
}

#[test]
fn unverified_owner_blocks_resume_but_allows_stop_and_abandon() {
    let env = TestEnv::new_mock("interrupted-unverified-owner");
    std::fs::write(
        env.config_home().join("settings.json"),
        r#"{"experimental":{"sharedSessionHistory":true}}"#,
    )
    .unwrap();
    let mut cli = spawn(&env, &[]);
    cli.send("/teamwork [skip-interview] --peer ghost report\r")
        .unwrap();
    cli.expect("Peer event sent").unwrap();
    exit(cli);

    let sessions = env.workspace_root().join(".scode/sessions");
    let tasks = common::find_session_transcript(&sessions)
        .unwrap()
        .with_extension("tasks.json");
    let set_unverified_owner = |id: &str| {
        let mut state: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&tasks).unwrap()).unwrap();
        state["collaboration"]["owner"] = json!({
            "kind": "unverified_instance",
            "id": id,
        });
        std::fs::write(&tasks, serde_json::to_vec(&state).unwrap()).unwrap();
    };
    set_unverified_owner("00000000-0000-4000-8000-000000000091");

    let mut reconnected = spawn(&env, &["--resume", "latest"]);
    reconnected.send("/teamwork resume\r").unwrap();
    reconnected
        .expect("Another session owns this collaboration or its execution is unconfirmed")
        .unwrap();
    reconnected.send("/teamwork stop\r").unwrap();
    reconnected
        .expect("Use /teamwork abandon to release")
        .unwrap();
    exit(reconnected);

    set_unverified_owner("00000000-0000-4000-8000-000000000092");
    let mut reconnected_again = spawn(&env, &["--resume", "latest"]);
    reconnected_again.send("/teamwork abandon\r").unwrap();
    reconnected_again.expect("Cancelled").unwrap();
    exit(reconnected_again);
}

#[test]
fn idle_swarm_rejects_abandon_without_claiming_owner_and_hints_resume() {
    let env = TestEnv::new_mock("interrupted-idle-swarm");
    let team = Team::start(env, "swarm", "PARITY_SCENARIO:single_turn_text start");
    exit(team.cli);

    let sessions = team.env.workspace_root().join(".scode/sessions");
    let tasks = common::find_session_transcript(&sessions)
        .unwrap()
        .with_extension("tasks.json");
    let read_owner = || -> serde_json::Value {
        let state: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&tasks).unwrap()).unwrap();
        state["collaboration"]["owner"].clone()
    };
    let owner_before = read_owner();

    let mut resumed = spawn(&team.env, &["--resume", "latest"]);
    resumed.send("/swarm abandon\r").unwrap();
    resumed.expect("Use /teamwork abandon").unwrap();
    common::expect_input_line_cleared(&resumed, team.env.timeout(), "after abandon refusal");
    assert_eq!(
        read_owner(),
        owner_before,
        "rejected /swarm abandon must not claim execution ownership"
    );

    resumed.send("/swarm status\r").unwrap();
    resumed.expect("/swarm resume").unwrap();
    common::expect_input_line_cleared(&resumed, team.env.timeout(), "after status hint");

    let status_tool = team
        .env
        .tool_batch_prompt(&json!([{"id": "st", "name": "swarm", "input": {"action": "status"}}]));
    let before = common::turn_status_marker(&resumed);
    resumed.send(&format!("{status_tool}\r")).unwrap();
    common::expect_turn_complete_after(&resumed, &before, team.env.timeout(), "unclaimed tool");
    let bodies = team.env.captured_message_bodies().join("\n");
    assert!(
        bodies.contains("Resume this collaboration to claim its execution"),
        "unclaimed swarm tool call must ask for resume:\n{bodies}"
    );

    // Explicit `/swarm resume` claims ownership so coordinator tool calls work again.
    let before = common::turn_status_marker(&resumed);
    resumed.send("/swarm resume\r").unwrap();
    common::expect_turn_complete_after(&resumed, &before, team.env.timeout(), "swarm resume");
    let status_tool_2 = team
        .env
        .tool_batch_prompt(&json!([{"id": "st2", "name": "swarm", "input": {"action": "status"}}]));
    let before = common::turn_status_marker(&resumed);
    resumed.send(&format!("{status_tool_2}\r")).unwrap();
    common::expect_turn_complete_after(&resumed, &before, team.env.timeout(), "claimed tool");
    assert!(
        !read_owner().is_null(),
        "explicit /swarm resume must claim ownership"
    );
    exit(resumed);
}

#[cfg(unix)]
struct FifoHold {
    path: std::path::PathBuf,
    writer: Option<std::fs::File>,
}

#[cfg(unix)]
impl FifoHold {
    fn create(path: std::path::PathBuf) -> Self {
        use nix::{sys::stat::Mode, unistd::mkfifo};
        mkfifo(&path, Mode::S_IRUSR | Mode::S_IWUSR).expect("mkfifo hold.fifo");
        Self { path, writer: None }
    }

    fn try_open_writer(&self) -> std::io::Result<std::fs::File> {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(nix::libc::O_NONBLOCK)
            .open(&self.path)
    }

    fn wait_for_reader(&mut self, timeout: std::time::Duration) {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            match self.try_open_writer() {
                Ok(file) => {
                    self.writer = Some(file);
                    return;
                }
                Err(error)
                    if error.raw_os_error() == Some(nix::libc::ENXIO)
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(error) => panic!("reader did not open {}: {error}", self.path.display()),
            }
        }
    }

    fn pulse_writer(&self) {
        if let Ok(file) = self.try_open_writer() {
            drop(file);
        }
    }

    fn release(&mut self) {
        let Some(first) = self.writer.take() else {
            return;
        };
        drop(first);
        // Unblock any follow-up `open(O_RDONLY)` after `FileViews::before` closes.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            self.pulse_writer();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}

#[cfg(unix)]
impl Drop for FifoHold {
    fn drop(&mut self) {
        self.release();
    }
}

#[cfg(unix)]
#[test]
fn stop_holds_stopping_barrier_until_member_child_exits() {
    let env = TestEnv::new_mock("interrupted-stopping-barrier");
    let root = env.workspace_root().to_path_buf();
    let mut fifo = FifoHold::create(root.join("hold.fifo"));
    let mut team = Team::start(env, "swarm", "PARITY_SCENARIO:single_turn_text start");
    team.cli
        .set_default_timeout(common::DEFAULT_TIMEOUT.max(std::time::Duration::from_secs(20)));

    let brief = team.env.tool_batch_prompt(&json!([{
        "id": "hold",
        "name": "read_file",
        "input": {"path": "hold.fifo"}
    }]));
    team.submit(&json!({"action": "add", "name": "builder", "brief": brief}));
    fifo.wait_for_reader(std::time::Duration::from_secs(15));

    // First `/swarm stop` waits COLLABORATION_KILL_WAIT (5s), sees blocked reader
    // thread still pending in global_agent_registry(), and holds the barrier.
    team.cli.send("/swarm stop\r").unwrap();
    team.expect(
        "Some stopped members are still finishing; wait before starting a new run.",
        "first stop barrier",
    );
    assert_eq!(
        team.member("builder")["stopping"],
        true,
        "stopping barrier must remain set while reader is blocked on FIFO"
    );

    // A second `/swarm stop` while FIFO is still held must keep `stopping == true`.
    team.cli.send("/swarm stop\r").unwrap();
    common::expect_input_line_cleared(&team.cli, team.env.timeout(), "second stop");
    assert_eq!(
        team.member("builder")["stopping"],
        true,
        "second /swarm stop must not clear stopping while reader is blocked"
    );

    // Overlapping start is refused while `stopping == true`.
    team.cli.send("/swarm next task\r").unwrap();
    team.expect("still has finishing members", "refused overlapping start");

    // Releasing the writer and pulsing for follow-up opens lets `FileViews::before`
    // and `read_file` both reach EOF without racing `close(fd)`, clearing the barrier.
    drop(fifo.writer.take());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while team.member("builder")["stopping"] == true {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for stopping barrier to clear: {}",
            team.member("builder")
        );
        fifo.pulse_writer();
        std::thread::sleep(std::time::Duration::from_millis(20));
    }

    // Starting a new run now succeeds.
    team.turn("/swarm PARITY_SCENARIO:single_turn_text next");
    let sessions = team.env.workspace_root().join(".scode/sessions");
    let tasks = common::find_session_transcript(&sessions)
        .unwrap()
        .with_extension("tasks.json");
    let state: serde_json::Value = serde_json::from_slice(&std::fs::read(&tasks).unwrap()).unwrap();
    assert_eq!(
        state["collaboration"]["phase"], "Running",
        "{}",
        state["collaboration"]
    );
    exit(team.cli);
}
