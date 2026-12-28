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
        let env = TestEnv::new_mock(label);
        let queues = Mutex::new((VecDeque::from(steps), VecDeque::from(child)));
        let capture = CaptureServer::new(Box::new(move |request, _| {
            let mut queues = queues.lock().unwrap();
            let main = request["tools"].to_string().contains("\"update_goal\"");
            let queue = if main { &mut queues.0 } else { &mut queues.1 };
            queue.pop_front().unwrap_or_else(|| text("NO_MORE_STEPS"))
        }));
        capture.configure_env(env.config_home());
        let cli = env.spawn_with_env(
            &["--permission-mode", "danger-full-access"],
            &[("SUDOCODE_INTERRUPT_QUEUE_MODE", "queue")],
        );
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
            bash("touch release; sleep 1"),
            checked(&[check]),
            background(check),
            bash("sleep 1"),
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

/// The shell can show the workspace under the name of a link to it.
#[cfg(unix)]
#[test]
fn an_edit_through_a_link_to_the_workspace_needs_a_check() {
    let link = format!("workspace-link-{}", std::process::id());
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
    session.send(
        "/goal Create the file",
        "Goal . complete . Checked with `test -f new/a.txt`",
    );
    std::fs::remove_file(link).unwrap();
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

/// Exit code 0 of the whole line must mean that the check passed.
#[test]
fn a_check_must_not_hide_a_failure() {
    let heredoc = if cfg!(unix) {
        "python3 - <<'X' | tail -1\nraise SystemExit(1)\nX"
    } else {
        "sh - <<'X' | tail -1\nexit 1\nX"
    };
    let hidden = [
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
    ];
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
    steps.extend(hidden.iter().chain(&shown).map(|command| bash(command)));
    steps.extend([
        checked(&hidden),
        bash("cd . && test -s a.txt"),
        checked(&[&["test -s a.txt"], &shown[..]].concat()),
        text("GOAL_DONE"),
    ]);
    let mut session = Session::new("goal-hidden", steps, Vec::new());
    session
        .cli
        .set_default_timeout(std::time::Duration::from_secs(30));
    session.send(
        "/goal Create the file",
        "Goal . complete . Checked with `test -s a.txt`",
    );
    let results = session.results();
    let refused = results.matches("does not show that it passed").count();
    assert_eq!(refused, hidden.len(), "{results}");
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
