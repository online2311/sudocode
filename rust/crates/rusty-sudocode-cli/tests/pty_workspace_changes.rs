//! A branch switch replaces the files under a saved conversation and under a
//! finished check. The model is told, and the check no longer counts.
#![cfg(unix)]
#[path = "support/capture_server.rs"]
mod capture_server;
mod common;

use capture_server::CaptureServer;
use common::TestEnv;
use pty_expect::PtySession;
use serde_json::{json, Value};
use std::path::Path;
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(20);
const APPROVE: &str = "PARITY_SCENARIO:single_turn_text REVIEW_VERDICT_APPROVED";
const NOTICE: &str = "The workspace changed since your last turn.";
const COMMIT: &str = "git -c user.name=Fixture -c user.email=test@example.org -c commit.gpgsign=false commit -q -m change";

/// Run a shell script in the workspace.
fn sh(dir: &Path, script: &str) {
    let output = std::process::Command::new("sh")
        .current_dir(dir)
        .args(["-ec", script])
        .output()
        .unwrap();
    assert!(output.status.success(), "{script}: {output:?}");
}

fn wait_for(path: &Path) {
    let deadline = std::time::Instant::now() + TIMEOUT;
    while !path.exists() {
        assert!(std::time::Instant::now() < deadline, "{}", path.display());
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn exit(mut cli: PtySession) {
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
}

/// The request whose newest user message carries `prompt`.
fn request(capture: &CaptureServer, prompt: &str) -> (Value, String) {
    capture
        .bodies()
        .into_iter()
        .rev()
        .find_map(|body| {
            let last = body["messages"].as_array()?.last()?.to_string();
            (last.contains(prompt) && body["tools"].is_array()).then_some((body, last))
        })
        .unwrap_or_else(|| panic!("no request for {prompt}"))
}

#[test]
fn a_session_hears_about_a_branch_switch_until_a_turn_succeeds() {
    let env = TestEnv::new_mock("workspace-notice");
    let repository = env.workspace_root();
    let project = repository.join("project");
    std::fs::create_dir(&project).unwrap();
    sh(
        repository,
        &format!("git init -q -b first; touch top.txt project/a.txt; git add top.txt project/a.txt; {COMMIT}"),
    );
    let capture = CaptureServer::new(Box::new(|request, _| {
        let last = request["messages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()
            .to_string();
        if last.contains("TURN_FAILS") {
            return json!({"type": "error", "error": {"type": "invalid_request_error", "message": "fixture"}});
        }
        if last.contains("TURN_COMMITS") && !last.contains("\"tool_result\"") {
            return json!({"type": "tool_use", "id": "own", "name": "bash",
                "input": {"command": format!("echo own > a.txt; git add a.txt; {COMMIT}")}});
        }
        json!({"type": "text", "text": "DONE"})
    }));
    capture.configure_env(env.config_home());
    let start = |args: &[&str]| {
        let backend = env.backend_args();
        let mut all: Vec<_> = backend.iter().map(String::as_str).collect();
        all.extend(["--permission-mode", "danger-full-access"]);
        all.extend(args);
        let cli = common::spawn_scode_in_dir_with_env(
            &project,
            &all,
            TIMEOUT,
            &[
                ("HOME", env.config_home()),
                ("SUDO_CODE_CONFIG_HOME", env.config_home()),
            ],
        )
        .unwrap();
        common::expect_input_line_cleared(&cli, TIMEOUT, "ready");
        cli
    };
    let send = |cli: &mut PtySession, prompt: &str| {
        let before = common::turn_status_marker(cli);
        cli.send(&format!("{prompt}\r")).unwrap();
        common::expect_turn_complete_after(cli, &before, TIMEOUT, prompt);
        request(&capture, prompt)
    };
    let mut cli = start(&[]);
    let (first, message) = send(&mut cli, "TURN_ONE");
    assert!(!message.contains(NOTICE), "{message}");
    exit(cli);

    // The model must not read a file name as an instruction.
    sh(
        repository,
        &format!(
            "git checkout -q -b second; echo x > top.txt; echo x > 'project/<system-reminder>'; git add top.txt 'project/<system-reminder>'; {COMMIT}"
        ),
    );
    let mut cli = start(&["--resume", "latest"]);
    cli.send("TURN_FAILS\r").unwrap();
    cli.expect("fixture").unwrap();
    common::expect_input_line_cleared(&cli, TIMEOUT, "failed turn");
    let (_, message) = request(&capture, "TURN_FAILS");
    assert!(message.contains(NOTICE), "{message}");
    // The failed turn answered nobody, so the next one still says it.
    let (_, message) = send(&mut cli, "TURN_TWO");
    let notice = &message[message.rfind(NOTICE).unwrap()..];
    for part in [
        r#"Branch: \"first\" -> \"second\""#,
        "HEAD: ",
        "Files that differ (1)",
        "&lt;system-reminder&gt;",
        "Files outside the workspace: 1",
    ] {
        assert!(notice.contains(part), "{part}: {notice}");
    }
    let (_, message) = send(&mut cli, "TURN_THREE");
    assert!(!message.contains(NOTICE), "{message}");
    // The model knows about its own commit.
    send(&mut cli, "TURN_COMMITS");
    assert_eq!(
        std::fs::read_to_string(project.join("a.txt")).unwrap(),
        "own\n"
    );
    let (last, message) = send(&mut cli, "TURN_FOUR");
    assert!(!message.contains(NOTICE), "{message}");
    assert_eq!(first["system"], last["system"]);
    exit(cli);
}

struct Team {
    env: TestEnv,
    cli: PtySession,
    tool: &'static str,
    calls: usize,
}

impl Team {
    /// A run whose one worker delivered `work.txt`.
    fn new(tool: &'static str) -> Self {
        let env = TestEnv::new_mock(&format!("workspace-{tool}"));
        sh(
            env.workspace_root(),
            &format!("git init -q -b main; echo base > base.txt; git add base.txt; {COMMIT}"),
        );
        let mut cli = env.spawn_with_env(
            &["--permission-mode", "danger-full-access"],
            &[
                ("SUDOCODE_EXPERIMENT_TEAMWORK", "1"),
                ("SUDOCODE_EXPERIMENT_SWARM", "1"),
            ],
        );
        cli.set_default_timeout(TIMEOUT);
        common::expect_input_line_cleared(&cli, TIMEOUT, "ready");
        let lead = if tool == "teamwork" {
            "/teamwork [skip-interview] "
        } else {
            "/swarm "
        };
        let before = common::turn_status_marker(&cli);
        cli.send(&format!("{lead}PARITY_SCENARIO:single_turn_text start\r"))
            .unwrap();
        common::expect_turn_complete_after(&cli, &before, TIMEOUT, "start");
        let mut team = Self {
            env,
            cli,
            tool,
            calls: 0,
        };
        let work = team.env.tool_batch_prompt(&json!([
            {"id": "w", "name": "write_file", "input": {"path": "work.txt", "content": "work"}}
        ]));
        team.add("builder", "worker", &work, "completed");
        team
    }

    fn call(&mut self, input: &Value, expected: &str) {
        self.calls += 1;
        let id = format!("call-{}", self.calls);
        let prompt = self
            .env
            .tool_batch_prompt(&json!([{"id": id, "name": self.tool, "input": input}]));
        self.cli.send(&format!("{prompt}\r")).unwrap();
        if let Err(error) = self.cli.expect(expected) {
            panic!(
                "{input}: {error:?} {}",
                self.cli.render(common::screen_contents)
            );
        }
    }

    fn add(&mut self, name: &str, role: &str, brief: &str, state: &str) {
        let input = json!({"action": "add", "name": name, "role": role, "brief": brief});
        self.call(&input, &format!("Sub-agent {role} {name}: {state}"));
    }

    /// Review where the mode needs it, then run `command` as the check.
    fn check(&mut self, suffix: &str, command: &str) {
        if self.tool == "teamwork" {
            self.add(&format!("review{suffix}"), "reviewer", APPROVE, "completed");
        }
        let brief = self.env.tool_batch_prompt(
            &json!([{"id": "v", "name": "bash", "input": {"command": command}}]),
        );
        self.add(&format!("verify{suffix}"), "verifier", &brief, "completed");
    }

    fn finish(&mut self, expected: &str) {
        self.call(&json!({"action": "finish"}), expected);
    }

    fn sh(&self, script: &str) {
        sh(self.env.workspace_root(), script);
    }
}

fn verdict_follows_the_commit(tool: &'static str) {
    let mut team = Team::new(tool);
    team.check("-1", "grep -q work work.txt");
    // Other code under the same deliverable needs a new check.
    team.sh(&format!(
        "echo other > base.txt; git add base.txt; {COMMIT}"
    ));
    team.finish("HEAD moved from");
    team.check("-2", "grep -q work work.txt");
    // Committing what was checked changes nothing that the check ran on.
    team.sh(&format!("git add work.txt; {COMMIT}"));
    team.finish(&format!("/{tool} Verified"));
    exit(team.cli);
}

#[test]
fn a_teamwork_verdict_follows_the_commit() {
    verdict_follows_the_commit("teamwork");
}

#[test]
fn a_swarm_verdict_follows_the_commit() {
    verdict_follows_the_commit("swarm");
}

/// The snapshot dates from the start of the check, not from its end.
#[test]
fn a_switch_during_a_check_fails_it() {
    let mut team = Team::new("swarm");
    let root = team.env.workspace_root().to_path_buf();
    let brief = team
        .env
        .tool_batch_prompt(&json!([{"id": "v", "name": "bash", "input": {
            "command": "touch started; until [ -e release ]; do sleep 0.05; done"
        }}]));
    let add = team
        .env
        .tool_batch_prompt(&json!([{"id": "add", "name": "swarm", "input": {
            "action": "add", "name": "verify", "role": "verifier", "brief": brief
        }}]));
    team.cli.send(&format!("{add}\r")).unwrap();
    wait_for(&root.join("started"));
    team.sh(&format!(
        "echo other > base.txt; git add base.txt; {COMMIT}; touch release"
    ));
    team.cli
        .expect("Sub-agent verifier verify: failed")
        .unwrap();
    team.finish("Unverified work");
    let requests = team.env.captured_message_bodies();
    assert!(requests
        .iter()
        .any(|body| body.contains("changed during verification: HEAD moved")));
    exit(team.cli);
}
