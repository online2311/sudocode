//! `write_file` must not replace content that the agent has not seen: a person,
//! another process or another team member may have changed it.
#[path = "support/capture_server.rs"]
mod capture_server;
mod common;

use capture_server::CaptureServer;
use common::TestEnv;
use pty_expect::PtySession;
use serde_json::{json, Value};
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(20);

fn start(env: &TestEnv, args: &[&str]) -> PtySession {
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

fn exit(mut cli: PtySession) {
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
}

/// Run the calls in one turn and return the request that carries their results.
fn turn(env: &TestEnv, cli: &mut PtySession, prefix: &str, calls: &Value) -> String {
    let before = common::turn_status_marker(cli);
    let prompt = env.tool_batch_prompt(calls);
    cli.send(&format!("{prefix}{prompt}\r")).unwrap();
    common::expect_turn_complete_after(cli, &before, TIMEOUT, &calls.to_string());
    env.captured_message_bodies().pop().unwrap()
}

fn write(id: &str, path: &str, content: &str) -> Value {
    json!({"id": id, "name": "write_file", "input": {"path": path, "content": content}})
}

fn read(id: &str, path: &str) -> Value {
    json!({"id": id, "name": "read_file", "input": {"path": path}})
}

const CHANGED: &str = "has changed since you last read it";
const UNREAD: &str = "already exists and you have not read it";

#[test]
fn a_write_never_replaces_unseen_content() {
    let env = TestEnv::new_mock("write-guard");
    let file = |name: &str| env.workspace_root().join(name);
    let text = |name: &str| std::fs::read_to_string(file(name)).unwrap();
    std::fs::write(file("old.txt"), "by a person").unwrap();
    std::fs::write(file("empty.txt"), "").unwrap();
    std::fs::write(file("blob.bin"), b"a\0b").unwrap();
    let mut cli = start(&env, &[]);

    // New, empty and unreadable files need no read. Neither does the model's own work.
    let body = turn(
        &env,
        &mut cli,
        "",
        &json!([
            write("new", "new.txt", "one"),
            write("again", "new.txt", "two"),
            write("empty", "empty.txt", "filled"),
            write("blob", "blob.bin", "text"),
            write("unread", "old.txt", "lost")
        ]),
    );
    assert_eq!(body.matches(UNREAD).count(), 1, "{body}");
    assert_eq!(text("new.txt"), "two");
    assert_eq!(text("empty.txt"), "filled");
    assert_eq!(text("blob.bin"), "text");
    assert_eq!(text("old.txt"), "by a person");

    turn(
        &env,
        &mut cli,
        "",
        &json!([
            read("seen", "old.txt"),
            write("replace", "old.txt", "by the model")
        ]),
    );
    assert_eq!(text("old.txt"), "by the model");

    // An edit still applies, but does not show the model the other changes.
    std::fs::write(file("new.txt"), "two, and a note").unwrap();
    let body = turn(
        &env,
        &mut cli,
        "",
        &json!([
            {"id": "edit", "name": "edit_file", "input": {"path": "new.txt", "old_string": "two", "new_string": "three"}},
            write("stale", "new.txt", "lost")
        ]),
    );
    assert_eq!(body.matches(CHANGED).count(), 1, "{body}");
    assert_eq!(text("new.txt"), "three, and a note");
    exit(cli);

    // The process that resumes has seen nothing yet.
    let mut cli = start(&env, &["--resume", "latest"]);
    turn(
        &env,
        &mut cli,
        "",
        &json!([write("resumed", "old.txt", "lost")]),
    );
    assert_eq!(text("old.txt"), "by the model");
    turn(
        &env,
        &mut cli,
        "",
        &json!([
            read("reread", "old.txt"),
            write("then", "old.txt", "after a read")
        ]),
    );
    assert_eq!(text("old.txt"), "after a read");
    exit(cli);
}

#[test]
fn a_refused_write_keeps_the_review_of_the_file() {
    let env = TestEnv::new_mock("write-guard-team");
    let mut cli = start(&env, &[]);
    let team = |cli: &mut PtySession, prefix: &str, id: &str, input: Value, expected: &str| {
        let prompt =
            env.tool_batch_prompt(&json!([{"id": id, "name": "teamwork", "input": input}]));
        cli.send(&format!("{prefix}{prompt}\r")).unwrap();
        if let Err(error) = cli.expect(expected) {
            panic!("{id}: {error:?} {}", cli.render(common::screen_contents));
        }
    };
    let work = env.tool_batch_prompt(&json!([write("w", "a.txt", "first")]));
    team(
        &mut cli,
        "/teamwork [skip-interview] ",
        "one",
        json!({"action": "add", "name": "one", "files": ["a.txt"], "brief": work}),
        "Sub-agent worker one: completed",
    );
    team(
        &mut cli,
        "",
        "review",
        json!({"action": "add", "name": "review", "role": "reviewer", "files": ["a.txt"],
            "brief": "PARITY_SCENARIO:single_turn_text REVIEW_VERDICT_APPROVED"}),
        "Sub-agent reviewer review: completed",
    );
    let blind = env.tool_batch_prompt(&json!([write("b", "a.txt", "lost")]));
    team(
        &mut cli,
        "",
        "two",
        json!({"action": "add", "name": "two", "brief": blind}),
        "Sub-agent worker two: completed",
    );
    let members = || {
        let path = common::find_session_transcript(&env.workspace_root().join(".scode/sessions"))
            .unwrap()
            .with_extension("tasks.json");
        let state: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        state["collaboration"]["members"].clone()
    };
    let file = env.workspace_root().join("a.txt");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "first");
    let state = members();
    assert_eq!(state["two"]["written"], json!([]), "{state:#}");
    assert!(state["review"]["evidence"].is_string(), "{state:#}");

    // A returned worker starts without a view of its earlier result.
    let redo = env.tool_batch_prompt(&json!([
        write("blind", "a.txt", "lost"),
        read("look", "a.txt"),
        write("fixed", "a.txt", "second")
    ]));
    team(
        &mut cli,
        "",
        "back",
        json!({"action": "return", "name": "one", "reason": redo, "scope": ["a.txt"]}),
        "Sub-agent return worker one: completed",
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "second");
    assert!(members()["review"]["evidence"].is_null());
    exit(cli);
}

/// A woken member still remembers the file as it was before the others worked.
#[test]
fn a_woken_swarm_member_reads_before_it_replaces_a_file() {
    let env = TestEnv::new_mock("write-guard-swarm");
    let tool = |id: &str, name: &str, input: &Value| json!({"type": "tool_use", "id": id, "name": name, "input": input});
    let capture = CaptureServer::new(Box::new(move |request, _| {
        let messages = request["messages"].to_string();
        let results = messages.matches("\"tool_result\"").count();
        let coordinates = request["tools"].to_string().contains("\"swarm\"");
        if messages.contains("OWNER_BRIEF") && !coordinates {
            let woken = messages.contains("Files may have changed since your last turn");
            return match (woken, results) {
                (false, 0) => tool(
                    "first",
                    "write_file",
                    &json!({"path": "a.txt", "content": "draft"}),
                ),
                (true, 1) => tool(
                    "stale",
                    "write_file",
                    &json!({"path": "a.txt", "content": "lost"}),
                ),
                _ => json!({"type": "text", "text": "OWNER_DONE"}),
            };
        }
        if messages.contains("CALL_THE_OWNER") && !messages.contains("post-call") {
            return tool(
                "post-call",
                "swarm_post_message",
                &json!({"text": "@owner continue"}),
            );
        }
        if results == 0 {
            return tool(
                "add",
                "swarm",
                &json!({"action": "add", "name": "owner", "brief": "OWNER_BRIEF"}),
            );
        }
        json!({"type": "text", "text": "COORDINATOR_DONE"})
    }));
    capture.configure_env(env.config_home());
    let mut cli = start(&env, &[]);
    cli.send("/swarm COORDINATOR_TASK\r").unwrap();
    cli.expect("Sub-agent worker owner: completed").unwrap();
    let file = env.workspace_root().join("a.txt");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "draft");
    std::fs::write(&file, "by a person").unwrap();
    cli.send("CALL_THE_OWNER\r").unwrap();
    cli.expect("Sub-agent worker owner: completed").unwrap();
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "by a person");
    assert!(capture
        .bodies()
        .iter()
        .any(|body| body.to_string().contains(UNREAD)));
    exit(cli);
}

#[test]
fn model_switch_aliases_new_subdirs_and_emptied_edits_stay_guarded() {
    let env = TestEnv::new_mock("write-guard-model-and-keys");
    let file = |name: &str| env.workspace_root().join(name);
    let text = |name: &str| std::fs::read_to_string(file(name)).unwrap();
    std::fs::write(file("existing.txt"), "initial").unwrap();
    std::fs::write(file("shrink.txt"), "will-be-emptied").unwrap();
    #[cfg(unix)]
    {
        std::fs::write(file("real.txt"), "via-real").unwrap();
        std::os::unix::fs::symlink(file("real.txt"), file("link.txt")).unwrap();
    }

    let mut cli = start(&env, &[]);
    let initial_reads = vec![
        read("read-existing", "existing.txt"),
        read("read-shrink", "shrink.txt"),
    ];
    #[cfg(unix)]
    let initial_reads = {
        let mut initial_reads = initial_reads;
        initial_reads.push(read("read-link", "link.txt"));
        initial_reads
    };
    turn(&env, &mut cli, "", &Value::Array(initial_reads));

    // Same-session /model rebuild must preserve FileViews.
    cli.send("/model claude-haiku\r").unwrap();
    cli.expect("Model updated").unwrap();

    let post_switch_calls = vec![
        write("write-after-model", "existing.txt", "after-model-switch"),
        write("sub-1", "./new_dir/sub/file.txt", "v1"),
        write("sub-2", "./new_dir/sub/file.txt", "v2"),
        json!({
            "id": "empty-it",
            "name": "edit_file",
            "input": {
                "path": "shrink.txt",
                "old_string": "will-be-emptied",
                "new_string": ""
            }
        }),
    ];
    #[cfg(unix)]
    let post_switch_calls = {
        let mut post_switch_calls = post_switch_calls;
        post_switch_calls.push(write(
            "write-real-from-link-read",
            "real.txt",
            "updated-real",
        ));
        post_switch_calls
    };

    let body = turn(&env, &mut cli, "", &Value::Array(post_switch_calls));
    assert_eq!(body.matches(UNREAD).count(), 0, "{body}");
    assert_eq!(body.matches(CHANGED).count(), 0, "{body}");
    assert_eq!(text("existing.txt"), "after-model-switch");
    assert_eq!(text("new_dir/sub/file.txt"), "v2");
    assert_eq!(text("shrink.txt"), "");
    #[cfg(unix)]
    assert_eq!(text("real.txt"), "updated-real");

    // External revert of an emptied file back to its pre-edit content must be refused!
    std::fs::write(file("shrink.txt"), "will-be-emptied").unwrap();
    let body = turn(
        &env,
        &mut cli,
        "",
        &json!([write("clobber-reverted", "shrink.txt", "lost")]),
    );
    assert_eq!(body.matches(UNREAD).count(), 1, "{body}");
    assert_eq!(text("shrink.txt"), "will-be-emptied");
    exit(cli);

    // Resuming in a fresh process must still reset FileViews.
    let mut cli = start(&env, &["--resume", "latest"]);
    let body = turn(
        &env,
        &mut cli,
        "",
        &json!([write("resumed-without-read", "existing.txt", "lost")]),
    );
    let parsed: Value = serde_json::from_str(&body).unwrap();
    let last_msg = parsed["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()
        .to_string();
    assert_eq!(last_msg.matches(UNREAD).count(), 1, "{last_msg}");
    assert_eq!(text("existing.txt"), "after-model-switch");
    exit(cli);
}

#[test]
fn new_subdirectory_twice_without_read_succeeds_in_pty() {
    let env = TestEnv::new_mock("write-guard-new-subdir-pty");
    let mut cli = start(&env, &[]);
    let first = turn(
        &env,
        &mut cli,
        "",
        &json!([write("sub-first", "./new_dir/sub/file.txt", "first")]),
    );
    assert_eq!(first.matches(UNREAD).count(), 0, "{first}");
    let second = turn(
        &env,
        &mut cli,
        "",
        &json!([write("sub-second", "./new_dir/sub/file.txt", "second")]),
    );
    assert_eq!(second.matches(UNREAD).count(), 0, "{second}");
    assert_eq!(second.matches(CHANGED).count(), 0, "{second}");
    assert_eq!(
        std::fs::read_to_string(env.workspace_root().join("new_dir/sub/file.txt")).unwrap(),
        "second"
    );
    exit(cli);
}

#[test]
fn image_paths_with_utf8_or_valid_image_bytes_do_not_deadlock_write_file() {
    use base64::Engine as _;
    let env = TestEnv::new_mock("write-guard-images");
    let file = |name: &str| env.workspace_root().join(name);
    let png_bytes = base64::engine::general_purpose::STANDARD
        .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkAAIAAAoAAv/lxKUAAAAASUVORK5CYII=")
        .unwrap();
    std::fs::write(file("placeholder.png"), "utf8-not-a-valid-png\n").unwrap();
    std::fs::write(file("icon.png"), &png_bytes).unwrap();

    let mut cli = start(&env, &[]);

    // `placeholder.png` cannot be decoded by `read_file`, so `write_file` must not deadlock on it.
    // `icon.png` is a valid readable image, so an unread write is refused until `read_file` runs.
    let body = turn(
        &env,
        &mut cli,
        "",
        &json!([
            read("try-read-placeholder", "placeholder.png"),
            write(
                "replace-placeholder",
                "placeholder.png",
                "fixed-placeholder"
            ),
            write("unread-icon", "icon.png", "blocked")
        ]),
    );
    assert_eq!(body.matches(UNREAD).count(), 1, "{body}");
    assert_eq!(
        std::fs::read_to_string(file("placeholder.png")).unwrap(),
        "fixed-placeholder"
    );
    assert_eq!(std::fs::read(file("icon.png")).unwrap(), png_bytes);

    let after_read = turn(
        &env,
        &mut cli,
        "",
        &json!([
            read("read-icon", "icon.png"),
            write("replace-icon", "icon.png", "replaced-after-read")
        ]),
    );
    let parsed: Value = serde_json::from_str(&after_read).unwrap();
    let last_msg = parsed["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()
        .to_string();
    assert_eq!(last_msg.matches(UNREAD).count(), 0, "{last_msg}");
    assert_eq!(
        std::fs::read_to_string(file("icon.png")).unwrap(),
        "replaced-after-read"
    );
    exit(cli);
}
