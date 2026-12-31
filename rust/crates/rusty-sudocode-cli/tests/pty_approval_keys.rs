//! An approval or a question can open while the user types. The keys that the
//! user meant for the input line never answer it, and no text gets lost.
mod common;
#[path = "support/team.rs"]
mod team;

use common::TestEnv;
use pty_expect::PtySession;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use team::{exit, wait_for, Team};

const TIMEOUT: Duration = Duration::from_secs(20);
const START: &str = "PARITY_SCENARIO:single_turn_text start";
const ASKS: &str = "Allow this tool call?";
/// The last line of a question that takes keys.
const READY: &str = "Enter confirm";

/// Ends the blocked commands even if an assertion fails first.
struct ReleaseOnDrop(PathBuf);

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        for name in ["go", "go_first", "start", "kill", "end"] {
            let _ = std::fs::write(self.0.join(name), "");
        }
    }
}

fn bash(command: &str) -> Value {
    json!({"id": command, "name": "bash", "input": {"command": command}})
}

fn block() -> Value {
    bash("touch ready; until [ -e go ]; do sleep 0.05; done")
}

fn screen(team: &Team, test: impl Fn(&str) -> bool, what: &str) {
    common::expect_screen(&team.cli, test, TIMEOUT, what);
}

fn is_ready(screen: &str) -> bool {
    screen.contains(ASKS) && screen.contains(READY)
}

/// A worker that asks for `touch approved.txt` once the file `go` exists. A
/// post wakes it after the user has lowered the permissions.
fn start(name: &str) -> (Team, PathBuf, ReleaseOnDrop) {
    let env = TestEnv::new_mock(name);
    let root = env.workspace_root().to_path_buf();
    let mut team = Team::start(env, "swarm", START);
    let release = ReleaseOnDrop(root.clone());
    let script = root.join("script.json");
    let calls = |calls: &Value| std::fs::write(&script, calls.to_string()).unwrap();
    calls(&json!([bash("true")]));
    let batch = json!({"calls_path": script});
    let brief = team
        .env
        .prompt(&format!("TOOL_BATCH:{batch}"), "tool_concurrency");
    team.add("builder", "worker", &brief, "completed");
    calls(&json!([bash("touch approved.txt")]));
    let post =
        json!({"id": "post", "name": "swarm_post_message", "input": {"text": "@builder go on"}});
    // It works on, so its result starts no turn.
    let end = bash("until [ -e end ]; do sleep 0.05; done");
    let brief = team.env.tool_batch_prompt(&json!([block(), post, end]));
    team.submit(&json!({"action": "add", "name": "poster", "brief": brief}));
    wait_for(&root.join("ready"));
    team.cli.send("/permissions workspace-write\r").unwrap();
    team.expect("Permissions updated", "workspace-write");
    common::expect_input_line_cleared(&team.cli, TIMEOUT, "the line before the approval");
    (team, root, release)
}

fn go(root: &Path) {
    std::fs::write(root.join("go"), "").unwrap();
}

/// Press Enter again and again, as a held key does.
fn hold_enter(cli: &mut PtySession, time: Duration) {
    let end = Instant::now() + time;
    while Instant::now() < end {
        cli.send("\r").unwrap();
        std::thread::sleep(Duration::from_millis(30));
    }
}

fn is_sent(env: &TestEnv, text: &str) -> bool {
    env.captured_message_bodies()
        .iter()
        .any(|body| body.contains(text))
}

fn finish(team: Team, root: &Path) {
    wait_for(&root.join("approved.txt"));
    exit(team.cli);
}

#[test]
fn a_command_that_the_user_types_does_not_approve_the_command_of_a_member() {
    let (mut team, root, _release) = start("approval-keys-typing");
    team.cli.send("/swarm sta").unwrap();
    screen(&team, |s| s.contains("/swarm sta"), "the typed text");
    go(&root);
    screen(
        &team,
        |s| s.contains(ASKS) && s.contains("❯ /swarm sta"),
        "the text below the approval",
    );
    // The user can take a while for the next key.
    std::thread::sleep(Duration::from_secs(1));
    team.cli.send("tus").unwrap();
    screen(&team, |s| s.contains("❯ /swarm status"), "the whole text");
    assert!(!team.cli.render(common::screen_contents).contains(READY));
    team.cli.send("\r").unwrap();
    team.expect("/swarm Running", "the status of the run");
    assert!(!root.join("approved.txt").exists());
    screen(&team, is_ready, "the approval after the command");
    team.cli.send("/tasks\r").unwrap();
    team.expect("Answer the question before", "why no tasks open");
    screen(&team, is_ready, "the approval after the refused command");
    team.cli.send("1").unwrap();
    finish(team, &root);
}

#[test]
fn enter_around_the_opening_of_an_approval_does_not_approve() {
    let (mut team, root, _release) = start("approval-keys-enter");
    go(&root);
    let mut shown = None;
    let deadline = Instant::now() + TIMEOUT;
    while shown.is_none_or(|at: Instant| at.elapsed() < Duration::from_secs(1)) {
        assert!(Instant::now() < deadline, "the approval");
        team.cli.send("\r").unwrap();
        std::thread::sleep(Duration::from_millis(30));
        if shown.is_none() && team.cli.render(common::screen_contents).contains(ASKS) {
            shown = Some(Instant::now());
        }
    }
    assert!(team.cli.render(common::screen_contents).contains(ASKS));
    assert!(!root.join("approved.txt").exists());

    // A command that starts after the approval took the keys is no answer.
    screen(&team, is_ready, "the approval");
    team.cli.send("/swarm status\r").unwrap();
    team.expect("/swarm Running", "the status of the run");
    assert!(!root.join("approved.txt").exists());
    screen(&team, is_ready, "the approval after the command");
    team.cli.send("\r").unwrap();
    finish(team, &root);
}

#[test]
fn an_unfinished_message_comes_back_after_the_answer() {
    let (mut team, root, _release) = start("approval-keys-draft");
    team.cli.send("Please add an exam").unwrap();
    screen(&team, |s| s.contains("❯ Please add an exam"), "the text");
    go(&root);
    screen(
        &team,
        |s| s.contains(ASKS) && s.contains("Alt+Q answer here"),
        "how to answer",
    );
    team.cli.send("\x1b[1;2D").unwrap();
    screen(&team, is_ready, "the approval with the keys");
    team.cli.send("\x1b[B").unwrap();
    screen(&team, |s| s.contains("> [2] Deny"), "the other choice");
    team.cli.send("\x1b[A\r").unwrap();
    wait_for(&root.join("approved.txt"));
    screen(
        &team,
        |s| !s.contains(ASKS) && s.contains("❯ Please add an exam"),
        "the text after the answer",
    );
    team.turn("ple to the README");
    let bodies = team.env.captured_message_bodies();
    let message = "Please add an example to the README";
    assert!(bodies.iter().any(|body| body.contains(message)));
    exit(team.cli);
}

/// The key that answered and the next one come from the same movement.
#[test]
fn enter_after_an_answer_does_not_send_the_unfinished_message() {
    let (mut team, root, _release) = start("approval-keys-answer-enter");
    team.cli.send("Please add an exam").unwrap();
    screen(&team, |s| s.contains("❯ Please add an exam"), "the text");
    go(&root);
    screen(&team, |s| s.contains("Alt+Q answer here"), "how to answer");
    team.cli.send("\x1bq").unwrap();
    screen(&team, is_ready, "the approval with the keys");
    team.cli.send("1").unwrap();
    std::thread::sleep(Duration::from_millis(100));
    hold_enter(&mut team.cli, Duration::from_secs(1));
    wait_for(&root.join("approved.txt"));
    screen(
        &team,
        |s| !s.contains(ASKS) && s.contains("❯ Please add an exam"),
        "the text after the answer",
    );
    assert!(!is_sent(&team.env, "Please add an exam"));
    std::thread::sleep(Duration::from_millis(600));
    team.turn("");
    assert!(is_sent(&team.env, "Please add an exam"));
    exit(team.cli);
}

/// Nothing runs but the member, and the keys are for the line.
#[test]
fn escape_and_ctrl_c_in_the_line_do_not_refuse_the_command_of_a_member() {
    let (mut team, root, _release) = start("approval-keys-escape");
    team.cli.send("Please").unwrap();
    screen(&team, |s| s.contains("❯ Please"), "the text");
    go(&root);
    screen(&team, |s| s.contains("Alt+Q answer here"), "how to answer");
    team.cli.send("\x1b").unwrap();
    std::thread::sleep(Duration::from_millis(300));
    screen(&team, |s| s.contains(ASKS), "the approval after Escape");
    team.cli.send("\x03").unwrap();
    screen(
        &team,
        |s| is_ready(s) && !s.contains("❯ Please"),
        "the approval after the text is gone",
    );
    team.cli.send("1").unwrap();
    wait_for(&root.join("approved.txt"));
    exit(team.cli);
}

#[test]
fn escape_in_the_line_stops_the_turn_and_keeps_the_approval_of_a_member() {
    let (mut team, root, _release) = start("approval-keys-escape-turn");
    let mut call = bash("true");
    call["stream_wait_for"] = json!(root.join("start"));
    call["stream_pause_at"] = json!("arguments");
    let line = team.env.tool_batch_prompt(&json!([call]));
    team.cli.send(&format!("{line}\r")).unwrap();
    wait_for(&root.join("start.ready"));
    team.cli.send("Please").unwrap();
    screen(&team, |s| s.contains("❯ Please"), "the text");
    go(&root);
    screen(&team, |s| s.contains("Alt+Q answer here"), "how to answer");
    team.cli.send("\x1b").unwrap();
    screen(&team, |s| s.contains("Cancelled"), "the end of the turn");
    screen(
        &team,
        |s| s.contains(ASKS) && s.contains("❯ Please"),
        "the approval after the turn",
    );
    team.cli.send("\x1bq").unwrap();
    screen(&team, is_ready, "the approval with the keys");
    team.cli.send("1").unwrap();
    wait_for(&root.join("approved.txt"));
    team.cli.send("\x15").unwrap();
    exit(team.cli);
}

#[test]
fn escape_in_the_line_stops_the_turn_together_with_its_own_question() {
    let env = TestEnv::new_mock("approval-keys-escape-own");
    let root = env.workspace_root().to_path_buf();
    let mut cli = env.spawn_with_env(&["--permission-mode", "danger-full-access"], &[]);
    let _release = ReleaseOnDrop(root.clone());
    common::expect_input_line_cleared(&cli, TIMEOUT, "ready");
    let question = json!({"id": "ask", "name": "AskUserQuestion", "input": {
        "questions": [{"id": "color", "prompt": "Which color?", "options": [
            {"label": "Red", "value": "red"}, {"label": "Blue", "value": "blue"}
        ]}]
    }});
    let line = env.tool_batch_prompt(&json!([block(), question]));
    cli.send(&format!("{line}\r")).unwrap();
    wait_for(&root.join("ready"));
    cli.send("Please").unwrap();
    common::expect_screen(&cli, |s| s.contains("❯ Please"), TIMEOUT, "the text");
    go(&root);
    common::expect_screen(
        &cli,
        |s| s.contains("[2] Blue") && s.contains("Alt+Q answer here"),
        TIMEOUT,
        "how to answer",
    );
    cli.send("\x1b").unwrap();
    common::expect_screen(
        &cli,
        |s| s.contains("Cancelled") && !s.contains("[2] Blue") && s.contains("❯ Please"),
        TIMEOUT,
        "the text after the turn",
    );
    cli.send("\x15").unwrap();
    exit(cli);
}

#[test]
fn escape_refuses_the_command_of_a_member_once_the_approval_has_the_keys() {
    let (mut team, root, _release) = start("approval-keys-refuse");
    go(&root);
    screen(&team, |s| s.contains(ASKS), "the approval");
    // This key is for the options, and calls up no old message.
    team.cli.send("\x1b[A").unwrap();
    screen(&team, is_ready, "the approval with the keys");
    team.cli.send("\x1b").unwrap();
    screen(&team, |s| !s.contains(ASKS), "the refused approval");
    assert!(!root.join("approved.txt").exists());
    exit(team.cli);
}

#[test]
fn keys_for_a_picker_do_not_reach_the_approval_that_replaces_it() {
    let (mut team, root, _release) = start("approval-keys-picker");
    team.cli.send("/model\r").unwrap();
    screen(&team, |s| s.contains("\u{1f50d}"), "the picker");
    go(&root);
    screen(&team, |s| s.contains(ASKS), "the approval");
    team.cli.send("son").unwrap();
    hold_enter(&mut team.cli, Duration::from_secs(1));
    screen(&team, is_ready, "the approval with the keys");
    assert!(!root.join("approved.txt").exists());
    let shown = team.cli.render(common::screen_contents);
    assert!(!shown.contains("❯ son"), "{shown}");
    team.cli.send("1").unwrap();
    wait_for(&root.join("approved.txt"));
    common::expect_input_line_cleared(&team.cli, TIMEOUT, "no text of the picker");
    exit(team.cli);
}

/// The engine can take back a question whose answer is still on its way.
#[test]
fn an_answer_does_not_reach_the_approval_after_the_one_it_was_for() {
    let env = TestEnv::new_mock("approval-keys-withdrawn");
    let root = env.workspace_root().to_path_buf();
    let _release = ReleaseOnDrop(root.clone());
    let agents = root.join(".nexus/sudocode/agents");
    std::fs::create_dir_all(&agents).unwrap();
    std::fs::write(
        agents.join("killer.md"),
        "---\nname: killer\ndescription: ends agents\ntools: [bash, pid_kill]\n---\nEnd it.\n",
    )
    .unwrap();
    let mut cli = env.spawn_with_env(&["--permission-mode", "danger-full-access"], &[]);
    common::expect_input_line_cleared(&cli, TIMEOUT, "ready");
    let gated = |file: &str, mut call: Value| {
        call["stream_wait_for"] = json!(root.join(file));
        call
    };
    let script = |name: &str| root.join(format!("{name}.json"));
    let set = |name: &str, calls: &Value| {
        std::fs::write(script(name), calls.to_string()).unwrap();
    };
    set(
        "first",
        &json!([gated("go_first", bash("touch first.txt"))]),
    );
    set("second", &json!([gated("go", bash("touch second.txt"))]));
    let spawn = |name: &str, kind: &str| {
        let calls = json!({"calls_path": script(name)});
        let prompt = env.prompt(&format!("TOOL_BATCH:{calls}"), "tool_concurrency");
        json!({"id": name, "name": "agent_spawn", "input": {
            "description": name, "name": name, "subagent_type": kind,
            "prompt": prompt, "run_in_background": true
        }})
    };
    let turn = |cli: &mut PtySession, calls: &Value| {
        let before = common::turn_status_marker(cli);
        let line = env.tool_batch_prompt(calls);
        cli.send(&format!("{line}\r")).unwrap();
        common::expect_turn_complete_after(cli, &before, TIMEOUT, "the agents run");
    };
    // It waits for its first call, so the file can still get the other one.
    set("killer", &json!([gated("start", bash("true"))]));
    turn(&mut cli, &json!([spawn("killer", "killer")]));
    cli.send("/permissions workspace-write\r").unwrap();
    common::expect_screen(&cli, |s| s.contains("Permissions updated"), TIMEOUT, "mode");
    turn(&mut cli, &json!([spawn("second", "general-purpose")]));
    turn(&mut cli, &json!([spawn("first", "general-purpose")]));
    let first = std::fs::read_dir(root.join(".sudocode-agents"))
        .unwrap()
        .filter_map(|entry| std::fs::read(entry.unwrap().path()).ok())
        .filter_map(|text| serde_json::from_slice::<Value>(&text).ok())
        .find(|agent| agent["description"] == "first")
        .unwrap();
    let kill = json!({"id": "kill", "name": "pid_kill", "input": {"pid": first["agentId"]}});
    set(
        "killer",
        &json!([gated("start", bash("true")), gated("kill", kill)]),
    );
    std::fs::write(root.join("go_first"), "").unwrap();
    std::fs::write(root.join("start"), "").unwrap();

    common::expect_question(&cli, ASKS, TIMEOUT);
    std::fs::write(root.join("go"), "").unwrap();
    common::expect_screen(
        &cli,
        |s| s.contains("2 waiting on you"),
        TIMEOUT,
        "the second approval in the queue",
    );
    // The REPL reads no answer before this command ends.
    cli.send("!touch shell; until [ -e end ]; do sleep 0.05; done\r")
        .unwrap();
    wait_for(&root.join("shell"));
    common::expect_question(&cli, ASKS, TIMEOUT);
    cli.send("1").unwrap();
    common::expect_screen(&cli, |s| !s.contains(ASKS), TIMEOUT, "the answer");
    std::fs::write(root.join("kill"), "").unwrap();
    common::expect_question(&cli, ASKS, TIMEOUT);
    std::fs::write(root.join("end"), "").unwrap();
    common::expect_screen(
        &cli,
        |s| s.contains("the question is gone"),
        TIMEOUT,
        "what became of the answer",
    );
    assert!(!root.join("first.txt").exists());
    assert!(!root.join("second.txt").exists());
    common::expect_question(&cli, ASKS, TIMEOUT);
    cli.send("1").unwrap();
    wait_for(&root.join("second.txt"));
    exit(cli);
}

#[test]
fn a_text_stays_when_the_approval_closes_by_itself() {
    let (mut team, root, _release) = start("approval-keys-closed");
    go(&root);
    screen(&team, is_ready, "the approval");
    team.cli.send("\x1b[200~1 pasted\x1b[201~").unwrap();
    screen(&team, |s| s.contains("❯ 1 pasted"), "the pasted text");
    team.cli.send("\x15/swarm stop\rKeep this").unwrap();
    screen(
        &team,
        |s| !s.contains(ASKS) && s.contains("❯ Keep this"),
        "the text after the approval is gone",
    );
    team.turn(" text");
    let bodies = team.env.captured_message_bodies();
    assert!(bodies.iter().any(|body| body.contains("Keep this text")));
    assert!(!root.join("approved.txt").exists());
    exit(team.cli);
}

#[test]
fn a_message_that_the_user_types_does_not_answer_a_question() {
    let env = TestEnv::new_mock("approval-keys-question");
    let root = env.workspace_root().to_path_buf();
    let mut cli = env.spawn_with_env(&["--permission-mode", "danger-full-access"], &[]);
    let _release = ReleaseOnDrop(root.clone());
    common::expect_input_line_cleared(&cli, TIMEOUT, "ready");
    let question = json!({"id": "ask", "name": "AskUserQuestion", "input": {
        "questions": [{"id": "color", "prompt": "Which color?", "options": [
            {"label": "Red", "value": "red"}, {"label": "Blue", "value": "blue"}
        ]}]
    }});
    let line = env.tool_batch_prompt(&json!([block(), question]));
    let before = common::turn_status_marker(&cli);
    cli.send(&format!("{line}\r")).unwrap();
    wait_for(&root.join("ready"));
    cli.send("Also check the tests").unwrap();
    common::expect_screen(
        &cli,
        |s| s.contains("❯ Also check the tests"),
        TIMEOUT,
        "the text",
    );
    go(&root);
    common::expect_screen(
        &cli,
        |s| s.contains("Which color?") && s.contains("❯ Also check the tests"),
        TIMEOUT,
        "the text below the question",
    );
    cli.send("\r").unwrap();
    common::expect_screen(
        &cli,
        |s| s.contains("[2] Blue") && s.contains("quick select"),
        TIMEOUT,
        "the question after the message",
    );
    cli.send("2").unwrap();
    common::expect_turn_complete_after(&cli, &before, TIMEOUT, "the turn");
    let bodies = env.captured_message_bodies();
    let last = bodies.last().unwrap();
    assert!(last.contains("blue"), "{last}");
    assert!(bodies.iter().any(|b| b.contains("Also check the tests")));
    exit(cli);
}

#[test]
fn a_second_enter_does_not_answer_the_next_field() {
    let env = TestEnv::new_mock("approval-keys-fields");
    let mut cli = env.spawn_with_env(&["--permission-mode", "danger-full-access"], &[]);
    common::expect_input_line_cleared(&cli, TIMEOUT, "ready");
    let field = |id: &str, prompt: &str| {
        json!({"id": id, "prompt": prompt, "options": [
            {"label": "Red", "value": "red"}, {"label": "Blue", "value": "blue"}
        ]})
    };
    let question = json!({"id": "ask", "name": "AskUserQuestion", "input": {
        "questions": [field("one", "Which front?"), field("two", "Which back?")]
    }});
    let line = env.tool_batch_prompt(&json!([question]));
    let before = common::turn_status_marker(&cli);
    cli.send(&format!("{line}\r")).unwrap();
    common::expect_question(&cli, "Which front?", TIMEOUT);
    hold_enter(&mut cli, Duration::from_secs(1));
    common::expect_question(&cli, "Which back?", TIMEOUT);
    // Any other key acts at once.
    cli.send("2").unwrap();
    common::expect_turn_complete_after(&cli, &before, TIMEOUT, "the turn");
    let bodies = env.captured_message_bodies();
    let last = bodies.last().unwrap();
    assert!(last.contains("red") && last.contains("blue"), "{last}");
    exit(cli);
}
