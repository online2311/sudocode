//! The file tools of members leave the saved run, the histories of the agents and
//! Git's own data alone.
mod common;
#[path = "support/team.rs"]
mod team;

use common::TestEnv;
use serde_json::{json, Value};
use std::time::Duration;
use team::{exit, sh, spawn, Team};

/// What the worker was told about its call `id`.
fn result(team: &Team, id: &str) -> String {
    let bodies = team.env.captured_message_bodies();
    let bodies = bodies
        .iter()
        .map(|body| serde_json::from_str::<Value>(body).unwrap());
    let messages = bodies.flat_map(|body| body["messages"].as_array().cloned().unwrap_or_default());
    let blocks = messages.flat_map(|m| m["content"].as_array().cloned().unwrap_or_default());
    let mut results = blocks.filter(|block| block["tool_use_id"] == id);
    results.next().unwrap_or_else(|| panic!("{id}")).to_string()
}

#[test]
fn a_worker_cannot_write_the_saved_run_or_git_data() {
    let env = TestEnv::new_mock("member-guard");
    let root = env.workspace_root().canonicalize().unwrap();
    sh(&root, "git init -q . && mkdir -p src sub/.git");
    let config = root.join(".git/config");
    let settings = std::fs::read_to_string(&config).unwrap();
    let mut team = Team::start(env, "swarm", "PARITY_SCENARIO:single_turn_text start");

    let transcript = common::find_session_transcript(&root.join(".scode/sessions")).unwrap();
    let snapshot = transcript.with_extension("tasks.json");
    let run = snapshot.strip_prefix(&root).unwrap().to_str().unwrap();
    let sessions = "is in the saved sessions";
    let git = "is Git's own data";
    let mut refused = vec![
        (run.to_owned(), sessions),
        (snapshot.to_str().unwrap().to_owned(), sessions),
        (format!("src/../{run}"), sessions),
        (run.to_uppercase(), sessions),
        (".scode/sessions/new/transcript.tasks.json".into(), sessions),
        (".git/config".into(), git),
        ("src/../.git/config".into(), git),
        (".GIT/config".into(), git),
        (".git/hooks/pre-commit".into(), git),
        ("sub/.git/config".into(), git),
        ("src/.git".into(), git),
    ];
    // This spelling means the same file only to some file systems. Lowercase
    // letters do not make both equal.
    let spelling = run.replace("sessions", "ſessions");
    if root.join(&spelling).exists() {
        refused.push((spelling, sessions));
    }
    let mut calls = Vec::new();
    for (index, (path, _)) in refused.iter().enumerate() {
        calls.push(json!({"id": format!("bad-{index}"), "name": "write_file",
            "input": {"path": path, "content": "OVERWRITTEN"}}));
    }
    for (id, path, old, new) in [
        ("edit-run", run, "\"collaboration\"", "\"OVERWRITTEN\""),
        ("edit-git", ".git/config", "[core]", "[OVERWRITTEN]"),
    ] {
        calls.push(json!({"id": id, "name": "edit_file",
            "input": {"path": path, "old_string": old, "new_string": new}}));
    }
    for path in ["src/a.txt", ".gitignore", ".github/a.yml"] {
        calls.push(json!({"id": path, "name": "write_file",
            "input": {"path": path, "content": "fine"}}));
    }
    let brief = team.env.tool_batch_prompt(&json!(calls));
    team.add("builder", "worker", &brief, "completed");

    let result = |id: &str| result(&team, id);
    for (index, (path, why)) in refused.iter().enumerate() {
        let result = result(&format!("bad-{index}"));
        assert!(result.contains(why), "{path}: {result}");
    }
    assert!(result("edit-run").contains(sessions));
    assert!(result("edit-git").contains(git));

    assert_eq!(std::fs::read_to_string(&config).unwrap(), settings);
    let saved = std::fs::read_to_string(&snapshot).unwrap();
    assert!(!saved.starts_with("OVERWRITTEN"), "{saved}");
    assert_eq!(team.run()["members"]["builder"]["status"], "waiting");
    assert!(!root.join("src/.git").exists());
    for path in ["src/a.txt", ".gitignore", ".github/a.yml"] {
        assert_eq!(std::fs::read_to_string(root.join(path)).unwrap(), "fine");
    }
    exit(team.cli);
}

/// The other member would go on from the changed history.
#[test]
fn a_worker_cannot_write_the_history_of_another_member() {
    let env = TestEnv::new_mock("member-guard-agents");
    let root = env.workspace_root().canonicalize().unwrap();
    let mut team = Team::start(env, "swarm", "PARITY_SCENARIO:single_turn_text start");
    let idle = "PARITY_SCENARIO:single_turn_text start";
    team.add("first", "worker", idle, "completed");
    let checkpoint = team.run()["members"]["first"]["checkpoint"].clone();
    let checkpoint = checkpoint.as_str().unwrap();
    let store = ".sudocode-agents";
    let files = [
        format!("{store}/{checkpoint}.session.jsonl"),
        format!("{store}/{checkpoint}.json"),
    ];
    let read = |path: &String| std::fs::read_to_string(root.join(path)).unwrap();
    let saved = files.each_ref().map(read);
    let write = |id: &str, path: &str| json!({"id": id, "name": "write_file", "input": {"path": path, "content": "x"}});
    let brief = team.env.tool_batch_prompt(&json!([
        write("history", &files[0]),
        write("manifest", &files[1]),
        write("new", &format!("src/../{store}/new.session.jsonl")),
        write("case", ".SUDOCODE-AGENTS/new.session.jsonl"),
        {"id": "edit", "name": "edit_file",
            "input": {"path": files[0], "old_string": checkpoint, "new_string": "x"}},
        write("beside", "src/.sudocode-agents.txt"),
        write("draft", "scratch_notes.md")
    ]));
    team.add("second", "worker", &brief, "completed");
    for id in ["history", "manifest", "new", "case", "edit"] {
        let refused = result(&team, id);
        let why = "is in the saved histories of the agents";
        assert!(refused.contains(why), "{id}: {refused}");
    }
    assert_eq!(files.each_ref().map(read), saved);
    assert!(!root.join(store).join("new.session.jsonl").exists());
    for path in ["src/.sudocode-agents.txt", ".drafts/scratch_notes.md"] {
        assert_eq!(std::fs::read_to_string(root.join(path)).unwrap(), "x");
    }
    exit(team.cli);
}

/// The file system of a session splits a path at `\` too, so such a name is
/// another spelling of a file that somebody else can own.
#[cfg(unix)]
#[test]
fn a_member_names_a_file_in_one_way() {
    let env = TestEnv::new_mock("member-guard-backslash");
    let root = env.workspace_root().canonicalize().unwrap();
    sh(&root, "git init -q . && mkdir src");
    let settings = std::fs::read_to_string(root.join(".git/config")).unwrap();
    let mut team = Team::start(env, "swarm", "PARITY_SCENARIO:single_turn_text start");
    let paths = [
        r".git\hooks\pre-commit",
        r"src\..\.git\hooks\pre-commit",
        r"src\x/../../.git/hooks/pre-commit",
        r".scode\sessions\new.tasks.json",
        r".sudocode-agents\new.session.jsonl",
        r"src\a.rs",
    ];
    let write = |id: &str, path: &str| json!({"id": id, "name": "write_file", "input": {"path": path, "content": "x"}});
    let mut calls: Vec<_> = paths.iter().map(|path| write(path, path)).collect();
    calls.push(json!({"id": "edit", "name": "edit_file",
        "input": {"path": r".git\config", "old_string": "[core]", "new_string": "[x]"}}));
    calls.push(write("fine", "src/b.rs"));
    let brief = team.env.tool_batch_prompt(&json!(calls));
    team.add("builder", "worker", &brief, "completed");

    let why = "Expected / between folders";
    for id in paths.iter().chain(&["edit"]) {
        let refused = result(&team, id);
        assert!(refused.contains(why), "{id}: {refused}");
    }
    for path in [
        ".git/hooks/pre-commit",
        ".scode/sessions/new.tasks.json",
        ".sudocode-agents/new.session.jsonl",
        "src/a.rs",
    ] {
        assert!(!root.join(path).exists(), "{path}");
    }
    let config = std::fs::read_to_string(root.join(".git/config")).unwrap();
    assert_eq!(config, settings);
    assert_eq!(std::fs::read_to_string(root.join("src/b.rs")).unwrap(), "x");

    // Nor does the coordinator assign one under another name.
    team.call(
        &json!({"action": "add", "name": "other", "brief": "x", "files": [r"src\b.rs"]}),
        why,
    );
    assert!(team.run()["members"]["other"].is_null());
    exit(team.cli);
}

/// A session that was opened by its path can be anywhere in the workspace.
#[test]
fn a_worker_cannot_write_a_run_saved_elsewhere() {
    let env = TestEnv::new_mock("member-guard-path");
    let root = env.workspace_root().canonicalize().unwrap();
    let mut cli = spawn(&env, &[]);
    let before = common::turn_status_marker(&cli);
    cli.send("PARITY_SCENARIO:single_turn_text start\r")
        .unwrap();
    common::expect_turn_complete_after(&cli, &before, Duration::from_secs(20), "first turn");
    exit(cli);
    let transcript = common::find_session_transcript(&root.join(".scode/sessions")).unwrap();
    std::fs::create_dir(root.join("kept")).unwrap();
    std::fs::rename(transcript, root.join("kept/old.jsonl")).unwrap();

    let cli = spawn(&env, &["--resume", "kept/old.jsonl"]);
    let mut team = Team::attach(env, cli, "swarm");
    team.turn("/swarm PARITY_SCENARIO:single_turn_text start");
    assert!(root.join("kept/old.tasks.json").exists());
    let edit = |id: &str, path: &str, old: &str| {
        json!({"id": id, "name": "edit_file",
            "input": {"path": path, "old_string": old, "new_string": "OVERWRITTEN"}})
    };
    let write = |path: &str| json!({"id": path, "name": "write_file", "input": {"path": path, "content": "x"}});
    let brief = team.env.tool_batch_prompt(&json!([
        edit("run", "kept/old.tasks.json", "\"collaboration\""),
        edit("transcript", "kept/old.jsonl", "\"session_meta\""),
        write("kept/old.runs/new.jsonl"),
        edit("deleted", "kept/old.completions.json", "{"),
        write("kept/old.completions/new.json"),
        write("kept/old.writers/new.lock"),
        write("kept/old.txt")
    ]));
    team.add("builder", "worker", &brief, "completed");
    for id in [
        "run",
        "transcript",
        "kept/old.runs/new.jsonl",
        "deleted",
        "kept/old.completions/new.json",
        "kept/old.writers/new.lock",
    ] {
        let refused = result(&team, id);
        assert!(
            refused.contains("is in the saved sessions"),
            "{id}: {refused}"
        );
    }
    let saved = std::fs::read(root.join("kept/old.tasks.json")).unwrap();
    let saved: Value = serde_json::from_slice(&saved).unwrap();
    assert_eq!(
        saved["collaboration"]["members"]["builder"]["status"],
        "waiting"
    );
    assert!(!root.join("kept/old.runs/new.jsonl").exists());
    // Anything else in this file makes the session useless for good.
    let binding = std::fs::read_to_string(root.join("kept/old.completions.json")).unwrap();
    assert!(!binding.contains("OVERWRITTEN"), "{binding}");
    assert_eq!(
        std::fs::read_to_string(root.join("kept/old.txt")).unwrap(),
        "x"
    );
    exit(team.cli);
}

/// A backup opened as a session also ends when its source is marked as deleted.
#[test]
fn a_worker_cannot_mark_the_source_of_a_backup_as_deleted() {
    let env = TestEnv::new_mock("member-guard-backup");
    let root = env.workspace_root().canonicalize().unwrap();
    let mut cli = spawn(&env, &[]);
    let before = common::turn_status_marker(&cli);
    cli.send("PARITY_SCENARIO:single_turn_text start\r")
        .unwrap();
    common::expect_turn_complete_after(&cli, &before, Duration::from_secs(20), "first turn");
    exit(cli);
    let transcript = common::find_session_transcript(&root.join(".scode/sessions")).unwrap();
    std::fs::create_dir(root.join("kept")).unwrap();
    let backup = "kept/old.jsonl.before-clear-1.bak";
    std::fs::rename(transcript, root.join(backup)).unwrap();

    let cli = spawn(&env, &["--resume", backup]);
    let mut team = Team::attach(env, cli, "swarm");
    team.turn("/swarm PARITY_SCENARIO:single_turn_text start");
    let mark = "kept/old.completions.json";
    let brief = team.env.tool_batch_prompt(&json!([
        {"id": "mark", "name": "write_file", "input": {"path": mark, "content": "{}"}}
    ]));
    team.add("builder", "worker", &brief, "completed");
    let refused = result(&team, "mark");
    assert!(refused.contains("is in the saved sessions"), "{refused}");
    assert!(!root.join(mark).exists());
    exit(team.cli);
}

/// The shell can show the workspace under another name than the system has.
#[cfg(unix)]
#[test]
fn a_worker_cannot_go_around_through_a_link_to_the_workspace() {
    let env = TestEnv::new_mock("member-guard-root");
    let root = env.workspace_root().canonicalize().unwrap();
    let link = root.with_extension("link");
    std::os::unix::fs::symlink(&root, &link).unwrap();
    let mut team = Team::start(env, "swarm", "PARITY_SCENARIO:single_turn_text start");
    let paths = [
        (".git/config", "is Git's own data"),
        (".scode/sessions/new.tasks.json", "is in the saved sessions"),
        (".sudocode-agents/new.json", "is in the saved histories"),
    ];
    let write = |path: &str| {
        json!({"id": path, "name": "write_file",
            "input": {"path": link.join(path), "content": "x"}})
    };
    let mut calls: Vec<_> = paths.iter().map(|(path, _)| write(path)).collect();
    calls.push(write("a.txt"));
    let brief = team.env.tool_batch_prompt(&json!(calls));
    team.add("builder", "worker", &brief, "completed");
    for (path, why) in paths {
        let refused = result(&team, path);
        assert!(refused.contains(why), "{path}: {refused}");
        assert!(!root.join(path).exists(), "{path}");
    }
    assert_eq!(std::fs::read_to_string(root.join("a.txt")).unwrap(), "x");
    std::fs::remove_file(link).unwrap();
    exit(team.cli);
}

/// The link itself is refused in any case, but what it names has another path.
#[cfg(unix)]
#[test]
fn a_worker_cannot_write_git_data_behind_a_link() {
    let env = TestEnv::new_mock("member-guard-link");
    let root = env.workspace_root().canonicalize().unwrap();
    sh(&root, "git init -q . && mv .git data && ln -s data .git");
    let settings = std::fs::read_to_string(root.join("data/config")).unwrap();
    let mut team = Team::start(env, "swarm", "PARITY_SCENARIO:single_turn_text start");
    let brief = team.env.tool_batch_prompt(&json!([
        {"id": "bad", "name": "write_file", "input": {"path": "data/config", "content": "x"}},
        {"id": "good", "name": "write_file", "input": {"path": "database/config", "content": "x"}}
    ]));
    team.add("builder", "worker", &brief, "completed");
    let refused = result(&team, "bad");
    assert!(refused.contains("is Git's own data"), "{refused}");
    let config = |dir: &str| std::fs::read_to_string(root.join(dir).join("config")).unwrap();
    assert_eq!(config("data"), settings);
    assert_eq!(config("database"), "x");
    exit(team.cli);
}
