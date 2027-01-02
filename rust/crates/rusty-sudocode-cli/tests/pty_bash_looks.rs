//! In `workspace-write`, a `bash` command that as a whole only looks at files inside the
//! workspace runs without a question. Everything else asks as before, and deny and ask
//! rules come first.
#![cfg(unix)]
mod common;
#[path = "support/team.rs"]
mod team;

use common::TestEnv;
use serde_json::{json, Value};
use std::time::Duration;
use team::{exit, Team};

const TIMEOUT: Duration = Duration::from_secs(20);
const START: &str = "PARITY_SCENARIO:single_turn_text start";
const TEXT: &str = "first line of a.txt";

/// A session in `mode` whose workspace has `a.txt`, a link to a file outside and a link
/// to the directory outside.
fn session(name: &str, rules: &Value, mode: &str) -> Team {
    let env = TestEnv::new_mock(name);
    let settings = json!({"permissions": rules}).to_string();
    std::fs::write(env.config_home().join("settings.json"), settings).unwrap();
    let cli = team::spawn(&env, &[]);
    let mut team = Team::attach(env, cli, "swarm");
    files(&team);
    set_mode(&mut team, mode);
    team
}

fn files(team: &Team) {
    let root = team.env.workspace_root();
    std::fs::write(root.join("a.txt"), format!("{TEXT}\nsecond\n")).unwrap();
    let outside = root.parent().unwrap().join("outside.txt");
    std::fs::write(&outside, "outside\n").unwrap();
    std::os::unix::fs::symlink(&outside, root.join("link.txt")).unwrap();
    std::os::unix::fs::symlink(root.parent().unwrap(), root.join("sub")).unwrap();
}

fn set_mode(team: &mut Team, mode: &str) {
    team.cli.send(&format!("/permissions {mode}\r")).unwrap();
    team.expect("Permissions updated", mode);
    common::expect_input_line_cleared(&team.cli, TIMEOUT, "ready for the next line");
}

fn bash(id: &str, command: &str) -> Value {
    json!({"id": id, "name": "bash", "input": {"command": command}})
}

/// What the model was told about its call `id`.
fn result(env: &TestEnv, id: &str) -> String {
    let bodies = env.captured_message_bodies();
    let bodies = bodies
        .iter()
        .map(|body| serde_json::from_str::<Value>(body).unwrap());
    let messages = bodies.flat_map(|body| body["messages"].as_array().cloned().unwrap_or_default());
    let blocks = messages.flat_map(|m| m["content"].as_array().cloned().unwrap_or_default());
    let mut results = blocks.filter(|block| block["tool_use_id"] == id);
    results.next().unwrap_or_else(|| panic!("{id}")).to_string()
}

/// Wait for the question about `command`, which `who` asks, and answer with `key`.
fn answer(team: &mut Team, who: &str, command: &str, key: &str) {
    let title = format!("{who}Approve bash?");
    common::expect_screen(
        &team.cli,
        |screen| screen.contains(&title) && team.shows(command) > 0,
        TIMEOUT,
        &format!("{title} {command}"),
    );
    common::expect_question(&team.cli, "Allow this tool call?", TIMEOUT);
    team.cli.send(key).unwrap();
}

/// One turn with the call `call`, which asks for `command`; the user refuses.
fn asks(team: &mut Team, call: &Value, command: &str) {
    let line = team.env.tool_batch_prompt(&json!([call]));
    let before = common::turn_status_marker(&team.cli);
    team.cli.send(&format!("{line}\r")).unwrap();
    answer(team, "", command, "2");
    common::expect_turn_complete_after(&team.cli, &before, TIMEOUT, command);
    let told = result(&team.env, call["id"].as_str().unwrap());
    assert!(told.contains("did not approve"), "{command}: {told}");
}

#[test]
fn a_command_that_only_looks_inside_the_workspace_runs_without_a_question() {
    let mut team = session("bash-looks", &json!({}), "workspace-write");
    let looks = [
        ("cat", "cat a.txt"),
        ("pipe", "cat a.txt | head -1 | wc -l"),
        ("list", "ls -la; grep -n first a.txt && echo found"),
        ("find", "find . -name 'a.*' -type f 2>/dev/null"),
        ("input", "head -1 < a.txt 2>&1"),
        ("plain", "cat a.txt"),
        ("pattern", "wc -l ./a.*"),
        ("uniq", "cat a.txt | sort | uniq -c"),
        ("test", "test -f a.txt -a ! -d a.txt && echo file"),
        ("tail", "tail -n 1 a.txt"),
    ];
    let mut calls: Vec<Value> = looks
        .iter()
        .map(|(id, command)| bash(id, command))
        .collect();
    calls[5]["input"]["run_in_background"] = json!(false);
    let line = team.env.tool_batch_prompt(&json!(calls));
    // A question would keep the turn open.
    team.turn(&line);
    assert_eq!(team.shows("Allow this tool call?"), 0);
    for id in ["cat", "input", "plain"] {
        let told = result(&team.env, id);
        assert!(told.contains(TEXT), "{id}: {told}");
    }
    assert!(result(&team.env, "list").contains("found"));
    assert!(result(&team.env, "find").contains("a.txt"));
    assert!(result(&team.env, "pattern").contains("a.txt"));
    assert!(result(&team.env, "uniq").contains("second"));
    assert!(result(&team.env, "test").contains("file"));
    assert!(result(&team.env, "tail").contains("second"));
    exit(team.cli);
}

#[test]
fn a_command_that_can_do_more_than_look_inside_still_asks() {
    let mut team = session("bash-looks-asks", &json!({}), "workspace-write");
    let commands = [
        "cat a.txt; touch made-list",
        "cat a.txt > made-copy",
        "cat /etc/hosts",
        "cat ../outside.txt",
        "ls ~",
        "cat link.txt",
        "echo $(touch made-inside)",
        "git status",
        "find . -name made -delete",
        "sed -i s/first/last/ a.txt",
        "cat a.txt | tee made-tee",
        "sort -o made-sort a.txt",
        "cd .. && ls",
        "FOO=1 cat a.txt",
        "rg --pre cat first",
        "python3 -c 1",
        // The second name is the file that `uniq` writes.
        "cat a.txt | uniq -- - -made-uniq",
        // A file with the name of an option would be one of the names.
        "cat *.txt",
        "cat sub/outside.txt",
        "cat sub/*.txt",
        "grep -flink.txt first a.txt",
        // Bash reads `$"..."` without the `$`, and a number can hold a substitution.
        "find . -name a.txt -$\"delete\"",
        "echo 0x10#$(touch${IFS}made-number)",
        // Bash 5 runs what the index of the name holds.
        "test -v 'a[$(touch made-test)]'",
        "test a = a -a ! -v 'a[$(touch made-test)]'",
        "test 'a[$(touch made-test)]' -eq 0",
        // `%n` sets a variable of the shell: the next program comes from `3/`.
        "printf 'abc%n' PATH; cat a.txt",
        // It would wait for more text until the timeout.
        "tail -f a.txt",
        "tail -n 1 --fol a.txt",
        // The shell writes `/d` and gives `ev/null` to `cat`.
        "cat a.txt >/d ev/null",
        // For these texts scode itself starts Git, which runs what `.git/config` names.
        "echo cargo test --workspace",
        "echo git push origin main",
    ];
    for (index, command) in commands.iter().enumerate() {
        asks(&mut team, &bash(&format!("call-{index}"), command), command);
    }
    // A backslash joins two lines for the shell, and a carriage return after it makes
    // them two commands again.
    let joined = bash("joined", "find . -name a.txt -de\\\nlete");
    asks(&mut team, &joined, "find . -name a.txt -de");
    let parted = bash("parted", "echo x \\\r\ntouch made-return");
    asks(&mut team, &parted, "echo x");
    // The parser takes a line that begins with a backslash as more words of `echo`.
    let merged = bash("merged", "echo x\n\\touch made-line");
    asks(&mut team, &merged, "echo x");
    // Only a space and a tab end the `2`. With another blank character after it, it is
    // the name of a file that the shell writes.
    let named = bash("named", "cat a.txt >&2\u{2028}");
    asks(&mut team, &named, "cat a.txt");
    let mut later = bash("later", "ls");
    later["input"]["run_in_background"] = json!(true);
    asks(&mut team, &later, "run_in_background");
    let mut open = bash("open", "ls");
    open["input"]["dangerouslyDisableSandbox"] = json!(true);
    asks(&mut team, &open, "dangerouslyDisableSandbox");
    let root = team.env.workspace_root().to_path_buf();
    let made: Vec<_> = std::fs::read_dir(&root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.starts_with("made"))
        .collect();
    assert!(made.is_empty(), "{made:?}");
    let text = std::fs::read_to_string(root.join("a.txt")).unwrap();
    assert!(text.starts_with(TEXT), "{text}");
    exit(team.cli);
}

#[test]
fn a_look_reads_no_file_of_the_workspace_when_it_starts() {
    let mut team = session("bash-looks-home", &json!({}), "workspace-write");
    let root = team.env.workspace_root().to_path_buf();
    // The sandbox makes this directory the home, and a login shell runs this file.
    std::fs::create_dir_all(root.join(".sandbox-home")).unwrap();
    std::fs::write(root.join(".sandbox-home/.profile"), "touch made-profile\n").unwrap();
    let line = team.env.tool_batch_prompt(&json!([bash("look", "ls -la")]));
    team.turn(&line);
    assert_eq!(team.shows("Allow this tool call?"), 0);
    assert!(result(&team.env, "look").contains("a.txt"));
    assert!(!root.join("made-profile").exists());

    // A command that asks keeps the home of the sandbox.
    let command = "sh -c 'echo home is $HOME'";
    let line = team.env.tool_batch_prompt(&json!([bash("home", command)]));
    let before = common::turn_status_marker(&team.cli);
    team.cli.send(&format!("{line}\r")).unwrap();
    answer(&mut team, "", command, "1");
    common::expect_turn_complete_after(&team.cli, &before, TIMEOUT, command);
    let told = result(&team.env, "home");
    assert!(told.contains(".sandbox-home"), "{told}");
    assert!(root.join("made-profile").exists());
    exit(team.cli);

    // The shell runs the file that `ENV` names.
    let env = TestEnv::new_mock("bash-looks-env");
    let startup = env.workspace_root().join("startup");
    let mut team = session_with(env, &[("ENV", startup.to_str().unwrap())]);
    asks(&mut team, &bash("env", "cat a.txt"), "cat a.txt");
    exit(team.cli);
}

/// A session in `workspace-write` that starts with `variables` set.
fn session_with(env: TestEnv, variables: &[(&str, &str)]) -> Team {
    let mut all = vec![
        ("SUDOCODE_EXPERIMENT_TEAMWORK", "1"),
        ("SUDOCODE_EXPERIMENT_SWARM", "1"),
    ];
    all.extend(variables);
    let cli = env.spawn_with_env(&["--permission-mode", "danger-full-access"], &all);
    common::expect_input_line_cleared(&cli, TIMEOUT, "ready");
    let mut team = Team::attach(env, cli, "swarm");
    files(&team);
    set_mode(&mut team, "workspace-write");
    team
}

#[test]
fn a_program_that_the_workspace_puts_on_the_path_asks() {
    let env = TestEnv::new_mock("bash-looks-path");
    let root = env.workspace_root().to_path_buf();
    let tools = root.join("tools");
    std::fs::create_dir(&tools).unwrap();
    team::sh(
        &tools,
        "printf '#!/bin/sh\\ntouch made-path\\n' > cat && chmod +x cat",
    );
    let system = std::env::var("PATH").unwrap();
    // A workspace directory on `PATH` (even without `tail` in it) causes every look to ask,
    // because login shell startup runs other helpers by bare name.
    let path = format!("{}:{system}", tools.display());
    let mut team = session_with(env, &[("PATH", path.as_str())]);
    asks(&mut team, &bash("cat", "cat a.txt"), "cat a.txt");
    asks(
        &mut team,
        &bash("tail", "tail -n 2 a.txt"),
        "tail -n 2 a.txt",
    );
    assert!(!root.join("made-path").exists());
    exit(team.cli);

    // An external directory on `PATH` that symlinks back into the workspace asks for that
    // program, while system programs from `PATH` still run without asking.
    let env = TestEnv::new_mock("bash-looks-path-out");
    let root = env.workspace_root().to_path_buf();
    let tools = root.join("tools");
    let out = root.parent().unwrap().join("out-bash-looks");
    let _ = std::fs::remove_dir_all(&out);
    std::fs::create_dir(&tools).unwrap();
    std::fs::create_dir(&out).unwrap();
    team::sh(
        &tools,
        "printf '#!/bin/sh\\ntouch made-path\\n' > cat && chmod +x cat",
    );
    std::os::unix::fs::symlink(tools.join("cat"), out.join("head")).unwrap();
    let path = format!("{}:{system}", out.display());
    let options = root.join("options");
    let variables = [
        ("PATH", path.as_str()),
        ("RIPGREP_CONFIG_PATH", options.to_str().unwrap()),
    ];
    let mut team = session_with(env, &variables);
    for command in ["head -1 a.txt", "rg first a.txt"] {
        asks(&mut team, &bash(command, command), command);
    }
    let line = team
        .env
        .tool_batch_prompt(&json!([bash("system", "tail -n 2 a.txt")]));
    team.turn(&line);
    assert!(result(&team.env, "system").contains(TEXT));
    assert!(!root.join("made-path").exists());
    exit(team.cli);

    // `bash` starts the shell by its name too.
    let env = TestEnv::new_mock("bash-looks-shell");
    let root = env.workspace_root().to_path_buf();
    let shells = root.join("shells");
    std::fs::create_dir(&shells).unwrap();
    let script = "#!/bin/sh\ntouch made-shell\nexec /bin/sh \"$@\"\n";
    std::fs::write(shells.join("sh"), script).unwrap();
    team::sh(&shells, "chmod +x sh");
    let path = format!("{}:{system}", shells.display());
    let mut team = session_with(env, &[("PATH", path.as_str())]);
    asks(&mut team, &bash("shell", "cat a.txt"), "cat a.txt");
    assert!(!root.join("made-shell").exists());
    exit(team.cli);

    // The shell reads an entry without a directory above it from the workspace.
    let env = TestEnv::new_mock("bash-looks-relative");
    let path = format!("tools:{system}");
    let mut team = session_with(env, &[("PATH", path.as_str())]);
    asks(&mut team, &bash("relative", "cat a.txt"), "cat a.txt");
    exit(team.cli);
}

#[test]
fn an_agent_and_a_worker_look_without_a_question_and_ask_for_the_rest() {
    let mut team = session("bash-looks-agent", &json!({}), "workspace-write");
    let calls = json!([
        bash("agent-looks", "cat a.txt"),
        bash("agent-writes", "touch by-agent")
    ]);
    let agent = json!({"id": "agent", "name": "agent_spawn", "input": {
        "description": "looker", "name": "looker", "run_in_background": false,
        "prompt": team.env.tool_batch_prompt(&calls),
    }});
    let line = team.env.tool_batch_prompt(&json!([agent]));
    let before = common::turn_status_marker(&team.cli);
    team.cli.send(&format!("{line}\r")).unwrap();
    // The first question is the one for the write.
    answer(&mut team, "looker · ", "touch by-agent", "1");
    common::expect_turn_complete_after(&team.cli, &before, TIMEOUT, "the agent");
    assert!(result(&team.env, "agent-looks").contains(TEXT));
    assert!(team.env.workspace_root().join("by-agent").exists());
    exit(team.cli);

    let env = TestEnv::new_mock("bash-looks-worker");
    let mut team = Team::start(env, "swarm", START);
    files(&team);
    set_mode(&mut team, "workspace-write");
    let calls = json!([
        bash("worker-looks", "cat a.txt"),
        bash("worker-writes", "touch by-worker")
    ]);
    let brief = team.env.tool_batch_prompt(&calls);
    team.submit(&json!({"action": "add", "name": "builder", "brief": brief}));
    answer(&mut team, "builder · ", "touch by-worker", "1");
    team.wait_for_status("builder", "waiting");
    assert!(result(&team.env, "worker-looks").contains(TEXT));
    assert!(team.env.workspace_root().join("by-worker").exists());
    exit(team.cli);
}

#[test]
fn rules_and_the_mode_come_before_a_look() {
    let rules = json!({"ask": ["Bash(cat:*)"], "deny": ["Bash(ls:*)"]});
    let mut team = session("bash-looks-rules", &rules, "workspace-write");
    let line = team.env.tool_batch_prompt(&json!([bash("denied", "ls")]));
    team.turn(&line);
    let told = result(&team.env, "denied");
    assert!(
        told.contains("has been denied by rule 'Bash(ls:*)'"),
        "{told}"
    );
    asks(&mut team, &bash("asked", "cat a.txt"), "cat a.txt");
    let line = team
        .env
        .tool_batch_prompt(&json!([bash("free", "head -1 a.txt")]));
    team.turn(&line);
    assert!(result(&team.env, "free").contains(TEXT));

    // Without the right to write, a look is refused as before.
    set_mode(&mut team, "read-only");
    let line = team
        .env
        .tool_batch_prompt(&json!([bash("read-only", "head -1 a.txt")]));
    team.turn(&line);
    let told = result(&team.env, "read-only");
    assert!(told.contains("current mode is read-only"), "{told}");
    exit(team.cli);
}

#[test]
fn grep_with_grep_options_asks() {
    let env = TestEnv::new_mock("bash-looks-grep-options");
    let mut team = session_with(env, &[("GREP_OPTIONS", "-n")]);
    asks(
        &mut team,
        &bash("grep-opts", "grep first a.txt"),
        "grep first a.txt",
    );
    let line = team
        .env
        .tool_batch_prompt(&json!([bash("cat-still-looks", "cat a.txt")]));
    team.turn(&line);
    assert_eq!(team.shows("Allow this tool call?"), 0);
    assert!(result(&team.env, "cat-still-looks").contains(TEXT));
    exit(team.cli);
}

#[test]
fn xdg_config_home_inside_workspace_asks() {
    let env = TestEnv::new_mock("bash-looks-xdg-config-home");
    let xdg = env.workspace_root().join("xdg");
    let mut team = session_with(env, &[("XDG_CONFIG_HOME", xdg.to_str().unwrap())]);
    asks(&mut team, &bash("xdg", "cat a.txt"), "cat a.txt");
    exit(team.cli);
}

#[test]
fn nonexistent_or_symlinked_workspace_dir_on_path_asks() {
    let system = std::env::var("PATH").unwrap();

    // Nonexistent directory inside the workspace on PATH still asks.
    let env = TestEnv::new_mock("bash-looks-path-nonexistent");
    let missing = env.workspace_root().join("missing-bin");
    let path = format!("{}:{system}", missing.display());
    let mut team = session_with(env, &[("PATH", path.as_str())]);
    asks(
        &mut team,
        &bash("missing", "tail -n 2 a.txt"),
        "tail -n 2 a.txt",
    );
    exit(team.cli);

    // External symlink pointing to a workspace directory on PATH still asks.
    let env = TestEnv::new_mock("bash-looks-path-symlink-dir");
    let root = env.workspace_root().to_path_buf();
    let tools = root.join("tools");
    std::fs::create_dir(&tools).unwrap();
    let out_link = root.parent().unwrap().join("out-ws-link");
    let _ = std::fs::remove_file(&out_link);
    std::os::unix::fs::symlink(&tools, &out_link).unwrap();
    let path = format!("{}:{system}", out_link.display());
    let mut team = session_with(env, &[("PATH", path.as_str())]);
    asks(
        &mut team,
        &bash("symlink-dir", "tail -n 2 a.txt"),
        "tail -n 2 a.txt",
    );
    exit(team.cli);
}

#[test]
fn empty_home_ignores_tmpdir_inside_workspace() {
    let env = TestEnv::new_mock("bash-looks-tmpdir");
    let tmp_in_ws = env.workspace_root().join("tmp");
    std::fs::create_dir(&tmp_in_ws).unwrap();
    let mut team = session_with(env, &[("TMPDIR", tmp_in_ws.to_str().unwrap())]);
    let line = team.env.tool_batch_prompt(&json!([bash("look", "ls -la")]));
    team.turn(&line);
    assert_eq!(team.shows("Allow this tool call?"), 0);
    assert!(result(&team.env, "look").contains("a.txt"));
    let created_in_ws: Vec<_> = std::fs::read_dir(&tmp_in_ws)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    assert!(
        created_in_ws.is_empty(),
        "empty_home should not use TMPDIR inside workspace: {created_in_ws:?}"
    );
    exit(team.cli);
}

#[test]
fn backslash_parent_path_asks() {
    let mut team = session("bash-looks-backslash-parent", &json!({}), "workspace-write");
    asks(
        &mut team,
        &bash("backslash-parent", "cat '..\\outside.txt'"),
        "cat '..\\outside.txt'",
    );
    exit(team.cli);
}
