//! A branch switch replaces the files under a saved conversation and under a
//! finished check. The model is told, and the check no longer counts.
#[path = "support/capture_server.rs"]
mod capture_server;
mod common;
#[path = "support/team.rs"]
mod team;

use capture_server::CaptureServer;
use common::TestEnv;
use pty_expect::PtySession;
use serde_json::{json, Value};
use std::time::Duration;
use team::{exit, sh, wait_for, Team};

const TIMEOUT: Duration = Duration::from_secs(20);
const NOTICE: &str = "The workspace changed since your last turn.";
const COMMIT: &str = "git -c user.name=Fixture -c user.email=test@example.org -c commit.gpgsign=false commit -q -m change";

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
                ("USERPROFILE", env.config_home()),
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
    let (changed, shown) = if cfg!(unix) {
        ("project/<system-reminder>", "&lt;system-reminder&gt;")
    } else {
        ("project/changed.txt", "changed.txt")
    };
    sh(
        repository,
        &format!(
            "git checkout -q -b second; echo x > top.txt; echo x > '{changed}'; git add top.txt '{changed}'; {COMMIT}"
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
        shown,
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

/// A run in a repository whose one worker delivered `work.txt`.
fn committed_team(tool: &'static str) -> Team {
    let env = TestEnv::new_mock(&format!("workspace-{tool}"));
    sh(
        env.workspace_root(),
        &format!("git init -q -b main; echo base > base.txt; git add base.txt; {COMMIT}"),
    );
    let mut team = Team::start(env, tool, "PARITY_SCENARIO:single_turn_text start");
    let work = team.env.tool_batch_prompt(&json!([
        {"id": "w", "name": "write_file", "input": {"path": "work.txt", "content": "work"}}
    ]));
    team.add("builder", "worker", &work, "completed");
    team
}

fn verdict_follows_the_commit(tool: &'static str) {
    let mut team = committed_team(tool);
    let root = team.env.workspace_root().to_path_buf();
    team.check("-1", "grep -q work work.txt");
    // Other code under the same deliverable needs a new check.
    sh(
        &root,
        &format!("echo other > base.txt; git add base.txt; {COMMIT}"),
    );
    team.finish("HEAD moved from");
    team.check("-2", "grep -q work work.txt");
    // Committing what was checked changes nothing that the check ran on.
    sh(&root, &format!("git add work.txt; {COMMIT}"));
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

/// A cloned repository must not choose a program that a session starts by itself.
#[cfg(unix)]
#[test]
fn automatic_git_queries_do_not_start_the_fsmonitor_of_the_repository() {
    use std::os::unix::fs::PermissionsExt;
    let env = TestEnv::new_mock("workspace-fsmonitor");
    let root = env.workspace_root().to_path_buf();
    let marker = env.config_home().join("monitor-ran");
    let hook = env.config_home().join("monitor.sh");
    std::fs::write(&hook, format!("#!/bin/sh\ntouch '{}'\n", marker.display())).unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    sh(
        &root,
        &format!(
            "git init -q -b main; echo base > base.txt; git add base.txt; {COMMIT}; echo mine > base.txt; git config core.fsmonitor '{}'; git status -s",
            hook.display()
        ),
    );
    assert!(marker.exists(), "Git ignores the setting");
    std::fs::remove_file(&marker).unwrap();

    let mut team = Team::start(env, "teamwork", "PARITY_SCENARIO:single_turn_text start");
    let work = team.env.tool_batch_prompt(&json!([
        {"id": "r", "name": "read_file", "input": {"path": "base.txt"}},
        {"id": "w", "name": "write_file", "input": {"path": "base.txt", "content": "work"}}
    ]));
    team.add("builder", "worker", &work, "completed");
    team.check("-1", "grep -q work base.txt");
    team.finish("/teamwork Verified");
    exit(team.cli);
    assert!(!marker.exists());
}

/// The snapshot dates from the start of the check, not from its end.
#[test]
fn a_switch_during_a_check_fails_it() {
    let mut team = committed_team("swarm");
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
    sh(
        &root,
        &format!("echo other > base.txt; git add base.txt; {COMMIT}; touch release"),
    );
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

const REWRITTEN: &str = "Files rewritten with the same content during this check (1): ";

/// What the coordinator got with the results of its members.
fn told(team: &Team) -> String {
    team.env.captured_message_bodies().join("\n")
}

/// The content is the same at both ends, but the check ran on another one. The
/// host cannot tell that from an install or a build, so it says what it saw.
#[test]
fn a_file_that_is_replaced_and_restored_during_a_check_is_named() {
    let mut team = committed_team("teamwork");
    let root = team.env.workspace_root().to_path_buf();
    // One command, so that its exit code proves something.
    let until = |file: &str| format!("until [ -e {file} ]; do sleep 0.05; done");
    let script = format!(
        "#!/bin/sh\nset -e\ntouch started\n{}\ngrep -q other work.txt\ntouch judged\n{}\n",
        until("replaced"),
        until("restored")
    );
    let check_sh = root.join("check.sh");
    std::fs::write(&check_sh, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&check_sh, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let brief = team.runs("./check.sh");
    team.submit(&json!({"action": "add", "name": "verify", "role": "verifier", "brief": brief}));
    wait_for(&root.join("started"));
    sh(
        &root,
        "mv work.txt kept; echo other > work.txt; touch replaced",
    );
    wait_for(&root.join("judged"));
    sh(&root, "mv kept work.txt; touch restored");
    team.expect("Sub-agent verifier verify: completed", "the check");
    let evidence = team.member("verify")["evidence"].to_string();
    assert!(evidence.contains(REWRITTEN), "{evidence}");
    assert!(evidence.contains("work.txt"), "{evidence}");
    team.cli.send("/teamwork status\r").unwrap();
    team.expect("Files rewritten with the same", "the status");
    team.turn("PARITY_SCENARIO:single_turn_text next");
    assert!(told(&team).contains(REWRITTEN));
    exit(team.cli);
}

/// An install or a generator does that, and would do it again in every repetition.
#[test]
fn a_check_that_rewrites_its_file_passes_at_the_first_try() {
    let mut team = committed_team("teamwork");
    let rewrite = "cp work.txt built && cat built > work.txt && grep -q work work.txt";
    team.check("", rewrite);
    let evidence = team.member("verify")["evidence"].to_string();
    assert!(evidence.contains(REWRITTEN), "{evidence}");
    team.finish("/teamwork Verified");
    exit(team.cli);
}

/// Findings count, and the note comes with them.
#[test]
fn findings_of_a_check_survive_a_rewritten_file() {
    let mut team = committed_team("teamwork");
    let brief = team.runs("cp work.txt built && cat built > work.txt && grep -q missing work.txt");
    team.add("verify", "verifier", &brief, "completed");
    let verify = team.member("verify");
    assert!(verify["evidence"].is_null(), "{verify}");
    assert!(verify["findings"].is_object(), "{verify}");
    team.turn("PARITY_SCENARIO:single_turn_text next");
    assert!(told(&team).contains(REWRITTEN));
    exit(team.cli);
}

/// A notice keeps only the start of a long result, so the note stands there. The
/// verdict and the findings do not depend on it.
#[test]
fn the_note_of_a_rewritten_file_comes_before_a_long_result() {
    let env = TestEnv::new_mock("workspace-long-result");
    let findings = format!("VERIFICATION_FAILED: {} END_OF_FINDINGS", "x ".repeat(3500));
    let capture = CaptureServer::new(Box::new(move |request, _| {
        let messages = request["messages"].to_string();
        let tool = |name: &str, input: Value| json!({"type": "tool_use", "id": name, "name": name, "input": input});
        let text = |text: &str| json!({"type": "text", "text": text});
        let ran = messages.contains("\"tool_result\"");
        if request["tools"].to_string().contains("\"teamwork\"") {
            let add = |name: &str, role: &str, brief: &str| {
                tool(
                    "teamwork",
                    json!({"action": "add", "name": name, "role": role, "brief": brief}),
                )
            };
            return match () {
                () if messages.contains("VERIFICATION_FAILED") => text("COORDINATOR_KNOWS"),
                () if messages.contains("CHECK_IT") => text("WAITING"),
                () if messages.contains("WORK_DONE") => add("verify", "verifier", "CHECK_IT"),
                () if messages.contains("WRITE_IT") => text("WAITING"),
                () => add("builder", "worker", "WRITE_IT"),
            };
        }
        match (messages.contains("CHECK_IT"), ran) {
            (true, false) => tool(
                "bash",
                json!({"command": "cp work.txt built && cat built > work.txt && grep -q work work.txt"}),
            ),
            (true, true) => text(&findings),
            (false, false) => tool("write_file", json!({"path": "work.txt", "content": "work"})),
            (false, true) => text("WORK_DONE"),
        }
    }));
    capture.configure_env(env.config_home());
    let mut cli = team::spawn(&env, &[]);
    cli.send("/teamwork [skip-interview] START\r").unwrap();
    cli.expect("COORDINATOR_KNOWS").unwrap();
    let bodies = capture.bodies().into_iter();
    let told = bodies.map(|body| body["messages"].to_string());
    let mut told = told.filter(|messages| messages.contains("[Result truncated"));
    let told = told.next().expect("the cut result");
    let result = &told[told
        .find("<result>Files rewritten")
        .expect("the note first")..];
    let note = result.find("VERIFICATION_FAILED").unwrap();
    assert!(result[..note].contains("work.txt"), "{}", &result[..note]);
    assert!(!result.contains("END_OF_FINDINGS"), "{result}");
    let verify = team::saved_run(&env)["members"]["verify"].clone();
    assert!(verify["evidence"].is_null(), "{verify}");
    assert!(verify["findings"].is_object(), "{verify}");
    exit(cli);
}

#[test]
fn scoped_reviewer_verdict_invalidates_when_head_moves() {
    let mut team = committed_team("teamwork");
    let root = team.env.workspace_root().to_path_buf();
    team.call(
        &json!({
            "action": "add",
            "name": "review-scoped",
            "role": "reviewer",
            "files": ["work.txt"],
            "brief": team::APPROVE
        }),
        "Sub-agent reviewer review-scoped: completed",
    );

    // Move HEAD to a commit changing base.txt outside work.txt, then run a fresh verifier.
    sh(
        &root,
        &format!("echo other > base.txt; git add base.txt; {COMMIT}"),
    );
    let verify = team.runs("grep -q work work.txt");
    team.add("verify-fresh", "verifier", &verify, "completed");

    // Finish must reject the outdated scoped review and explain that HEAD moved.
    team.finish("The result of reviewer review-scoped no longer holds: HEAD moved from");

    // A fresh scoped review at the new HEAD holds even after committing the checked file itself.
    team.call(
        &json!({
            "action": "add",
            "name": "review-scoped-2",
            "role": "reviewer",
            "files": ["work.txt"],
            "brief": team::APPROVE
        }),
        "Sub-agent reviewer review-scoped-2: completed",
    );
    sh(&root, &format!("git add work.txt; {COMMIT}"));
    team.finish("/teamwork Verified");
    exit(team.cli);
}

#[test]
fn scoped_reviewer_verdict_invalidates_when_reviewed_file_changes_without_head_move() {
    let mut team = committed_team("teamwork");
    let root = team.env.workspace_root().to_path_buf();
    team.call(
        &json!({
            "action": "add",
            "name": "review-scoped",
            "role": "reviewer",
            "files": ["work.txt"],
            "brief": team::APPROVE
        }),
        "Sub-agent reviewer review-scoped: completed",
    );

    // Mutate the reviewed file in place without moving HEAD, then run a fresh verifier.
    std::fs::write(root.join("work.txt"), "work-mutated\n").unwrap();
    let verify = team.runs("grep -q work-mutated work.txt");
    team.add("verify-fresh", "verifier", &verify, "completed");

    // Finish must reject the outdated scoped review and cite the changed file.
    let before = common::turn_status_marker(&team.cli);
    team.finish(r"The result of reviewer review-scoped no longer holds: .*work\.txt.* changed");
    common::expect_turn_complete_after(&team.cli, &before, TIMEOUT, "rejected finish turn");
    let messages = team.env.captured_message_bodies().join("\n");
    assert!(
        messages.contains("\\\"work.txt\\\" changed") || messages.contains("\"work.txt\" changed"),
        "expected changed-file reason in wire messages:\n{messages}"
    );

    // A fresh scoped review over the updated file allows finish to succeed.
    team.call(
        &json!({
            "action": "add",
            "name": "review-scoped-2",
            "role": "reviewer",
            "files": ["work.txt"],
            "brief": team::APPROVE
        }),
        "Sub-agent reviewer review-scoped-2: completed",
    );
    team.finish("/teamwork Verified");
    exit(team.cli);
}

fn git_dubious_crlf_shim_path(config_home: &std::path::Path) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let orig_path = std::env::var("PATH").unwrap_or_default();
        let real_git = std::env::split_paths(&orig_path)
            .map(|dir| dir.join("git"))
            .find(|candidate| candidate.is_file())
            .expect("locate real git binary on PATH");
        let shim_dir = config_home.join("git-shim-bin");
        std::fs::create_dir_all(&shim_dir).unwrap();
        let shim = shim_dir.join("git");
        // Simulate dubious-ownership check (requires HOME/.gitconfig safe.directory)
        // and Windows CRLF output on non-NUL-delimited workspace_mark queries.
        let script = format!(
            "#!/bin/sh\nexport GIT_TEST_ASSUME_DIFFERENT_OWNER=1\nif [ \"${{GIT_NO_LAZY_FETCH:-}}\" = \"1\" ]; then\n  case \"$*\" in\n    *-z*) exec '{}' \"$@\" ;;\n    *)\n      tmp=$(mktemp)\n      '{}' \"$@\" >\"$tmp\"\n      rc=$?\n      sed 's/$/\\r/' \"$tmp\"\n      rm -f \"$tmp\"\n      exit $rc\n      ;;\n  esac\nfi\nexec '{}' \"$@\"\n",
            real_git.display(),
            real_git.display(),
            real_git.display(),
        );
        std::fs::write(&shim, script).unwrap();
        let mut perms = std::fs::metadata(&shim).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&shim, perms).unwrap();
        format!("{}:{orig_path}", shim_dir.display())
    }
    #[cfg(not(unix))]
    {
        let _ = config_home;
        std::env::var("PATH").unwrap_or_default()
    }
}

#[test]
fn orphan_branch_transition_and_home_safe_directory_are_honored() {
    let env = TestEnv::new_mock("workspace-orphan-and-safe-dir");
    let repository = env.workspace_root();
    sh(
        repository,
        &format!("git init -q -b main; echo base > base.txt; git add base.txt; {COMMIT}"),
    );
    std::fs::write(
        env.config_home().join(".gitconfig"),
        "[safe]\n\tdirectory = *\n",
    )
    .unwrap();
    let path_env = git_dubious_crlf_shim_path(env.config_home());

    let capture = CaptureServer::new(Box::new(|_, _| json!({"type": "text", "text": "DONE"})));
    capture.configure_env(env.config_home());

    let backend = env.backend_args();
    let mut all: Vec<_> = backend.iter().map(String::as_str).collect();
    all.extend(["--permission-mode", "danger-full-access"]);
    let mut cli = common::spawn_scode_in_dir_with_env(
        repository,
        &all,
        TIMEOUT,
        &[
            ("PATH", std::path::Path::new(&path_env)),
            ("HOME", env.config_home()),
            ("USERPROFILE", env.config_home()),
            ("SUDO_CODE_CONFIG_HOME", env.config_home()),
        ],
    )
    .unwrap();
    common::expect_input_line_cleared(&cli, TIMEOUT, "ready");

    let send = |cli: &mut PtySession, prompt: &str| {
        let before = common::turn_status_marker(cli);
        cli.send(&format!("{prompt}\r")).unwrap();
        common::expect_turn_complete_after(cli, &before, TIMEOUT, prompt);
        request(&capture, prompt).1
    };
    let tasks_state = || -> Value {
        let path = common::find_session_transcript(&repository.join(".scode/sessions"))
            .unwrap()
            .with_extension("tasks.json");
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    };

    // 1. Initial turn on `main` records `workspace` mark (proving $HOME/.gitconfig
    //    safe.directory was honored and CRLF trimmed) without emitting a notice.
    let msg1 = send(&mut cli, "TURN_MAIN_1");
    assert!(!msg1.contains(NOTICE), "{msg1}");
    assert_eq!(tasks_state()["workspace"]["branch"], json!("main"));

    // 2. Switch to an unborn orphan branch and clear the index.
    sh(
        repository,
        "git checkout -q --orphan orphan_branch && git rm -rf -q --cached .",
    );
    let msg2 = send(&mut cli, "TURN_ORPHAN");
    assert!(
        msg2.contains(NOTICE),
        "leaving committed branch for orphan branch should notify: {msg2}"
    );
    assert!(
        tasks_state()["workspace"].is_null(),
        "orphan turn must clear stale state.workspace: {}",
        tasks_state()
    );

    // 3. Switch back to `main` (same commit as TURN_MAIN_1) — must detect the
    //    transition back rather than silently comparing stale Some(main) == Some(main).
    sh(repository, "git checkout -q -f main");
    let msg3 = send(&mut cli, "TURN_BACK_ON_MAIN");
    assert!(
        msg3.contains(NOTICE),
        "switching back from orphan branch to main must not suppress notice: {msg3}"
    );
    assert_eq!(tasks_state()["workspace"]["branch"], json!("main"));

    // 4. Subsequent turn on `main` is quiet, and switching to a second branch
    //    computes changed files cleanly despite CRLF `--show-prefix`.
    let msg4 = send(&mut cli, "TURN_STEADY_MAIN");
    assert!(!msg4.contains(NOTICE), "{msg4}");

    sh(
        repository,
        &format!("git checkout -q -b second; echo next > base.txt; git add base.txt; {COMMIT}"),
    );
    let msg5 = send(&mut cli, "TURN_SECOND_BRANCH");
    assert!(msg5.contains(NOTICE), "{msg5}");
    assert!(
        msg5.contains("Files that differ (1)") && msg5.contains("base.txt"),
        "CRLF rev-parse output must still list changed files: {msg5}"
    );
    exit(cli);
}

fn latest_user_request_for(capture: &CaptureServer, prompt: &str) -> String {
    capture
        .bodies()
        .into_iter()
        .rev()
        .find_map(|body| {
            let messages = body["messages"].as_array()?;
            let first_user = messages
                .iter()
                .rev()
                .find(|m| m["role"] == "user" && !m.to_string().contains("\"tool_result\""))?;
            let text = first_user.to_string();
            text.contains(prompt).then_some(text)
        })
        .unwrap_or_else(|| panic!("missing request for prompt {prompt}"))
}

#[test]
fn orphan_branch_turn_with_tools_clears_workspace_once_and_reentry_notifies() {
    let env = TestEnv::new_mock("workspace-orphan-drift");
    let repo = env.workspace_root();
    sh(
        repo,
        &format!("git init -q -b main; echo v1 > tracked.txt; git add tracked.txt; {COMMIT}"),
    );

    let capture = CaptureServer::new(Box::new(|request, _| {
        let last = request["messages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()
            .to_string();
        if !last.contains("\"tool_result\"") {
            return json!({
                "type": "tool_use",
                "id": "probe-read",
                "name": "read_file",
                "input": {"path": "tracked.txt"}
            });
        }
        json!({"type": "text", "text": "DRIFT_TURN_OK"})
    }));
    capture.configure_env(env.config_home());

    let timeout = env.timeout();
    let send_turn = |cli: &mut PtySession, prompt: &str| {
        let before = common::turn_status_marker(cli);
        cli.send(&format!("{prompt}\r")).unwrap();
        cli.expect("DRIFT_TURN_OK").unwrap();
        common::expect_turn_complete_after(cli, &before, timeout, prompt);
        latest_user_request_for(&capture, prompt)
    };

    // Turn 1 on commit-backed `main` (runs `read_file`, recording `main`'s commit mark).
    let mut cli = env.spawn(&["--permission-mode", "read-only"]);
    common::expect_input_line_cleared(&cli, timeout, "ready 1");
    let turn1 = send_turn(&mut cli, "ON_MAIN_INITIAL");
    assert!(!turn1.contains(NOTICE), "{turn1}");
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);

    // Switch externally to an unborn orphan branch (still keeping tracked.txt in working tree).
    sh(repo, "git checkout -q --orphan unborn-branch");

    // Turn 2 on `unborn-branch` (also runs `read_file`, so `used_tools == true`!):
    // MUST emit `left_notice()` once and clear `state.workspace`.
    let mut cli = env.spawn(&["--permission-mode", "read-only", "--resume", "latest"]);
    common::expect_input_line_cleared(&cli, timeout, "ready 2");
    let turn2 = send_turn(&mut cli, "ON_ORPHAN_FIRST");
    assert!(
        turn2.contains(NOTICE) && turn2.contains("unborn or unavailable HEAD"),
        "expected left_notice when entering orphan branch: {turn2}"
    );

    // Turn 3 still on `unborn-branch` (also runs `read_file`):
    // MUST NOT repeat `left_notice()`.
    let turn3 = send_turn(&mut cli, "ON_ORPHAN_SECOND");
    assert!(
        !turn3.contains(NOTICE),
        "orphan branch notice must not repeat after a tool-using turn on the orphan branch: {turn3}"
    );
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);

    // Switch externally back to commit-backed `main`.
    sh(repo, "git checkout -q -f main");

    // Turn 4 back on `main`: MUST emit `entered_notice()`.
    let mut cli = env.spawn(&["--permission-mode", "read-only", "--resume", "latest"]);
    common::expect_input_line_cleared(&cli, timeout, "ready 4");
    let turn4 = send_turn(&mut cli, "BACK_ON_MAIN");
    assert!(
        turn4.contains(NOTICE) && turn4.contains("HEAD: null ->"),
        "expected entered_notice when returning from orphan branch to main: {turn4}"
    );
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
}
