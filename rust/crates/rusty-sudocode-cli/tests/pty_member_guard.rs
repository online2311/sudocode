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

#[cfg(unix)]
fn result_text(team: &Team, id: &str) -> String {
    let block: Value = serde_json::from_str(&result(team, id)).unwrap();
    match &block["content"] {
        Value::String(text) => text.clone(),
        parts => parts[0]["text"].as_str().unwrap().to_owned(),
    }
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

    let mut team = Team::resume(env, "kept/old.jsonl", "swarm");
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

    let mut team = Team::resume(env, backup, "swarm");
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

/// Even in a plain run without restricted channels, saved histories stay
/// withheld from `read_file`, `grep_search`, and `glob_search` across alternate path
/// spellings and symlinks, while non-withheld outside-workspace files stay
/// readable.
#[cfg(unix)]
#[allow(clippy::too_many_lines)]
#[test]
fn a_worker_cannot_read_or_search_saved_histories_even_without_restricted_channels() {
    let env = TestEnv::new_mock("member-guard-read-search");
    let root = env.workspace_root().canonicalize().unwrap();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/public.txt"), "PUBLIC_OK\n").unwrap();

    let outside_dir = tempfile::tempdir().unwrap();
    let outside_file = outside_dir.path().join("outside.txt");
    std::fs::write(&outside_file, "OUTSIDE_READ_OK\n").unwrap();

    let link_ws = root.with_extension("readlink");
    std::os::unix::fs::symlink(&root, &link_ws).unwrap();

    let mut team = Team::start(env, "swarm", "PARITY_SCENARIO:single_turn_text start");
    team.add(
        "first",
        "worker",
        "PARITY_SCENARIO:single_turn_text start",
        "completed",
    );
    let checkpoint = team.run()["members"]["first"]["checkpoint"]
        .as_str()
        .unwrap()
        .to_owned();
    let agent_hist = format!(".sudocode-agents/{checkpoint}.session.jsonl");
    let transcript = common::find_session_transcript(&root.join(".scode/sessions")).unwrap();
    let snapshot = transcript.with_extension("tasks.json");
    let snapshot_rel = snapshot
        .strip_prefix(&root)
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();

    // Symlinks inside the workspace pointing to saved histories.
    std::os::unix::fs::symlink(root.join(".sudocode-agents"), root.join("leak_agents")).unwrap();
    std::os::unix::fs::symlink(root.join(".scode/sessions"), root.join("leak_sessions")).unwrap();
    std::os::unix::fs::symlink(&snapshot, root.join("leak_file.json")).unwrap();

    let read =
        |id: &str, path: Value| json!({"id": id, "name": "read_file", "input": {"path": path}});
    let grep = |id: &str, input: Value| json!({"id": id, "name": "grep_search", "input": input});
    let glob = |id: &str, input: Value| json!({"id": id, "name": "glob_search", "input": input});

    let calls = vec![
        // Legitimate outside-workspace read & search must remain allowed.
        read("ok-outside-read", json!(outside_file)),
        grep(
            "ok-outside-grep",
            json!({"pattern": "OUTSIDE_READ_OK", "path": outside_file}),
        ),
        // Withheld read_file paths (plain run, \, case, .., workspace link, inner links).
        read("r-agent", json!(agent_hist)),
        read("r-snap", json!(snapshot_rel)),
        read("r-backslash", json!(r".sudocode-agents\new.session.jsonl")),
        read(
            "r-case",
            json!(format!(".SUDOCODE-AGENTS/{checkpoint}.session.jsonl")),
        ),
        read("r-dotdot", json!("src/../.SCODE/SESSIONS/new.tasks.json")),
        read("r-ws-link", json!(link_ws.join(&snapshot_rel))),
        read(
            "r-inner-agents",
            json!(format!("leak_agents/{checkpoint}.session.jsonl")),
        ),
        read("r-inner-file", json!("leak_file.json")),
        // Explicit grep_search targeting withheld paths must refuse with reason.
        grep(
            "g-agents",
            json!({"pattern": ".", "path": ".sudocode-agents"}),
        ),
        grep(
            "g-case",
            json!({"pattern": ".", "path": ".SUDOCODE-AGENTS"}),
        ),
        grep(
            "g-dotdot",
            json!({"pattern": ".", "path": "src/../.scode/sessions"}),
        ),
        grep("g-inner", json!({"pattern": ".", "path": "leak_agents"})),
        grep(
            "g-ws-link",
            json!({"pattern": ".", "path": link_ws.join(".sudocode-agents")}),
        ),
        grep(
            "g-backslash",
            json!({"pattern": ".", "path": r".sudocode-agents\sub"}),
        ),
        // Broad grep_search over workspace root must not find withheld content (including via symlinks).
        grep(
            "g-root",
            json!({"pattern": "The answer [i]s 4", "output_mode": "files_with_matches", "type": "jsonl"}),
        ),
        // Explicit glob_search targeting withheld paths/patterns must refuse with reason.
        glob(
            "gl-path",
            json!({"path": ".sudocode-agents", "pattern": "*"}),
        ),
        glob("gl-pat", json!({"pattern": ".sudocode-agents/*"})),
        glob("gl-case", json!({"pattern": ".SUDOCODE-AGENTS/*"})),
        glob("gl-dotdot", json!({"pattern": "src/../.scode/sessions/**"})),
        glob("gl-inner", json!({"pattern": "leak_agents/*"})),
        glob("gl-backslash", json!({"pattern": r".sudocode-agents\*"})),
        glob(
            "gl-ws-link",
            json!({"path": link_ws.join(".scode/sessions"), "pattern": "*"}),
        ),
        // Broad glob_search over workspace root must exclude withheld files & symlinks into them.
        glob("gl-root", json!({"pattern": "**/*"})),
    ];

    let brief = team.env.tool_batch_prompt(&json!(calls));
    team.add("inspector", "worker", &brief, "completed");

    let ok_read = result_text(&team, "ok-outside-read");
    assert!(ok_read.contains("OUTSIDE_READ_OK"), "{ok_read}");
    let ok_grep = result_text(&team, "ok-outside-grep");
    assert!(
        ok_grep.contains(outside_file.to_str().unwrap()),
        "{ok_grep}"
    );

    for id in [
        "r-agent",
        "r-snap",
        "r-case",
        "r-dotdot",
        "r-ws-link",
        "r-inner-agents",
        "r-inner-file",
        "g-agents",
        "g-case",
        "g-dotdot",
        "g-inner",
        "g-ws-link",
        "gl-path",
        "gl-pat",
        "gl-case",
        "gl-dotdot",
        "gl-inner",
        "gl-ws-link",
    ] {
        let out = result(&team, id);
        assert!(out.contains("saved histories"), "{id}: {out}");
    }
    for id in ["r-backslash", "g-backslash", "gl-backslash"] {
        let out = result(&team, id);
        assert!(
            out.contains("saved histories") || out.contains("Expected / between folders"),
            "{id}: {out}"
        );
    }

    let grep_root_text = result_text(&team, "g-root");
    let grep_root: Value =
        serde_json::from_str(&grep_root_text).unwrap_or_else(|e| panic!("{e}: {grep_root_text}"));
    assert_eq!(grep_root["numFiles"], 0, "{grep_root}");

    let glob_root_text = result_text(&team, "gl-root");
    let glob_root: Value =
        serde_json::from_str(&glob_root_text).unwrap_or_else(|e| panic!("{e}: {glob_root_text}"));
    let files = glob_root["filenames"].as_array().unwrap();
    for file in files {
        let s = file.as_str().unwrap();
        assert!(
            !s.contains(".scode/sessions")
                && !s.contains(".sudocode-agents")
                && !s.contains("leak_agents")
                && !s.contains("leak_sessions")
                && !s.contains("leak_file"),
            "withheld file leaked in glob_search: {s}"
        );
    }

    std::fs::remove_file(link_ws).unwrap();
    exit(team.cli);
}
