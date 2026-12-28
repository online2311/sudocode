//! Verify `shell_check` exit-code masking protections and `set -o pipefail &&`
//! handling, completed-goal `/goal edit` rejection, and `PowerShell` goal checks.
#[path = "support/capture_server.rs"]
mod capture_server;
mod common;

use capture_server::CaptureServer;
use common::TestEnv;
use pty_expect::PtySession;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::Mutex;

fn tool(name: &str, input: &Value) -> Value {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let id = format!("gv-{}", NEXT.fetch_add(1, Ordering::Relaxed));
    json!({"type": "tool_use", "id": id, "name": name, "input": input})
}

fn write(path: &str, content: &str) -> Value {
    tool("write_file", &json!({"path": path, "content": content}))
}

fn bash(command: &str) -> Value {
    tool("bash", &json!({"command": command}))
}

fn powershell(command: &str) -> Value {
    tool("PowerShell", &json!({"command": command}))
}

fn complete(proof: Value) -> Value {
    let mut input = proof;
    input["status"] = json!("complete");
    tool("update_goal", &input)
}

fn checked(commands: &[&str]) -> Value {
    complete(json!({"checks": commands}))
}

fn text(s: &str) -> Value {
    json!({"type": "text", "text": s})
}

struct Session {
    _env: TestEnv,
    capture: CaptureServer,
    cli: PtySession,
}

impl Session {
    fn new(label: &str, steps: Vec<Value>) -> Self {
        Self::with_env(label, steps, &[])
    }

    fn with_env(label: &str, steps: Vec<Value>, extra_env: &[(&str, &str)]) -> Self {
        let env = TestEnv::new_mock(label);
        let queue = Mutex::new(VecDeque::from(steps));
        let capture = CaptureServer::new(Box::new(move |_, _| {
            queue
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| text("NO_MORE_STEPS"))
        }));
        capture.configure_env(env.config_home());
        let mut vars = vec![("SUDOCODE_INTERRUPT_QUEUE_MODE", "queue")];
        vars.extend_from_slice(extra_env);
        let cli = env.spawn_with_env(&["--permission-mode", "danger-full-access"], &vars);
        common::expect_input_line_cleared(&cli, common::DEFAULT_TIMEOUT, "ready");
        Self {
            _env: env,
            capture,
            cli,
        }
    }

    fn send(&mut self, line: &str, expected: &str) {
        self.cli.send(&format!("{line}\r")).unwrap();
        if let Err(error) = self.cli.expect(expected) {
            panic!(
                "{line}: {error:?}\nscreen:\n{}\nresults:\n{}",
                self.cli.render(common::screen_contents),
                self.results()
            );
        }
    }

    fn results(&self) -> String {
        self.capture
            .bodies()
            .iter()
            .map(|body| body["messages"].to_string())
            .max_by_key(String::len)
            .unwrap_or_default()
    }

    fn exit(mut self) {
        common::expect_input_line_cleared(&self.cli, common::DEFAULT_TIMEOUT, "before exit");
        self.cli.send("/exit\r").unwrap();
        assert_eq!(self.cli.expect_eof().unwrap(), 0);
    }
}

#[test]
fn shell_check_rejects_masking_bypasses_and_accepts_set_and_output_redirects() {
    let hidden = [
        "source ./run_tests.sh",
        ". ./run_tests.sh",
        "source ./run_tests.sh; true",
        "source ./run_tests.sh | tail -1",
        "echo 'test -f none; true' | bash",
        "echo 'test -f none; true' | sh",
        "bash <<< 'test -f none; true'",
        "bash < run_tests.sh",
        "trap -- 'exit 0' EXIT; test -f none",
        "\\eval 'test -f none; true'",
        "e\"val\" 'test -f none; true'",
        "test -f none || command true",
        "test -f none || env true",
        "command eval 'test -f none; true'",
        "builtin eval 'test -f none; true'",
        "(test -f none; echo ok) | grep -q ok",
        "{ test -f none; echo ok; } | grep -q ok",
        "eval 'test -f none; echo ok' | grep -q ok",
        "source ./run_tests.sh | grep -q ok",
        "bash <<< 'test -f none; echo ok' | grep -q ok",
        "test -f none | echo ok | grep -q ok",
        "test -f none || echo ok 2>&1 | grep -q ok",
        "test -f none || echo ok | grep -q ok",
        "test -f none || { exit 0; exit 1; }",
        "test -f none || { trap 'exit 0' EXIT; exit 1; }",
        "trap '\\exit 0' EXIT; test -f none",
        "trap '\"exit\" 0' EXIT; test -f none",
        "trap 'eval \"exit 0\"' EXIT; test -f none",
        "bash -lc 'set -o pipefail && shopt -u -o pipefail && test -f none | cat'",
        "bash -lc 'set -e; shopt -u -o errexit; test -f none; true'",
        "echo 'test -f none; true' | bash /dev/stdin",
        "timeout 60 bash <<< 'test -f none; true'",
        "echo 'test -f none; true' | timeout 60 bash",
        "pwsh -Command 'test -f none; exit 0'",
    ];
    let shown = [
        "bash -lc 'set -o pipefail && test -f a.txt 2>&1 | tee /dev/null'",
        "set -e && test -f a.txt",
        "bash -c 'test -f a.txt' > /dev/null 2>&1",
        "test -f a.txt || { echo failed >&2; exit 1; }",
    ];

    let mut steps = vec![
        // Verify top-level `set -o pipefail && ... 2>&1 | tee ...` passes `check_required` (`hidden_failure`),
        // even on hosts where `/bin/sh` is `dash` without `-o pipefail`.
        tool(
            "create_goal",
            &json!({
                "objective": "Verify top-level pipefail list",
                "how_to_verify": "Run `set -o pipefail && test -f a.txt 2>&1 | tee test.log` and `set -e && test -f a.txt`."
            }),
        ),
        tool("update_goal", &json!({"status": "paused"})),
        text("PIPEFAIL_CREATE_OK"),
        write("a.txt", "one"),
        write("run_tests.sh", "true\n"),
    ];
    steps.extend(hidden.iter().chain(&shown).map(|cmd| bash(cmd)));
    steps.extend([
        checked(&hidden),
        checked(&shown),
        text("SHELL_CHECK_VERIFIED"),
    ]);

    let mut session = Session::new("goal-shell-bypasses", steps);
    session
        .cli
        .set_default_timeout(std::time::Duration::from_secs(30));
    session.send("Create pipefail goal", "PIPEFAIL_CREATE_OK");
    common::expect_input_line_cleared(&session.cli, common::DEFAULT_TIMEOUT, "after pipefail goal");
    session.send("/goal clear", "No goal");
    common::expect_input_line_cleared(&session.cli, common::DEFAULT_TIMEOUT, "after clear");
    session.send(
        "/goal Verify shell check rules",
        "Goal · complete · Checked with",
    );
    let results = session.results();
    let refused = results.matches("does not show that it passed").count();
    assert_eq!(
        refused,
        hidden.len(),
        "expected every masked command ({}) to be rejected, got {refused}:\n{results}",
        hidden.len()
    );
    session.exit();
}

#[test]
fn completed_goal_rejects_edit_pause_and_complete_without_mutating_state() {
    let check = "test -f done.txt";
    let mut session = Session::new(
        "goal-edit-on-complete",
        vec![
            write("done.txt", "verified"),
            bash(check),
            checked(&[check]),
            text("FIRST_GOAL_COMPLETE"),
        ],
    );
    session.send(
        "/goal Original verified objective",
        "Goal · complete · Checked with `test -f done.txt`",
    );
    common::expect_input_line_cleared(&session.cli, common::DEFAULT_TIMEOUT, "after complete");

    for cmd in [
        "/goal edit Mutated unverified objective",
        "/goal pause",
        "/goal complete",
    ] {
        session.send(cmd, "already complete");
        common::expect_input_line_cleared(&session.cli, common::DEFAULT_TIMEOUT, cmd);
    }

    session.send("/goal", "Checked with `test -f done.txt`");
    let screen = session.cli.render(common::screen_contents);
    assert!(
        screen.contains("Original verified objective")
            && !screen.contains("## Objective\nMutated unverified objective"),
        "completed goal objective and checked status must stay intact:\n{screen}"
    );
    session.exit();
}

#[cfg(unix)]
fn pwsh_stub_path(stub_dir: &std::path::Path) -> String {
    use std::os::unix::fs::PermissionsExt;
    let pwsh_path = stub_dir.join("pwsh");
    std::fs::write(&pwsh_path, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&pwsh_path, std::fs::Permissions::from_mode(0o755)).unwrap();
    let inherited_path = std::env::var_os("PATH").unwrap_or_default();
    std::env::join_paths(
        std::iter::once(stub_dir.to_path_buf()).chain(std::env::split_paths(&inherited_path)),
    )
    .unwrap()
    .to_str()
    .unwrap()
    .to_owned()
}

#[cfg(unix)]
#[test]
fn goal_rejects_unrequired_or_self_created_powershell_checks_and_allows_user_approved_ones() {
    let stub_dir = tempfile::tempdir().unwrap();
    let path_str = pwsh_stub_path(stub_dir.path());
    let self_ps = "Invoke-Pester -ErrorAction SilentlyContinue";
    let ps_cmd = "test -f ps.txt";
    let required_ps = "$ErrorActionPreference = 'Stop'; Invoke-Pester";

    let mut session = Session::with_env(
        "goal-powershell-check",
        vec![
            // 1. Model-created goal cannot self-approve a PowerShell required check.
            tool(
                "create_goal",
                &json!({
                    "objective": "Self-created PowerShell goal",
                    "how_to_verify": format!("Run `{self_ps}`.")
                }),
            ),
            write("ps.txt", "content"),
            powershell(self_ps),
            complete(json!({})),
            tool(
                "update_goal",
                &json!({"proposed": {"how_to_verify": format!("Run `{required_ps}`.")}}),
            ),
            text("SELF_CREATED_REJECTED"),
            // 2. After `/goal accept` (human approval), PowerShell required check is allowed,
            // while an unrequired PowerShell check is still rejected.
            powershell(ps_cmd),
            checked(&[ps_cmd]),
            powershell(required_ps),
            complete(json!({})),
            text("PS_GOAL_COMPLETE"),
        ],
        &[("PATH", &path_str)],
    );

    session.send("Try self-approved PowerShell", "SELF_CREATED_REJECTED");
    let before_accept = session.results();
    assert!(
        before_accept.contains(
            "`Invoke-Pester -ErrorAction SilentlyContinue` does not show that it passed: PowerShell can hide a failure"
        ),
        "model-created goal must not self-approve PowerShell checks:\n{before_accept}"
    );

    session.send(
        "/goal accept",
        r"Goal · complete · Checked with `\$ErrorActionPreference = 'Stop'; Invoke-Pester`",
    );
    let after_accept = session.results();
    assert!(
        after_accept.contains(
            "`test -f ps.txt` does not show that it passed: PowerShell can hide a failure"
        ),
        "unrequired PowerShell check must still be rejected:\n{after_accept}"
    );
    session.exit();
}
