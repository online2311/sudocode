#![allow(dead_code)]
//! Drive a `/teamwork` or `/swarm` run through the terminal.
use super::common::{self, TestEnv};
use pty_expect::PtySession;
use serde_json::{json, Value};
use std::path::Path;
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(20);
pub const APPROVE: &str = "PARITY_SCENARIO:single_turn_text REVIEW_VERDICT_APPROVED";

pub struct Team {
    pub env: TestEnv,
    pub cli: PtySession,
    pub tool: &'static str,
    calls: usize,
    /// No turn has ended since the session was opened again.
    resumed: bool,
    /// A turn has ended in this terminal, so its result line shows while none runs.
    ended: bool,
}

pub fn spawn(env: &TestEnv, args: &[&str]) -> PtySession {
    let mut all = vec!["--permission-mode", "danger-full-access"];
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

/// Run a shell script in `dir`.
pub fn sh(dir: &Path, script: &str) {
    let output = std::process::Command::new(common::resolve_sh())
        .current_dir(dir)
        .args(["-ec", script])
        .output()
        .unwrap();
    assert!(output.status.success(), "{script}: {output:?}");
}

pub fn wait_for(path: &Path) {
    let deadline = std::time::Instant::now() + TIMEOUT;
    while !path.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "missing {}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

pub fn saved_run(env: &TestEnv) -> Value {
    saved_run_at(env.workspace_root())
}

/// The same for the workspace at `root`.
pub fn saved_run_at(root: &Path) -> Value {
    let sessions = root.join(".scode/sessions");
    let path = common::find_session_transcript(&sessions)
        .unwrap()
        .with_extension("tasks.json");
    let state: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    state["collaboration"].clone()
}

pub fn exit(mut cli: PtySession) {
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
}

impl Team {
    /// Start a run and wait for the coordinator's first turn.
    pub fn start(env: TestEnv, tool: &'static str, task: &str) -> Self {
        let cli = spawn(&env, &[]);
        let mut team = Self {
            env,
            cli,
            tool,
            calls: 0,
            resumed: false,
            ended: false,
        };
        let lead = if tool == "teamwork" {
            "/teamwork [skip-interview]"
        } else {
            "/swarm"
        };
        team.turn(&format!("{lead} {task}"));
        team
    }

    /// Drive a run in a terminal that is already open.
    pub fn attach(env: TestEnv, mut cli: PtySession, tool: &'static str) -> Self {
        cli.set_default_timeout(TIMEOUT);
        Self {
            env,
            cli,
            tool,
            calls: 0,
            resumed: false,
            ended: false,
        }
    }

    /// Open a saved session again.
    pub fn resume(env: TestEnv, session: &str, tool: &'static str) -> Self {
        let cli = spawn(&env, &["--resume", session]);
        Self {
            resumed: true,
            ..Self::attach(env, cli, tool)
        }
    }

    /// Kill the process, as a crash would, and open the session again.
    pub fn killed_and_resumed(self) -> Self {
        let Self {
            env,
            cli,
            tool,
            calls,
            ..
        } = self;
        drop(cli);
        Self {
            calls,
            ..Self::resume(env, "latest", tool)
        }
    }

    /// Send a line that starts a turn, and wait for its end.
    pub fn turn(&mut self, line: &str) {
        if std::mem::take(&mut self.resumed) {
            // The history can still be painting, and it ends as a turn does.
            common::run_turn(&mut self.cli, line, TIMEOUT, line);
            self.ended = true;
            return;
        }
        if self.ended {
            // The result of a member can have started a turn. Its end is not the
            // end of this one, so wait for it: no result line shows while it runs.
            let idle = |screen: &str| !common::turn_status_identity(screen).is_empty();
            common::expect_screen(&self.cli, idle, TIMEOUT, "the turn before did not end");
        }
        let before = common::turn_status_marker(&self.cli);
        self.cli.send(&format!("{line}\r")).unwrap();
        common::expect_turn_complete_after(&self.cli, &before, TIMEOUT, line);
        self.ended = true;
    }

    pub fn expect(&mut self, expected: &str, context: &str) {
        if let Err(error) = self.cli.expect(expected) {
            panic!(
                "{context}: {error:?} {}",
                self.cli.render(common::screen_contents)
            );
        }
    }

    /// How often the terminal shows `text`, wherever its lines break.
    pub fn shows(&self, text: &str) -> usize {
        let plain = |text: &str| -> String { text.split_whitespace().collect() };
        let screen = plain(&self.cli.render(common::screen_contents));
        screen.matches(&plain(text)).count()
    }

    /// Wait for the notice that nobody is at work because of `reason`.
    pub fn expect_stall(&self, reason: &str) {
        let slash = self.tool;
        let notice =
            format!("/{slash} · nobody is at work · {reason} Use /{slash} resume to continue.");
        let deadline = std::time::Instant::now() + TIMEOUT;
        while self.shows(&notice) == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "missing: {notice}\n{}\n{:#}",
                self.cli.render(common::screen_contents),
                self.run()["requests"]
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn submit(&mut self, input: &Value) {
        self.calls += 1;
        let id = format!("call-{}", self.calls);
        let prompt = self
            .env
            .tool_batch_prompt(&json!([{"id": id, "name": self.tool, "input": input}]));
        self.cli.send(&format!("{prompt}\r")).unwrap();
    }

    pub fn call(&mut self, input: &Value, expected: &str) {
        self.submit(input);
        self.expect(expected, &input.to_string());
    }

    pub fn add(&mut self, name: &str, role: &str, brief: &str, state: &str) {
        let input = json!({"action": "add", "name": name, "role": role, "brief": brief});
        self.call(&input, &format!("Sub-agent {role} {name}: {state}"));
    }

    /// A brief that makes the member run `command`.
    pub fn runs(&self, command: &str) -> String {
        self.env.tool_batch_prompt(
            &json!([{"id": "run", "name": "bash", "input": {"command": command}}]),
        )
    }

    /// Review where the mode needs it, then run `command` as the check.
    pub fn check(&mut self, suffix: &str, command: &str) {
        if self.tool == "teamwork" {
            self.add(&format!("review{suffix}"), "reviewer", APPROVE, "completed");
        }
        let brief = self.runs(command);
        self.add(&format!("verify{suffix}"), "verifier", &brief, "completed");
    }

    pub fn finish(&mut self, expected: &str) {
        self.call(&json!({"action": "finish"}), expected);
    }

    /// The saved run.
    pub fn run(&self) -> Value {
        saved_run(&self.env)
    }

    pub fn wait_for_status(&self, name: &str, status: &str) {
        let deadline = std::time::Instant::now() + TIMEOUT;
        while self.member(name)["status"] != status {
            assert!(
                std::time::Instant::now() < deadline,
                "{name} is not {status}: {:#}",
                self.run()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn wait_for_phase(&self, phase: &str) {
        let deadline = std::time::Instant::now() + TIMEOUT;
        while self.run()["phase"] != phase {
            assert!(std::time::Instant::now() < deadline, "{:#}", self.run());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn member(&self, name: &str) -> Value {
        self.run()["members"][name].clone()
    }
}
