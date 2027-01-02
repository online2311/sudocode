//! The coordinator can publish and inspect durable board messages.
mod common;
use common::TestEnv;
use std::time::Duration;

#[cfg(unix)]
#[test]
fn verifier_evidence_is_bound_to_the_delivered_file() {
    use serde_json::json;
    for changed in [true, false] {
        let env = TestEnv::new_mock("swarm-artifact");
        let mut cli = env.spawn_with_env(
            &["--permission-mode", "danger-full-access"],
            &[("SUDOCODE_EXPERIMENT_SWARM", "1")],
        );
        cli.set_default_timeout(Duration::from_secs(20));
        common::expect_input_line_cleared(&cli, Duration::from_secs(15), "ready");
        let artifact = env.workspace_root().join("result.txt");
        std::fs::write(&artifact, "first").unwrap();
        let task = env.tool_batch_prompt(&json!([{
            "id":"build","name":"swarm","input":{"action":"add","name":"builder",
            "files":["result.txt"],"brief":"PARITY_SCENARIO:single_turn_text Report result.txt"}
        }]));
        cli.send(&format!("/swarm {task}\r")).unwrap();
        cli.expect("Sub-agent worker builder: completed").unwrap();
        let check = env.tool_batch_prompt(&json!([{
            "id":"read","name":"bash","input":{"command":"grep -q first result.txt"}
        }]));
        let verify=env.tool_batch_prompt(&json!([{
            "id":"verify","name":"swarm","input":{"action":"add","name":"inspector","role":"verifier","brief":check}
        }]));
        cli.send(&format!("{verify}\r")).unwrap();
        cli.expect("Sub-agent verifier inspector: completed")
            .unwrap();
        cli.send("/swarm status\r").unwrap();
        cli.expect("evidence `grep -q first result.txt`").unwrap();
        if changed {
            std::fs::write(&artifact, "later").unwrap();
        }
        let finish = env.tool_batch_prompt(
            &json!([{"id":"finish","name":"swarm","input":{"action":"finish"}}]),
        );
        cli.send(&format!("{finish}\r")).unwrap();
        cli.expect(if changed {
            "\\\"result.txt\\\" changed"
        } else {
            "/swarm Verified"
        })
        .unwrap();
        cli.send("/exit\r").unwrap();
        assert_eq!(cli.expect_eof().unwrap(), 0);
    }
}

#[test]
fn board_commits_posts_and_rejects_overlapping_runs() {
    let env = TestEnv::new_mock("swarm-board");
    let mut cli = env.spawn_with_env(&[], &[("SUDOCODE_EXPERIMENT_SWARM", "1")]);
    cli.set_default_timeout(Duration::from_secs(20));
    common::expect_input_line_cleared(&cli, Duration::from_secs(15), "ready");
    let before = common::turn_status_marker(&cli);
    let batch = serde_json::json!([{"id":"post-a","name":"swarm_post_message","input":{"text":"take ownership"}}]);
    let task = env.prompt(&format!("Run TOOL_BATCH:{batch}"), "tool_concurrency");
    cli.send(&format!("/swarm {task}\r")).unwrap();
    common::expect_turn_complete_after(&cli, &before, Duration::from_secs(20), "board post");
    cli.send("/swarm board\r").unwrap();
    cli.expect("#1 coordinator take ownership").unwrap();
    cli.send("/swarm another assignment\r").unwrap();
    cli.expect("Active run").unwrap();
    cli.send("/swarm stop\r").unwrap();
    cli.expect("Stopped").unwrap();
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
}

#[test]
fn a_command_word_alone_does_not_start_a_run() {
    let env = TestEnv::new_mock("swarm-command-word");
    let mut cli = env.spawn_with_env(
        &[],
        &[
            ("SUDOCODE_EXPERIMENT_SWARM", "1"),
            ("SUDOCODE_EXPERIMENT_TEAMWORK", "1"),
        ],
    );
    cli.set_default_timeout(Duration::from_secs(20));
    common::expect_input_line_cleared(&cli, Duration::from_secs(15), "ready");
    for (command, usage) in [
        ("/swarm accept", "Usage: /teamwork accept. "),
        ("/swarm help", "Usage: /swarm <task>. "),
        ("/teamwork deliver", "Usage: /teamwork deliver <text>. "),
        ("/teamwork spec", "Usage: /teamwork spec <JSON>. "),
    ] {
        cli.send(&format!("{command}\r")).unwrap();
        cli.expect(usage).unwrap();
    }
    cli.send("/swarm status\r").unwrap();
    cli.expect("No /swarm run").unwrap();
    assert_eq!(env.model_request_count(), 0);
    cli.send("/teamwork -- deliver\r").unwrap();
    cli.expect(r"Review this assignment:\s+deliver").unwrap();
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
}

#[cfg(unix)]
fn checkpoint_count(directory: &std::path::Path) -> usize {
    std::fs::read_dir(directory)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|s| s == "jsonl"))
        .count()
}

#[cfg(unix)]
fn settled_agent_id(sessions: &std::path::Path, name: &str, count: usize) -> Option<String> {
    let transcript = common::find_session_transcript(sessions)?;
    let bytes = std::fs::read(transcript.with_extension("tasks.json")).ok()?;
    let state = serde_json::from_slice::<serde_json::Value>(&bytes).ok()?;
    let member = &state["collaboration"]["members"][name];
    (member["generation"] == count && member["status"] == "waiting")
        .then(|| member["agent_id"].as_str().map(str::to_owned))
        .flatten()
}

#[cfg(unix)]
fn send_turn(cli: &mut pty_expect::PtySession, ended: &mut bool, line: &str, label: &str) {
    if *ended {
        common::expect_screen(
            cli,
            |s| !common::turn_status_identity(s).is_empty(),
            Duration::from_secs(20),
            &format!("{label} idle"),
        );
    }
    let before = common::turn_status_marker(cli);
    cli.send(&format!("{line}\r")).unwrap();
    common::expect_turn_complete_after(cli, &before, Duration::from_secs(20), label);
    *ended = true;
}

#[cfg(unix)]
fn wait_member_turn(
    env: &TestEnv,
    cli: &mut pty_expect::PtySession,
    ended: &mut bool,
    sessions: &std::path::Path,
    directory: &std::path::Path,
    name: &str,
    count: usize,
) {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let agent_id = loop {
        if let Some(id) = settled_agent_id(sessions, name, count) {
            if checkpoint_count(directory) == count {
                break id;
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "round {count} member {name} did not settle"
        );
        std::thread::sleep(Duration::from_millis(25));
    };
    let tag = format!("<task-id>{agent_id}</task-id>");
    while !env
        .captured_message_bodies()
        .iter()
        .any(|b| b.contains(&tag))
    {
        assert!(
            std::time::Instant::now() < deadline,
            "round {count} no turn for {tag}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    send_turn(
        cli,
        ended,
        "PARITY_SCENARIO:single_turn_text settle",
        &format!("round {count} settle"),
    );
}

#[cfg(unix)]
#[test]
fn wake_continues_the_named_child() {
    use serde_json::json;
    let env = TestEnv::new_mock("swarm-wake");
    let mut cli = env.spawn_with_env(
        &["--permission-mode", "danger-full-access"],
        &[("SUDOCODE_EXPERIMENT_SWARM", "1")],
    );
    cli.set_default_timeout(Duration::from_secs(20));
    common::expect_input_line_cleared(&cli, Duration::from_secs(15), "ready");
    let parser_script = env.workspace_root().join("parser.json");
    let gate_cmd = |gate: &str| {
        json!([{"id": gate, "name": "bash", "input": {"command": format!("until [ -e {gate} ]; do sleep 0.05; done")}}])
            .to_string()
    };
    std::fs::write(&parser_script, gate_cmd("parser.gate1")).unwrap();
    let parser_brief = format!(
        "Remember the red marker\n{}",
        env.prompt(
            &format!("TOOL_BATCH:{}", json!({"calls_path": parser_script})),
            "tool_concurrency",
        )
    );
    let add = env.tool_batch_prompt(&json!([{
        "id": "a", "name": "swarm",
        "input": {"action": "add", "name": "parser", "brief": parser_brief}
    }]));
    let mut ended = false;
    send_turn(&mut cli, &mut ended, &format!("/swarm {add}"), "add parser");
    send_turn(
        &mut cli,
        &mut ended,
        "PARITY_SCENARIO:single_turn_text settle",
        "settle 1",
    );
    std::fs::write(env.workspace_root().join("parser.gate1"), "").unwrap();

    let directory = env.workspace_root().join(".sudocode-agents");
    let sessions = env.workspace_root().join(".scode/sessions");
    for count in 1..=2 {
        wait_member_turn(
            &env, &mut cli, &mut ended, &sessions, &directory, "parser", count,
        );
        cli.send("/swarm status\r").unwrap();
        common::expect_screen(
            &cli,
            |s| {
                !common::turn_status_identity(s).is_empty()
                    && s.rsplit("/swarm status")
                        .next()
                        .is_some_and(|tail| tail.contains("parser (worker) waiting"))
            },
            Duration::from_secs(20),
            &format!("round {count} status waiting"),
        );
        if count == 1 {
            std::fs::write(&parser_script, gate_cmd("parser.gate2")).unwrap();
            let post = env.tool_batch_prompt(&json!([{"id":"b","name":"swarm_post_message","input":{"text":"@parser check the marker"}}]));
            send_turn(&mut cli, &mut ended, &post, "post");
            send_turn(
                &mut cli,
                &mut ended,
                "PARITY_SCENARIO:single_turn_text settle",
                "settle 2",
            );
            std::fs::write(env.workspace_root().join("parser.gate2"), "").unwrap();
        }
    }
    assert_eq!(checkpoint_count(&directory), 2);
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
    let mut children = std::fs::read_dir(directory)
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .map(|path| runtime::Session::load_from_path(path).unwrap())
        .collect::<Vec<_>>();
    children.sort_by_key(|child| child.messages().len());
    assert_eq!(children[0].session_id, children[1].session_id);
    assert!(children[1].messages().len() > children[0].messages().len());
    assert!(children[1].messages().iter().flat_map(|m| &m.blocks).any(
        |block| matches!(block,runtime::ContentBlock::Text{text} if text.contains("@parser check the marker"))
    ));
    assert!(children[1].messages().iter().flat_map(|m| &m.blocks).any(
        |block| matches!(block,runtime::ContentBlock::Text{text} if text.contains("red marker"))
    ));
}

#[test]
fn member_post_only_resumes_the_addressed_session() {
    use serde_json::json;
    let env = TestEnv::new_mock("swarm-member-post");
    let mut cli = env.spawn_with_env(&[], &[("SUDOCODE_EXPERIMENT_SWARM", "1")]);
    cli.set_default_timeout(Duration::from_secs(20));
    common::expect_input_line_cleared(&cli, Duration::from_secs(15), "ready");
    let post = env.tool_batch_prompt(&json!([{
        "id":"handoff", "name":"swarm_post_message",
        "input":{"text":"@parser handle marker. a@reader and `@reader` @sender @missing\n```\n` @reader\n```\n~~~\n@reader\n~~~"}
    }]));
    for (name, brief) in [
        ("parser", "PARITY_SCENARIO:single_turn_text first session"),
        ("reader", "PARITY_SCENARIO:single_turn_text second session"),
        ("sender", post.as_str()),
    ] {
        let add = env.tool_batch_prompt(&json!([{
            "id": name, "name":"swarm", "input":{"action":"add", "name":name, "brief":brief}
        }]));
        let prefix = if name == "parser" { "/swarm " } else { "" };
        cli.send(&format!("{prefix}{add}\r")).unwrap();
        cli.expect(&format!("Sub-agent worker {name}: completed"))
            .unwrap();
    }
    cli.expect("Sub-agent worker parser: completed").unwrap();
    cli.send("/swarm board\r").unwrap();
    cli.expect("#4 sender @parser handle marker").unwrap();
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
    let mut counts = std::collections::BTreeMap::new();
    for entry in std::fs::read_dir(env.workspace_root().join(".sudocode-agents"))
        .unwrap()
        .flatten()
    {
        if entry.path().extension().is_some_and(|e| e == "jsonl") {
            let child = runtime::Session::load_from_path(entry.path()).unwrap();
            *counts.entry(child.session_id).or_insert(0) += 1;
        }
    }
    let mut turns = counts.into_values().collect::<Vec<_>>();
    turns.sort_unstable();
    assert_eq!(turns, [1, 1, 2]);
}

/// The next owner of a file starts once the killed one has really ended.
#[cfg(unix)]
#[test]
fn a_killed_worker_hands_its_file_to_the_next_one() {
    use serde_json::json;
    let env = TestEnv::new_mock("swarm-kill");
    let mut cli = env.spawn_with_env(
        &["--permission-mode", "danger-full-access"],
        &[("SUDOCODE_EXPERIMENT_SWARM", "1")],
    );
    cli.set_default_timeout(Duration::from_secs(20));
    common::expect_input_line_cleared(&cli, Duration::from_secs(15), "ready");
    let started = env.workspace_root().join("started");
    let busy = env.tool_batch_prompt(&json!([{
        "id":"busy","name":"bash","input":{"command":"touch started; sleep 60; touch late"}
    }]));
    let add = env.tool_batch_prompt(&json!([{
        "id":"add","name":"swarm",
        "input":{"action":"add","name":"former","brief":busy,"files":["a.txt"]}
    }]));
    let before = common::turn_status_marker(&cli);
    cli.send(&format!("/swarm {add}\r")).unwrap();
    common::expect_turn_complete_after(&cli, &before, Duration::from_secs(20), "add");
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while !started.exists() {
        assert!(std::time::Instant::now() < deadline, "the worker never ran");
        std::thread::sleep(Duration::from_millis(20));
    }
    let replace = env.tool_batch_prompt(&json!([
        {"id":"kill","name":"swarm","input":{"action":"kill","name":"former"}},
        {"id":"next","name":"swarm","input":{"action":"add","name":"next","files":["a.txt"],
            "brief":"PARITY_SCENARIO:single_turn_text Take over"}}
    ]));
    cli.send(&format!("{replace}\r")).unwrap();
    cli.expect("Sub-agent worker next: completed").unwrap();
    cli.send("/swarm status\r").unwrap();
    cli.expect(r"former \(worker\) killed . \S+ . read #1\s")
        .unwrap();
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
    assert!(!env.workspace_root().join("late").exists());
}

/// A mention counts wherever a person would read it as one.
#[test]
fn mentions_in_punctuation_wake_the_member_and_unknown_names_are_reported() {
    use serde_json::json;
    let env = TestEnv::new_mock("swarm-mentions");
    let mut cli = env.spawn_with_env(&[], &[("SUDOCODE_EXPERIMENT_SWARM", "1")]);
    cli.set_default_timeout(Duration::from_secs(20));
    common::expect_input_line_cleared(&cli, Duration::from_secs(15), "ready");
    let add = env.tool_batch_prompt(&json!([{
        "id":"add","name":"swarm","input":{"action":"add","name":"alice",
        "brief":"PARITY_SCENARIO:single_turn_text Fix the parser"}
    }]));
    cli.send(&format!("/swarm {add}\r")).unwrap();
    cli.expect("Sub-agent worker alice: completed").unwrap();
    for (index, text) in [
        "Please look (@alice)",
        "The lexer is @alice's; go on",
        "An unclosed ` here\nand then @alice, `@other` and @types/node",
        "请@alice处理, @bob; @bob",
    ]
    .into_iter()
    .enumerate()
    {
        let post = env.tool_batch_prompt(&json!([{
            "id":format!("post-{index}"),"name":"swarm_post_message","input":{"text":text}
        }]));
        let before = common::turn_status_marker(&cli);
        cli.send(&format!("{post}\r")).unwrap();
        common::expect_turn_complete_after(&cli, &before, Duration::from_secs(20), "mention");
    }
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
    let sent = env.captured_message_bodies().concat();
    assert!(sent.contains(r#"\"unmatched\":[\"bob\"]"#), "{sent}");
    assert!(!sent.contains(r#"\"other\"]"#) && !sent.contains(r#"\"types\"]"#));
    assert!(sent.contains(r#"\"status\":\"running\"}]"#), "{sent}");
}

#[cfg(unix)]
#[test]
fn a_call_during_verification_waits_without_failed_launches() {
    use serde_json::json;
    let env = TestEnv::new_mock("swarm-conflict");
    let mut cli = env.spawn_with_env(
        &["--permission-mode", "danger-full-access"],
        &[("SUDOCODE_EXPERIMENT_SWARM", "1")],
    );
    cli.set_default_timeout(Duration::from_secs(20));
    common::expect_input_line_cleared(&cli, Duration::from_secs(15), "ready");
    let add = env.tool_batch_prompt(&json!([{
        "id":"add","name":"swarm","input":{"action":"add","name":"alice",
        "brief":"PARITY_SCENARIO:single_turn_text Fix the parser"}
    }]));
    cli.send(&format!("/swarm {add}\r")).unwrap();
    cli.expect("Sub-agent worker alice: completed").unwrap();
    let gate = env.workspace_root().join("release");
    let check = env.tool_batch_prompt(&json!([{
        "id":"check","name":"bash","input":{"command":"echo checked"},
        "stream_wait_for":gate,"stream_pause_at":"arguments"
    }]));
    let verify = env.tool_batch_prompt(&json!([{
        "id":"verify","name":"swarm","input":{"action":"add","name":"inspector","role":"verifier","brief":check}
    }]));
    let post = env.tool_batch_prompt(&json!([{
        "id":"post","name":"swarm_post_message","input":{"text":"@alice recheck the lexer"}
    }]));
    for prompt in [verify, post, env.prompt("Any news?", "single_turn_text")] {
        let before = common::turn_status_marker(&cli);
        cli.send(&format!("{prompt}\r")).unwrap();
        common::expect_turn_complete_after(&cli, &before, Duration::from_secs(20), &prompt);
    }
    std::fs::write(gate, "go").unwrap();
    cli.expect("Sub-agent verifier inspector: completed")
        .unwrap();
    cli.expect("Sub-agent worker alice: completed").unwrap();
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
    let states = std::fs::read_dir(env.workspace_root().join(".sudocode-agents"))
        .unwrap()
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
        .filter_map(|entry| {
            let manifest = std::fs::read(entry.path()).unwrap();
            serde_json::from_slice::<serde_json::Value>(&manifest).unwrap()["status"]
                .as_str()
                .map(str::to_owned)
        })
        .collect::<Vec<_>>();
    assert_eq!(states, ["completed"; 3]);
}

#[test]
fn calls_while_working_resume_once_after_a_partial_read() {
    use serde_json::json;
    let env = TestEnv::new_mock("swarm-active");
    let mut cli = env.spawn_with_env(&[], &[("SUDOCODE_EXPERIMENT_SWARM", "1")]);
    cli.set_default_timeout(Duration::from_secs(20));
    common::expect_input_line_cleared(&cli, Duration::from_secs(15), "ready");
    let gate = env.workspace_root().join("release");
    let brief = env.tool_batch_prompt(&json!([{
        "id":"first-page", "name":"swarm_read_board", "input":{"limit":1},
        "stream_wait_for":gate, "stream_pause_at":"arguments"
    }]));
    let start = env.tool_batch_prompt(&json!([{
        "id":"start", "name":"swarm", "input":{"action":"add","name":"owner","brief":brief}
    }]));
    // The task itself is no script. The reminder of each later turn repeats it,
    // and the model would take that for a request to post the last call again. The
    // reminder quotes it, so the marker must not be its first or last word.
    for (text, label) in [
        ("/swarm start PARITY_SCENARIO:single_turn_text now", "task"),
        (start.as_str(), "launch"),
    ] {
        let before = common::turn_status_marker(&cli);
        cli.send(&format!("{text}\r")).unwrap();
        common::expect_turn_complete_after(&cli, &before, Duration::from_secs(20), label);
    }
    // Each of these responses makes a post, even one that repeats the ID and the
    // text. Some providers number the calls of each response from zero.
    for (id, text) in [
        ("one", "one"),
        ("two", "two"),
        ("two", "two"),
        ("two", "three"),
    ] {
        let post = env.tool_batch_prompt(&json!([{
            "id":id,"name":"swarm_post_message","input":{"text":format!("@owner {text}")}
        }]));
        let before = common::turn_status_marker(&cli);
        cli.send(&format!("{post}\r")).unwrap();
        common::expect_turn_complete_after(&cli, &before, Duration::from_secs(20), text);
    }
    cli.send("/swarm board\r").unwrap();
    cli.expect("called by #5").unwrap();
    cli.expect("#5 coordinator @owner three").unwrap();
    std::fs::write(gate, "go").unwrap();
    for _ in 0..2 {
        cli.expect("Sub-agent worker owner: completed").unwrap();
    }
    cli.send("/swarm status\r").unwrap();
    cli.expect("read #5").unwrap();
    cli.send("/swarm board\r").unwrap();
    cli.expect("Board end #5").unwrap();
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
    let state = common::find_session_transcript(&env.workspace_root().join(".scode/sessions"));
    let state = std::fs::read(state.unwrap().with_extension("tasks.json")).unwrap();
    let state: serde_json::Value = serde_json::from_slice(&state).unwrap();
    let owner = &state["collaboration"]["members"]["owner"];
    assert_eq!(owner["generation"], 2, "{owner:#}");
    let mut sessions = std::fs::read_dir(env.workspace_root().join(".sudocode-agents"))
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .map(|path| runtime::Session::load_from_path(path).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(sessions.len(), 2);
    sessions.sort_by_key(|s| s.messages().len());
    assert_eq!(sessions[0].session_id, sessions[1].session_id);
    assert!(sessions[0].messages().iter().flat_map(|m| &m.blocks).any(|b| {
        matches!(b, runtime::ContentBlock::ToolResult { output, .. } if output.contains("\"has_more\":true") && output.contains("\"next\":2"))
    }));
    assert!(sessions[1].messages().iter().flat_map(|m| &m.blocks).any(|b| {
        matches!(b, runtime::ContentBlock::Text { text } if text.contains("@owner two") && text.contains("@owner three") && !text.contains("@owner one"))
    }));
}

#[test]
fn subscribing_after_ordinary_posts_keeps_the_unread_tail() {
    use serde_json::json;
    let env = TestEnv::new_mock("swarm-subscribe");
    let mut cli = env.spawn_with_env(&[], &[("SUDOCODE_EXPERIMENT_SWARM", "1")]);
    cli.set_default_timeout(Duration::from_secs(20));
    common::expect_input_line_cleared(&cli, Duration::from_secs(15), "ready");
    let gate = env.workspace_root().join("release");
    let brief = env.tool_batch_prompt(&json!([{
        "id":"subscribe", "name":"swarm_wait", "input":{"mentions_only":false},
        "stream_wait_for":gate, "stream_pause_at":"arguments"
    }]));
    let start = env.tool_batch_prompt(&json!([{
        "id":"start", "name":"swarm", "input":{"action":"add","name":"listener","brief":brief}
    }]));
    let before = common::turn_status_marker(&cli);
    cli.send(&format!("/swarm {start}\r")).unwrap();
    common::expect_turn_complete_after(&cli, &before, Duration::from_secs(20), "launch");
    let batch = (1..=21).map(|i| json!({
        "id":format!("post{i}"), "name":"swarm_post_message", "input":{"text":format!("ordinary {i}")}
    })).collect::<Vec<_>>();
    let post = env.tool_batch_prompt(&json!(batch));
    let before = common::turn_status_marker(&cli);
    cli.send(&format!("{post}\r")).unwrap();
    common::expect_turn_complete_after(&cli, &before, Duration::from_secs(20), "ordinary posts");
    cli.send("/swarm board\r").unwrap();
    cli.expect("#22 coordinator ordinary").unwrap();
    // The turn that reports the member would run the batch again otherwise, and
    // its posts would be new ones.
    let before = common::turn_status_marker(&cli);
    cli.send("PARITY_SCENARIO:single_turn_text settle\r")
        .unwrap();
    common::expect_turn_complete_after(&cli, &before, Duration::from_secs(20), "settle");
    std::fs::write(gate, "go").unwrap();
    for _ in 0..2 {
        cli.expect("Sub-agent worker listener: completed").unwrap();
    }
    cli.send("/swarm status\r").unwrap();
    cli.expect("read #22").unwrap();
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
}

#[test]
fn failed_checkpoint_preserves_the_pending_call() {
    use serde_json::json;
    let env = TestEnv::new_mock("swarm-checkpoint");
    let mut cli = env.spawn_with_env(&[], &[("SUDOCODE_EXPERIMENT_SWARM", "1")]);
    cli.set_default_timeout(Duration::from_secs(20));
    common::expect_input_line_cleared(&cli, Duration::from_secs(15), "ready");
    let gate = env.workspace_root().join("release");
    let brief = env.tool_batch_prompt(&json!([{
        "id":"read", "name":"swarm_read_board", "input":{},
        "stream_wait_for":gate, "stream_pause_at":"arguments"
    }]));
    let start = env.tool_batch_prompt(&json!([{
        "id":"start", "name":"swarm", "input":{"action":"add","name":"owner","brief":brief}
    }]));
    let before = common::turn_status_marker(&cli);
    cli.send(&format!("/swarm {start}\r")).unwrap();
    common::expect_turn_complete_after(&cli, &before, Duration::from_secs(20), "launch");
    let manifest = std::fs::read_dir(env.workspace_root().join(".sudocode-agents"))
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .find(|path| path.extension().is_some_and(|ext| ext == "json"))
        .unwrap();
    std::fs::create_dir(manifest.with_extension("session.jsonl")).unwrap();
    let post = env.tool_batch_prompt(&json!([{
        "id":"post", "name":"swarm_post_message", "input":{"text":"@owner review"}
    }]));
    let before = common::turn_status_marker(&cli);
    cli.send(&format!("{post}\r")).unwrap();
    common::expect_turn_complete_after(&cli, &before, Duration::from_secs(20), "post");
    std::fs::write(gate, "go").unwrap();
    cli.expect("Sub-agent worker owner: failed").unwrap();
    cli.send("/swarm status\r").unwrap();
    cli.expect("read #1").unwrap();
    cli.expect("called by #2").unwrap();
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
}

#[cfg(unix)]
fn retire_swarm_checks(env: &TestEnv, cli: &mut pty_expect::PtySession) {
    use serde_json::{json, Value};
    let send = |cli: &mut pty_expect::PtySession, prefix: &str, calls: Value, label: &str| {
        let before = common::turn_status_marker(cli);
        let prompt = env.tool_batch_prompt(&calls);
        cli.send(&format!("{prefix}{prompt}\r")).unwrap();
        common::expect_turn_complete_after(cli, &before, Duration::from_secs(20), label);
    };
    let hold = env.tool_batch_prompt(&json!([
        {"id": "hold", "name": "bash", "input": {"command": "sleep 60"}}
    ]));
    for round in 0..2 {
        let range = (round * 17)..((round + 1) * 17);
        let adds: Vec<Value> = range
            .clone()
            .map(|i| {
                json!({
                    "id": format!("add-r{i}"),
                    "name": "swarm",
                    "input": {"action": "add", "name": format!("retired-{i}"), "role": "verifier", "brief": hold}
                })
            })
            .collect();
        send(
            cli,
            if round == 0 { "/swarm " } else { "" },
            Value::Array(adds),
            "batch add retired",
        );
        let kills: Vec<Value> = range
            .map(|i| {
                json!({
                    "id": format!("kill-r{i}"),
                    "name": "swarm",
                    "input": {"action": "kill", "name": format!("retired-{i}")}
                })
            })
            .collect();
        send(cli, "", Value::Array(kills), "batch kill retired");
    }
}

#[cfg(unix)]
#[test]
fn board_broadcast_keeps_completed_verifier_evidence_and_killed_members_free_capacity() {
    use serde_json::{json, Value};
    let env = TestEnv::new_mock("swarm-verifier-broadcast");
    let mut cli = env.spawn_with_env(
        &["--permission-mode", "danger-full-access"],
        &[("SUDOCODE_EXPERIMENT_SWARM", "1")],
    );
    cli.set_default_timeout(Duration::from_secs(20));
    common::expect_input_line_cleared(&cli, Duration::from_secs(15), "ready");
    std::fs::write(env.workspace_root().join("result.txt"), "ok\n").unwrap();
    retire_swarm_checks(&env, &mut cli);

    let send_turn = |cli: &mut pty_expect::PtySession, calls: Value, label: &str| {
        let before = common::turn_status_marker(cli);
        let prompt = env.tool_batch_prompt(&calls);
        cli.send(&format!("{prompt}\r")).unwrap();
        common::expect_turn_complete_after(cli, &before, Duration::from_secs(20), label);
    };
    let add_member = |cli: &mut pty_expect::PtySession, id: &str, input: Value, expected: &str| {
        let prompt = env.tool_batch_prompt(&json!([{"id": id, "name": "swarm", "input": input}]));
        cli.send(&format!("{prompt}\r")).unwrap();
        cli.expect(expected).unwrap();
    };

    // Active capacity must still admit workers and verifiers after 34 retired checks.
    add_member(
        &mut cli,
        "add-alice",
        json!({"action": "add", "name": "alice", "files": ["result.txt"], "brief": "PARITY_SCENARIO:single_turn_text Report result.txt"}),
        "Sub-agent worker alice: completed",
    );
    let check = env.tool_batch_prompt(
        &json!([{"id": "chk", "name": "bash", "input": {"command": "grep -q ok result.txt"}}]),
    );
    add_member(
        &mut cli,
        "add-v1",
        json!({"action": "add", "name": "inspector-1", "role": "verifier", "brief": check}),
        "Sub-agent verifier inspector-1: completed",
    );

    // Both coordinator @all and worker @all wake alice without waking inspector-1 or wiping its evidence.
    send_turn(
        &mut cli,
        json!([{"id": "bcast-1", "name": "swarm_post_message", "input": {"text": "@all check update"}}]),
        "coordinator @all broadcast",
    );
    cli.expect("Sub-agent worker alice: completed").unwrap();
    let worker_bcast = env.tool_batch_prompt(
        &json!([{"id": "wb", "name": "swarm_post_message", "input": {"text": "@all worker broadcast"}}]),
    );
    add_member(
        &mut cli,
        "add-announcer",
        json!({"action": "add", "name": "announcer", "brief": worker_bcast}),
        // Its broadcast calls the coordinator too, and its result adds nothing.
        "Call for the coordinator: #39 from @announcer",
    );
    cli.expect("Sub-agent worker alice: completed").unwrap();

    let tasks_path = common::find_session_transcript(&env.workspace_root().join(".scode/sessions"))
        .unwrap()
        .with_extension("tasks.json");
    let assert_verifier = |name: &str| {
        let raw = std::fs::read(&tasks_path).unwrap();
        let saved = &serde_json::from_slice::<Value>(&raw).unwrap()["collaboration"]["members"];
        assert_eq!(saved[name]["status"], "delivered", "{saved:#}");
        assert_eq!(saved[name]["generation"], 1, "{saved:#}");
        assert!(saved[name]["pending"].is_null(), "{saved:#}");
        assert_eq!(saved[name]["evidence"], "`grep -q ok result.txt`");
    };
    assert_verifier("inspector-1");

    // Re-verify after worker turns, mention @inspector-2 directly, and confirm finish succeeds.
    add_member(
        &mut cli,
        "add-v2",
        json!({"action": "add", "name": "inspector-2", "role": "verifier", "brief": check}),
        "Sub-agent verifier inspector-2: completed",
    );
    send_turn(
        &mut cli,
        json!([{"id": "ping-v2", "name": "swarm_post_message", "input": {"text": "@inspector-2 status?"}}]),
        "post @inspector-2",
    );
    assert_verifier("inspector-2");

    add_member(
        &mut cli,
        "fin",
        json!({"action": "finish"}),
        "/swarm Verified",
    );
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
}

#[cfg(unix)]
#[test]
fn killing_a_member_stops_its_background_tasks_without_stopping_siblings() {
    use serde_json::json;
    let env = TestEnv::new_mock("swarm-kill-child-bg-tasks");
    let mut cli = env.spawn_with_env(
        &["--permission-mode", "danger-full-access"],
        &[("SUDOCODE_EXPERIMENT_SWARM", "1")],
    );
    cli.set_default_timeout(Duration::from_secs(20));
    common::expect_input_line_cleared(&cli, Duration::from_secs(15), "ready");

    let alpha_brief = env.tool_batch_prompt(&json!([{
        "id": "alpha-bg",
        "name": "bash",
        "input": {
            "command": "touch alpha_started; while true; do echo tick >> alpha_ticks; sleep 0.05; done",
            "run_in_background": true
        }
    }]));
    let beta_brief = env.tool_batch_prompt(&json!([{
        "id": "beta-bg",
        "name": "bash",
        "input": {
            "command": "touch beta_started; while [ ! -f release_beta ]; do sleep 0.05; done; touch beta_survived",
            "run_in_background": true
        }
    }]));

    let add_alpha = env.tool_batch_prompt(&json!([
        {"id": "add-a", "name": "swarm", "input": {"action": "add", "name": "alpha", "files": ["a.txt"], "required": false, "brief": alpha_brief}}
    ]));
    cli.send(&format!("/swarm {add_alpha}\r")).unwrap();
    cli.expect("Sub-agent worker alpha: completed").unwrap();

    let add_beta = env.tool_batch_prompt(&json!([
        {"id": "add-b", "name": "swarm", "input": {"action": "add", "name": "beta", "files": ["b.txt"], "brief": beta_brief}}
    ]));
    cli.send(&format!("{add_beta}\r")).unwrap();
    cli.expect("Sub-agent worker beta: completed").unwrap();

    let wait_file = |name: &str| {
        let target = env.workspace_root().join(name);
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !target.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "{name} never appeared"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    wait_file("alpha_started");
    wait_file("beta_started");

    // Wake alpha into generation 2 so `member.agent_id` advances before kill.
    let wake_alpha = env.tool_batch_prompt(&json!([
        {"id": "wake-a", "name": "swarm_post_message", "input": {"text": "@alpha PARITY_SCENARIO:single_turn_text ack"}}
    ]));
    cli.send(&format!("{wake_alpha}\r")).unwrap();
    cli.expect("Sub-agent worker alpha: completed").unwrap();

    // Kill alpha after generation 2 parked in `waiting` with generation 1's background task still running.
    let kill_alpha = env.tool_batch_prompt(&json!([
        {"id": "kill-a", "name": "swarm", "input": {"action": "kill", "name": "alpha"}}
    ]));
    let before = common::turn_status_marker(&cli);
    cli.send(&format!("{kill_alpha}\r")).unwrap();
    common::expect_turn_complete_after(&cli, &before, Duration::from_secs(20), "kill alpha");

    let ticks_path = env.workspace_root().join("alpha_ticks");
    let ticks_at_kill = std::fs::read(&ticks_path).unwrap_or_default().len();

    // Release beta's background task and verify alpha's background loop stopped ticking.
    std::fs::write(env.workspace_root().join("release_beta"), "").unwrap();
    wait_file("beta_survived");
    std::thread::sleep(Duration::from_millis(300));
    let ticks_later = std::fs::read(&ticks_path).unwrap_or_default().len();

    assert_eq!(
        ticks_later, ticks_at_kill,
        "killed member's background task must stop writing ticks immediately on kill"
    );
    assert!(
        env.workspace_root().join("beta_survived").exists(),
        "sibling member's background task must continue unaffected"
    );

    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
}
