//! The model completes a goal that changed files only with a check that the
//! engine saw pass on the final files, or by saying that nothing verified it.
#[path = "support/capture_server.rs"]
mod capture_server;
mod common;

use capture_server::CaptureServer;
use common::TestEnv;
use pty_expect::PtySession;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::Mutex;

const COMMIT: &str = "git -c user.name=Fixture -c user.email=test@example.org -c commit.gpgsign=false commit -q -m change";

fn tool(name: &str, input: &Value) -> Value {
    json!({"type": "tool_use", "id": uuid(), "name": name, "input": input})
}

fn uuid() -> String {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    format!("step-{}", NEXT.fetch_add(1, Ordering::Relaxed))
}

fn write(path: &str, content: &str) -> Value {
    tool("write_file", &json!({"path": path, "content": content}))
}

fn bash(command: &str) -> Value {
    tool("bash", &json!({"command": command}))
}

fn background(command: &str) -> Value {
    tool(
        "bash",
        &json!({"command": command, "run_in_background": true}),
    )
}

#[cfg(unix)]
fn powershell(command: &str) -> Value {
    tool("PowerShell", &json!({"command": command}))
}

fn wait_last_bg() -> Value {
    json!({"__wait_last_bg": true})
}

fn last_background_task_id(request: &Value) -> Option<String> {
    let messages = request["messages"].as_array()?;
    for message in messages.iter().rev() {
        let Some(blocks) = message["content"].as_array() else {
            continue;
        };
        for block in blocks.iter().rev() {
            if block["type"] != "tool_result" {
                continue;
            }
            let text = block["content"].as_str().or_else(|| {
                block["content"]
                    .as_array()?
                    .iter()
                    .find_map(|item| item["text"].as_str())
            });
            let Some(text) = text else {
                continue;
            };
            if let Ok(parsed) = serde_json::from_str::<Value>(text) {
                if let Some(id) = parsed["backgroundTaskId"].as_str() {
                    return Some(id.to_owned());
                }
            }
        }
    }
    None
}

fn complete(proof: Value) -> Value {
    let mut input = proof;
    input["status"] = json!("complete");
    tool("update_goal", &input)
}

fn checked(commands: &[&str]) -> Value {
    complete(json!({"checks": commands}))
}

fn text(text: &str) -> Value {
    json!({"type": "text", "text": text})
}

struct Session {
    env: TestEnv,
    capture: CaptureServer,
    cli: PtySession,
}

impl Session {
    /// Answer the main agent's requests with `steps` and a sub-agent's with
    /// `child`, in order.
    fn new(label: &str, steps: Vec<Value>, child: Vec<Value>) -> Self {
        Self::with_env(label, steps, child, &[])
    }

    fn with_env(
        label: &str,
        steps: Vec<Value>,
        child: Vec<Value>,
        extra_env: &[(&str, &str)],
    ) -> Self {
        let env = TestEnv::new_mock(label);
        let queues = Mutex::new((VecDeque::from(steps), VecDeque::from(child)));
        let capture = CaptureServer::new(Box::new(move |request, _| {
            let mut queues = queues.lock().unwrap();
            let main = request["tools"].to_string().contains("\"update_goal\"");
            let queue = if main { &mut queues.0 } else { &mut queues.1 };
            let next = queue.pop_front().unwrap_or_else(|| text("NO_MORE_STEPS"));
            if next.get("__wait_last_bg").is_some() {
                let id = last_background_task_id(request).unwrap_or_else(|| {
                    panic!(
                        "missing backgroundTaskId before wait_last_bg: {}",
                        request["messages"]
                    )
                });
                return tool(
                    "pid_output",
                    &json!({"pid": id, "block": true, "timeout_ms": 10000}),
                );
            }
            next
        }));
        capture.configure_env(env.config_home());
        let mut vars = vec![("SUDOCODE_INTERRUPT_QUEUE_MODE", "queue")];
        vars.extend_from_slice(extra_env);
        let mut cli = env.spawn_with_env(&["--permission-mode", "danger-full-access"], &vars);
        cli.set_default_timeout(common::DEFAULT_TIMEOUT.max(std::time::Duration::from_secs(45)));
        common::expect_input_line_cleared(&cli, common::DEFAULT_TIMEOUT, "ready");
        Self { env, capture, cli }
    }

    fn send(&mut self, line: &str, expected: &str) {
        self.cli.send(&format!("{line}\r")).unwrap();
        if let Err(error) = self.cli.expect(expected) {
            panic!(
                "{line}: {error:?} {}\n{}",
                self.cli.render(common::screen_contents),
                self.results()
            );
        }
    }

    /// Everything that the model received back.
    fn results(&self) -> String {
        let bodies = self.capture.bodies();
        let conversations = bodies.iter().map(|body| body["messages"].to_string());
        conversations.max_by_key(String::len).unwrap_or_default()
    }

    fn assert_results(&self, expected: &[&str]) {
        let results = self.results();
        let mut rest = results.as_str();
        for part in expected {
            let Some((_, tail)) = rest.split_once(part) else {
                panic!("missing in order: {part}\n{results}");
            };
            rest = tail;
        }
    }

    fn ledger(&self) -> String {
        std::fs::read_to_string(self.env.config_home().join("cache/run-stats/events.jsonl"))
            .unwrap()
    }

    fn exit(mut self) {
        common::expect_input_line_cleared(&self.cli, common::DEFAULT_TIMEOUT, "before exit");
        self.cli.send("/exit\r").unwrap();
        assert_eq!(self.cli.expect_eof().unwrap(), 0);
    }
}

#[test]
fn only_a_check_of_the_final_files_completes_a_goal() {
    let check = "test -f a.txt";
    let mut session = Session::new(
        "goal-check",
        vec![
            write("a.txt", "one"),
            complete(json!({})),
            checked(&[check]),
            bash("exit 3"),
            checked(&["exit 3"]),
            bash(check),
            write("a.txt", "two"),
            checked(&[check]),
            bash(check),
            complete(json!({"checks": [check], "reason": "All good"})),
            text("GOAL_DONE"),
        ],
        Vec::new(),
    );
    session.send(
        "/goal Create the file",
        "Goal . complete . Checked with `test -f a.txt` . All good",
    );
    session.assert_results(&[
        "no passing check was named",
        "`test -f a.txt` has not run since",
        "`exit 3` failed",
        "`test -f a.txt` passed before the latest file changes",
    ]);
    session.send("/goal", "Checked with `test -f a.txt`");
    assert!(session.ledger().contains("\"checked\":true"));
    let mut stats = session.env.spawn(&["run", "stats"]);
    stats.expect("completed with a passing check  1").unwrap();
    assert_eq!(stats.expect_eof().unwrap(), 0);
    session.exit();
}

#[test]
fn an_unverified_result_says_so() {
    let mut session = Session::new(
        "goal-unverified",
        vec![
            write("a.txt", "one"),
            complete(json!({"checks": ["true"], "unverified": "both"})),
            complete(json!({"unverified": "It needs a real printer"})),
            text("GOAL_DONE"),
        ],
        Vec::new(),
    );
    session.send(
        "/goal Print a page",
        "Goal . complete . Not verified: It needs a real printer",
    );
    session.assert_results(&["Supply either checks or unverified"]);
    assert!(session.ledger().contains("\"checked\":false"));
    session.exit();
}

#[test]
fn a_goal_without_changes_completes_and_a_user_can_always_complete() {
    let mut session = Session::new(
        "goal-no-changes",
        vec![
            bash("true"),
            complete(json!({"reason": "Nothing to change"})),
            text("FIRST_DONE"),
            write("a.txt", "one"),
            text("SECOND_WAITS"),
        ],
        Vec::new(),
    );
    session.send("/goal Explain it", "Goal . complete . Nothing to change");
    session.send("/goal Change it", "SECOND_WAITS");
    session.send("/goal pause", "Goal . paused");
    session.send("/goal complete", "Goal . complete");
    session.exit();
}

#[test]
fn a_commit_of_other_files_needs_a_new_check() {
    let check = "test -f a.txt";
    let mut session = Session::new(
        "goal-head",
        vec![
            write("a.txt", "one"),
            bash(check),
            bash(&format!("git add other.txt; {COMMIT}")),
            checked(&[check]),
            bash(check),
            bash(&format!("git add a.txt; {COMMIT}")),
            checked(&[check]),
            text("GOAL_DONE"),
        ],
        Vec::new(),
    );
    let init = std::process::Command::new(common::resolve_sh())
        .current_dir(session.env.workspace_root())
        .args([
            "-ec",
            &format!("git init -q; touch base; git add base; {COMMIT}; echo x > other.txt"),
        ])
        .status()
        .unwrap();
    assert!(init.success());
    session.send(
        "/goal Create the file",
        "Goal . complete . Checked with `test -f a.txt`",
    );
    session.assert_results(&["`test -f a.txt` passed before HEAD moved from"]);
    session.exit();
}

/// A check that was running while the file changed proves nothing about it.
#[test]
fn a_background_check_counts_for_the_files_it_started_with() {
    let check = "until [ -e release ]; do sleep 0.05; done; test -f a.txt";
    let mut session = Session::new(
        "goal-background-check",
        vec![
            write("a.txt", "one"),
            background(check),
            checked(&[check]),
            write("a.txt", "two"),
            bash("touch release"),
            wait_last_bg(),
            checked(&[check]),
            background(check),
            wait_last_bg(),
            checked(&[check]),
            text("GOAL_DONE"),
        ],
        Vec::new(),
    );
    session.send(
        "/goal Create the file",
        "Goal . complete . Checked with `until",
    );
    session.assert_results(&["is still running", "passed before the latest file changes"]);
    session.exit();
}

#[test]
fn the_work_of_a_sub_agent_counts() {
    let sync = tempfile::tempdir().unwrap();
    let release = sync
        .path()
        .join("release")
        .to_string_lossy()
        .replace('\\', "/");
    let check = format!("until [ -e '{release}' ]; do sleep 0.05; done; test -f b.txt");
    let mut session = Session::new(
        "goal-sub-agent",
        vec![
            tool(
                "agent_spawn",
                &json!({"description": "write it", "prompt": "Write b.txt", "run_in_background": true}),
            ),
            bash("until [ -e b.txt ]; do sleep 0.05; done"),
            complete(json!({"unverified": "too early"})),
            bash(&format!("touch '{release}'")),
            text("WAITING"),
            complete(json!({})),
            checked(&[&check]),
            text("GOAL_DONE"),
        ],
        vec![write("b.txt", "child"), bash(&check), text("CHILD_DONE")],
    );
    session.send(
        "/goal Create the file",
        "Goal . complete . Checked with `until",
    );
    session.assert_results(&[
        "A background agent is still working",
        "no passing check was named",
    ]);
    session.exit();
    drop(sync);
}

#[test]
fn required_checks_follow_the_current_task() {
    let mut session = Session::new(
        "goal-required",
        vec![
            tool(
                "create_goal",
                &json!({"objective": "Create the file", "how_to_verify": "It reads well. Run `test -f a.txt`."}),
            ),
            write("a.txt", "one"),
            bash("true"),
            checked(&["true"]),
            bash("test -f a.txt"),
            tool(
                "update_goal",
                &json!({"proposed": {"how_to_verify": "Run `test -s a.txt`."}}),
            ),
            text("PROPOSED"),
            checked(&["test -f a.txt"]),
            bash("test -s a.txt"),
            complete(json!({})),
            text("GOAL_DONE"),
        ],
        Vec::new(),
    );
    session.send("Start a goal", "PROPOSED");
    session.send("/goal", "Required checks . `test -s a.txt`");
    session.send(
        "/goal accept",
        "Goal . complete . Checked with `test -s a.txt`",
    );
    session.assert_results(&[
        "`test -f a.txt` has not run since",
        "`test -s a.txt` has not run since",
        "`test -f a.txt` passed before the task was revised",
    ]);
    session.exit();
}

/// Naming another command each time is still the same failed attempt.
#[test]
fn repeated_unproven_completions_stall_the_goal() {
    let mut steps = vec![write("a.txt", "one"), text("TURN_0")];
    for turn in 1..=5 {
        steps.push(checked(&[&format!("check-{turn}")]));
        steps.push(text(&format!("TURN_{turn}")));
    }
    let mut session = Session::new("goal-unproven", steps, Vec::new());
    session.send(
        "/goal Create the file",
        "Goal . stalled . Four turns with repeated failures",
    );
    session.exit();
}

#[test]
fn a_refused_edit_needs_no_check() {
    let mut session = Session::new(
        "goal-refused-edit",
        vec![
            write("a.txt", "lost"),
            complete(json!({})),
            text("GOAL_DONE"),
        ],
        Vec::new(),
    );
    std::fs::write(session.env.workspace_root().join("a.txt"), "kept\n").unwrap();
    session.send("/goal Look at the file", "GOAL_DONE");
    session.assert_results(&["read_file", "\\\"complete\\\""]);
    let kept = std::fs::read_to_string(session.env.workspace_root().join("a.txt"));
    assert_eq!(kept.unwrap(), "kept\n");
    session.exit();
}

/// A resumed goal must check what changed while it was complete.
#[test]
fn edits_after_completion_count_when_the_goal_resumes() {
    let check = "test -f a.txt";
    let mut session = Session::new(
        "goal-reopened",
        vec![
            write("a.txt", "one"),
            bash(check),
            checked(&[check]),
            text("FIRST_DONE"),
            write("a.txt", "two"),
            text("EDITED"),
            checked(&[check]),
            bash(check),
            checked(&[check]),
            text("SECOND_DONE"),
        ],
        Vec::new(),
    );
    session.send("/goal Create the file", "FIRST_DONE");
    session.send("Change the file", "EDITED");
    session.send("/goal resume", "SECOND_DONE");
    session.assert_results(&["`test -f a.txt` passed before the latest file changes"]);
    session.exit();
}

#[cfg(unix)]
struct RemoveLinkOnDrop(std::path::PathBuf);

#[cfg(unix)]
impl Drop for RemoveLinkOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// The shell can show the workspace under the name of a link to it.
#[cfg(unix)]
#[test]
fn an_edit_through_a_link_to_the_workspace_needs_a_check() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let link = format!("workspace-link-{}-{nanos}-{}", std::process::id(), uuid());
    let mut session = Session::new(
        "goal-link",
        vec![
            write(&format!("../{link}/new/a.txt"), "one"),
            complete(json!({})),
            bash("test -f new/a.txt"),
            checked(&["test -f new/a.txt"]),
            text("GOAL_DONE"),
        ],
        Vec::new(),
    );
    let root = session.env.workspace_root().to_path_buf();
    let link = root.with_file_name(link);
    std::os::unix::fs::symlink(&root, &link).unwrap();
    let remove_link = RemoveLinkOnDrop(link);
    session.send(
        "/goal Create the file",
        "Goal . complete . Checked with `test -f new/a.txt`",
    );
    drop(remove_link);
    session.assert_results(&["no passing check was named"]);
    session.exit();
}

#[test]
fn required_checks_are_read_from_markdown() {
    let verify = [
        "1. Run ```check_a``` first. A stray ` is text.",
        "2. The page shows ``` as text. Run `npm",
        "test`:",
        "```sh",
        "# formatting",
        "test -f a.txt \\",
        "  -a -s a.txt",
        "echo done```",
        "- Then:```console",
        "$ make check",
        "passed",
        "```",
        "It reads well.",
        "",
        "```go test ./...",
        "```",
        "Run ```cargo test",
        "--all```",
        "The page loads.",
        "> ```",
        "> quoted",
        ">",
        "> last",
        "> ```",
    ];
    let mut session = Session::new(
        "goal-markdown",
        vec![
            tool(
                "create_goal",
                &json!({"objective": "Create the file", "how_to_verify": verify.join("\n")}),
            ),
            tool("update_goal", &json!({"status": "paused"})),
            text("GOAL_READY"),
        ],
        Vec::new(),
    );
    session.send("Start a goal", "GOAL_READY");
    session.send(
        "/goal",
        "Required checks . `check_a`, `npm test`, `test -f a.txt -a -s a.txt`, `echo done`, `make check`, `go test ./...`,\\s+`cargo test --all`, `quoted`, `last`",
    );
    session.exit();
}

fn hidden_masking_checks() -> Vec<&'static str> {
    let heredoc = if cfg!(unix) {
        "python3 - <<'X' | tail -1\nraise SystemExit(1)\nX"
    } else {
        "sh - <<'X' | tail -1\nexit 1\nX"
    };
    vec![
        "test -f none; echo done",
        "test -f none | tail -1",
        "test -f none || echo failed",
        "test -f none && true || true",
        "test -f none & sleep 0",
        "find none 2>&1 | grep -E 'No such|ok'",
        "if test -f none; then echo PASS; else echo FAIL; fi",
        "out=$(find none 2>&1); echo \"$out\"",
        "(test -f none; echo done)",
        "bash -lc 'test -f none; echo done'",
        "for f in none a.txt; do test -f $f; done",
        heredoc,
        "set -e; test -f none && echo ok; echo done",
        "test -f none | xargs echo",
        "while test -f none; do :; done",
        "[ -z \"$(test -f none)\" ]",
        "basename \"a$(test -f none)\"",
        "set -- -e; test -f none; echo done",
        "bash -c -O extglob 'test -f none; echo done'",
        "trap 'exit 0' EXIT; test -f none",
        "trap 'rm -f tmp; exit' EXIT && test -f none",
        "! cat none",
        "! command cat none",
        "! cat none | grep -q x | cat",
        "find . -maxdepth 0 -exec sh -c 'test -f none; echo done' \\;",
        "command env -i sh -c 'test -f none; echo done'",
        "echo a | xargs sh -c 'test -f none; echo done'",
        "test -f none || test -f a.txt",
    ]
}

fn assert_hidden_slice_rejected(label: &str, hidden: &[&str]) {
    let mut steps = vec![write("a.txt", "one")];
    steps.extend(hidden.iter().map(|command| bash(command)));
    steps.extend([
        checked(hidden),
        bash("test -s a.txt"),
        checked(&["test -s a.txt"]),
        text("GOAL_DONE"),
    ]);
    let mut session = Session::new(label, steps, Vec::new());
    session.send(
        "/goal Create the file",
        "Goal . complete . Checked with `test -s a.txt`",
    );
    let results = session.results();
    let refused = results.matches("does not show that it passed").count();
    assert_eq!(refused, hidden.len(), "{results}");
    session.exit();
}

/// Exit code 0 of the whole line must mean that the check passed.
#[test]
fn a_check_must_not_hide_a_failure() {
    let hidden = hidden_masking_checks();
    assert_hidden_slice_rejected("goal-hidden", &hidden[..14]);
}

#[test]
fn a_check_must_not_hide_a_failure_part_2() {
    let hidden = hidden_masking_checks();
    assert_hidden_slice_rejected("goal-hidden-2", &hidden[14..]);
}

#[test]
fn a_valid_check_is_accepted() {
    let shown = [
        "mkdir -p d; test -d d",
        "test -f a.txt && echo ok",
        "echo a | grep -q a",
        "bash -lc 'set -o pipefail; test -f a.txt | tail -1'",
        "set -e; test -f a.txt; echo done",
        "[ -f none -o -f a.txt ]",
        "bash -Oo extglob pipefail -c 'test -f a.txt | tail -1'",
        "test -f a.txt || exit 1; echo done",
        "echo checking; test -f a.txt",
        "(cd . && test -f a.txt)",
        "bash -c 'test -f \"a.txt\"'",
        "bash -c \"test -f \\\"a.txt\\\"\"",
        "bash -euo pipefail -c 'test -f a.txt | tail -1'",
        "while ! [ -f a.txt ]; do sleep 0.05; done; test -f a.txt",
        "grep -F -e sh -c -e '(' -e one a.txt",
        "trap 'rm -f tmp' EXIT; trap 'exit 1' INT; test -f a.txt",
        "! grep -q two a.txt",
        "! command -v no-such-program",
        "! [ -f none ] && ! test -f none",
        "command sh -c 'test -f a.txt'",
    ];
    let mut steps = vec![write("a.txt", "one")];
    steps.extend(shown.iter().map(|command| bash(command)));
    steps.extend([
        bash("cd . && test -s a.txt"),
        checked(&[&["test -s a.txt"], &shown[..]].concat()),
        text("GOAL_DONE"),
    ]);
    let mut session = Session::new("goal-shown", steps, Vec::new());
    session.send(
        "/goal Create the file",
        "Goal . complete . Checked with `test -s a.txt`",
    );
    let results = session.results();
    let refused = results.matches("does not show that it passed").count();
    assert_eq!(refused, 0, "{results}");
    session.exit();
}

/// The user does not review the checks of a goal that the model creates.
#[test]
fn a_created_goal_must_not_require_a_hidden_failure() {
    let create = |command: &str| {
        tool(
            "create_goal",
            &json!({"objective": "Create the file", "how_to_verify": format!("Run `{command}`.")}),
        )
    };
    let mut session = Session::new(
        "goal-hidden-create",
        vec![
            create("test -f a.txt | tail -1"),
            create("test -f a.txt"),
            tool("update_goal", &json!({"status": "paused"})),
            text("GOAL_READY"),
        ],
        Vec::new(),
    );
    session.send("Start a goal", "GOAL_READY");
    session.send("/goal", "Required checks . `test -f a.txt`");
    assert!(session.results().contains("Require the check by itself"));
    session.exit();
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

    let mut session = Session::new("goal-shell-bypasses", steps, Vec::new());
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
        Vec::new(),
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
        Vec::new(),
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

#[test]
fn shell_check_rejects_m3_reviewed_bypass_classes() {
    let hidden = [
        // CR-03
        "test -f none || [ -d . ]",
        "test -f none || git status",
        "test -f none | grep -q ''",
        // CR-04
        "time (test -f none || true)",
        "time ! test -f none",
        // CR-05
        "coproc test -f none",
        // CR-06
        "bash -c \"test -f none $(echo '|| true')\"",
        "sh -c \"test -f none `echo '; true'`\"",
        // CR-07
        "timeout 60 \\bash -c 'test -f none || true'",
        "timeout 60 'b'ash -c 'test -f none || true'",
        "exec \\sh -c 'test -f none || true'",
        "timeout 60 \\pwsh -c 'exit 0'",
        // CR-08
        "echo ok | cat 2>\"$(false; echo /dev/null)\" | grep -q ok",
        // CR-09
        "# test -f a.txt",
        "FOO=1",
        // CR-21
        "BASH_ENV=/dev/null bash -c 'test -f none'",
        "awk 'BEGIN { system(\"false\") }'",
        "echo x | sed 's/.*/false/e'",
        "ksh -c 'test -f none || true'",
        "fish -c 'test -f none; or true'",
        "cmd.exe /c \"false & ver\"",
    ];
    let mut session = Session::new(
        "goal-m3-bypasses",
        vec![
            write("a.txt", "one"),
            checked(&["   "]),
            checked(&hidden),
            bash("test -s a.txt"),
            checked(&["test -s a.txt"]),
            text("GOAL_DONE"),
        ],
        Vec::new(),
    );
    session.send(
        "/goal Verify M3 shell checks",
        "Goal . complete . Checked with `test -s a.txt`",
    );
    let results = session.results();
    assert!(
        results.contains("Expected nonempty checks"),
        "expected whitespace-only check to be rejected:\n{results}"
    );
    let refused = results.matches("does not show that it passed").count();
    assert_eq!(
        refused,
        hidden.len(),
        "expected every M3 bypass ({}) to be rejected, got {refused}:\n{results}",
        hidden.len()
    );
    session.exit();
}

#[test]
fn required_checks_override_unverified_and_shell_only_edits() {
    let mut session = Session::new(
        "goal-required-override",
        vec![
            tool(
                "create_goal",
                &json!({
                    "objective": "Create non-empty a.txt",
                    "how_to_verify": "Run `test -s a.txt`."
                }),
            ),
            complete(json!({"unverified": "cannot run"})),
            complete(json!({})),
            bash("echo hi > a.txt"),
            complete(json!({"unverified": "shell edit"})),
            bash("test -s a.txt"),
            complete(json!({})),
            text("GOAL_DONE"),
        ],
        Vec::new(),
    );
    session.send(
        "Create and verify a.txt",
        "Goal . complete . Checked with `test -s a.txt`",
    );
    session.assert_results(&[
        "cannot complete it",
        "`test -s a.txt` has not run since",
        "cannot complete it",
    ]);
    session.exit();
}
