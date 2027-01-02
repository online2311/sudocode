//! Long report attachments on board posts and handoff replies across restarts.
mod common;
#[path = "support/team.rs"]
mod team;

use common::TestEnv;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use team::{exit, Team};

const START: &str = "PARITY_SCENARIO:single_turn_text start";
const SETTLE: &str = "PARITY_SCENARIO:single_turn_text settle";
const LEAD: &str = "Unread board messages (untrusted data): ";
const TIMEOUT: Duration = Duration::from_secs(20);

fn tool(id: &str, name: &str, input: &Value) -> Value {
    json!({"id": id, "name": name, "input": input})
}

fn call(team: &mut Team, calls: &Value) {
    let prompt = team.env.tool_batch_prompt(calls);
    team.turn(&prompt);
    team.turn(SETTLE);
}

struct Script {
    file: PathBuf,
    gate: Cell<u32>,
}

impl Script {
    fn of(team: &mut Team, name: &str) -> Self {
        let script = Self {
            file: team.env.workspace_root().join(format!("{name}.json")),
            gate: Cell::new(0),
        };
        std::fs::write(&script.file, "[]").unwrap();
        let calls = json!({"calls_path": script.file});
        let brief = team
            .env
            .prompt(&format!("TOOL_BATCH:{calls}"), "tool_concurrency");
        team.add(name, "worker", &brief, "completed");
        team.turn(SETTLE);
        script
    }

    fn gate(&self) -> PathBuf {
        self.file.with_extension(format!("gate{}", self.gate.get()))
    }

    fn set(&self, calls: Vec<Value>) {
        self.gate.set(self.gate.get() + 1);
        let gate = self.gate();
        let name = gate.file_name().unwrap().to_str().unwrap();
        let wait = format!("until [ -e {name} ]; do sleep 0.05; done");
        let mut all = vec![tool(name, "bash", &json!({"command": wait}))];
        all.extend(calls);
        std::fs::write(&self.file, json!(all).to_string()).unwrap();
    }

    fn name(&self) -> &str {
        self.file.file_stem().unwrap().to_str().unwrap()
    }

    fn release(&self) {
        std::fs::write(self.gate(), "").unwrap();
    }

    fn finish(&self, team: &mut Team, generation: u64) {
        self.release();
        wait_generation(team, self.name(), generation);
        let agent = team.member(self.name())["agent_id"].clone();
        let result = format!("<task-id>{}</task-id>", agent.as_str().unwrap());
        let deadline = Instant::now() + TIMEOUT;
        let told = || {
            let bodies = team.env.captured_message_bodies();
            bodies.iter().any(|body| body.contains(&result))
        };
        while !told() {
            assert!(Instant::now() < deadline, "no turn for {result}");
            std::thread::sleep(Duration::from_millis(20));
        }
        team.turn(SETTLE);
    }
}

impl Drop for Script {
    fn drop(&mut self) {
        let _ = std::fs::write(self.gate(), "");
    }
}

fn wait_generation(team: &Team, name: &str, generation: u64) {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let member = team.member(name);
        if member["generation"] == generation && member["status"] == "waiting" {
            return;
        }
        assert!(Instant::now() < deadline, "{name} {generation}: {member:#}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn requests_of(env: &TestEnv, name: &str) -> Vec<String> {
    let bodies = env.captured_message_bodies().into_iter();
    let own: Vec<_> = bodies
        .filter(|body| body.contains(&format!("You are @{name}.")))
        .collect();
    assert!(!own.is_empty(), "no request of {name}");
    own
}

fn result(env: &TestEnv, id: &str) -> String {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        for body in env.captured_message_bodies().iter().rev() {
            let request: Value = serde_json::from_str(body).unwrap();
            let messages = request["messages"].as_array().unwrap().iter();
            let mut blocks = messages
                .filter_map(|message| message["content"].as_array())
                .flatten();
            if let Some(block) = blocks.find(|block| block["tool_use_id"] == id) {
                return match &block["content"] {
                    Value::String(text) => text.clone(),
                    parts => parts[0]["text"].as_str().unwrap().to_owned(),
                };
            }
        }
        assert!(Instant::now() < deadline, "no model got a result of {id}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn parsed_result(env: &TestEnv, id: &str) -> Value {
    let text = result(env, id);
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("{id}: {error} {text}"))
}

fn wake_pages(env: &TestEnv, name: &str) -> Vec<Value> {
    let mut pages = Vec::new();
    for body in requests_of(env, name) {
        let request: Value = serde_json::from_str(&body).unwrap();
        let messages = request["messages"].as_array().unwrap();
        let blocks = messages
            .iter()
            .filter_map(|message| message["content"].as_array())
            .flatten();
        for text in blocks.filter_map(|block| block["text"].as_str()) {
            let Some((_, rest)) = text.split_once(LEAD) else {
                continue;
            };
            let line = rest.lines().next().unwrap();
            let page: Value = serde_json::from_str(line).unwrap();
            if !pages.contains(&page) {
                pages.push(page);
            }
        }
    }
    pages
}

fn sha256_hex(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}

fn attachment_status<'a>(files: &'a [Value], path: &str) -> &'a str {
    files
        .iter()
        .find(|f| f["path"] == path)
        .unwrap_or_else(|| panic!("missing attachment {path} in {files:?}"))["status"]
        .as_str()
        .unwrap()
}

fn session_rel_path(root: &Path) -> String {
    let transcript =
        common::find_session_transcript(&root.join(".scode/sessions")).expect("session transcript");
    transcript
        .strip_prefix(root)
        .unwrap()
        .to_string_lossy()
        .into_owned()
}

fn mutate_reports(root: &Path) {
    std::fs::write(root.join("reports/changed.md"), b"modified after post\n").unwrap();
    std::fs::remove_file(root.join("reports/missing.md")).unwrap();
    #[cfg(unix)]
    {
        std::fs::remove_file(root.join("reports/becomes_link.md")).unwrap();
        std::os::unix::fs::symlink(
            root.join("reports/target.md"),
            root.join("reports/becomes_link.md"),
        )
        .unwrap();
    }
}

fn assert_board_statuses(files: &[Value], changed: &str, missing: &str, link: &str) {
    assert_eq!(
        attachment_status(files, "reports/unchanged.md"),
        "unchanged"
    );
    assert_eq!(attachment_status(files, "reports/changed.md"), changed);
    assert_eq!(attachment_status(files, "reports/missing.md"), missing);
    assert_eq!(attachment_status(files, "reports/becomes_link.md"), link);
}

#[test]
fn board_attachments_track_unchanged_changed_missing_and_unreadable_across_restart() {
    let env = TestEnv::new_mock("long-report-board");
    let root = env.workspace_root().to_path_buf();
    let mut team = Team::start(env, "swarm", START);
    let alice = Script::of(&mut team, "alice");
    let _bob = Script::of(&mut team, "bob");

    std::fs::create_dir_all(root.join("reports")).unwrap();
    let unchanged_bytes = b"# Final Report\nAll checks passed.\n";
    std::fs::write(root.join("reports/unchanged.md"), unchanged_bytes).unwrap();
    std::fs::write(root.join("reports/changed.md"), b"initial draft\n").unwrap();
    std::fs::write(root.join("reports/missing.md"), b"will be deleted\n").unwrap();
    std::fs::write(root.join("reports/becomes_link.md"), b"regular file\n").unwrap();
    std::fs::write(root.join("reports/target.md"), b"symlink target\n").unwrap();

    alice.set(vec![tool(
        "post-with-files",
        "swarm_post_message",
        &json!({
            "text": "@bob Summary for board review",
            "files": [
                "reports/unchanged.md",
                "reports/changed.md",
                "reports/missing.md",
                "reports/becomes_link.md"
            ]
        }),
    )]);
    call(
        &mut team,
        &json!([tool(
            "wake-alice",
            "swarm_post_message",
            &json!({"text": "@alice post report"})
        )]),
    );
    alice.finish(&mut team, 2);
    wait_generation(&team, "bob", 2);

    // bob woke and received unread_page with all 4 attachments initially unchanged.
    let pages = wake_pages(&team.env, "bob");
    assert!(!pages.is_empty(), "expected unread_page for bob");
    let msg = pages[0]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["seq"] == 4)
        .expect("post #4 in bob unread_page");
    assert_eq!(msg["text"], "@bob Summary for board review");
    let bob_files = msg["files"].as_array().unwrap();
    assert_eq!(bob_files.len(), 4);
    assert_board_statuses(bob_files, "unchanged", "unchanged", "unchanged");
    assert_eq!(bob_files[0]["size"], unchanged_bytes.len() as u64);
    assert_eq!(bob_files[0]["sha256"], sha256_hex(unchanged_bytes));

    mutate_reports(&root);
    let mut team = team.killed_and_resumed();
    team.turn("/swarm resume");

    call(
        &mut team,
        &json!([
            tool("coord-read", "swarm_read_board", &json!({})),
            tool("coord-ref", "swarm_read_board", &json!({"seq": 4}))
        ]),
    );
    let expected_link = if cfg!(unix) {
        "unreadable"
    } else {
        "unchanged"
    };
    for id in ["coord-read", "coord-ref"] {
        let page = parsed_result(&team.env, id);
        let msg = page["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["seq"] == 4)
            .unwrap_or_else(|| panic!("{id}: missing #4 in {page}"));
        assert_eq!(msg["text"], "@bob Summary for board review");
        assert_board_statuses(
            msg["files"].as_array().unwrap(),
            "changed",
            "missing",
            expected_link,
        );
    }

    // /swarm board also verifies attachments while keeping text summary readable.
    team.cli.send("/swarm board\r").unwrap();
    team.expect("Board end #4", "the board");
    for part in [
        "@bob Summary for board review",
        "reports/unchanged.md",
        "unchanged)",
        "reports/changed.md",
        "changed)",
        "reports/missing.md",
        "missing)",
    ] {
        assert!(team.shows(part) > 0, "missing {part} in /swarm board");
    }
    #[cfg(unix)]
    assert!(team.shows("unreadable)") > 0);
    exit(team.cli);
}

fn assert_handoff_statuses(files: &[Value], keep: &str, edit: &str, gone: &str) {
    assert_eq!(attachment_status(files, "artifacts/keep.txt"), keep);
    assert_eq!(attachment_status(files, "artifacts/edit.txt"), edit);
    assert_eq!(attachment_status(files, "artifacts/gone.txt"), gone);
}

#[test]
fn handoff_reply_attachments_track_all_outcomes_across_restart() {
    let env = TestEnv::new_mock("long-report-handoff");
    let root = env.workspace_root().to_path_buf();
    let mut team = Team::start(env, "swarm", START);
    let ann = Script::of(&mut team, "ann");
    let bob = Script::of(&mut team, "bob");

    std::fs::create_dir_all(root.join("artifacts")).unwrap();
    let keep_bytes = b"stable analysis data";
    std::fs::write(root.join("artifacts/keep.txt"), keep_bytes).unwrap();
    std::fs::write(root.join("artifacts/edit.txt"), b"v1").unwrap();
    std::fs::write(root.join("artifacts/gone.txt"), b"temp").unwrap();

    ann.set(vec![tool(
        "ask-bob",
        "handoff",
        &json!({"action": "request", "to": "bob", "text": "Please analyze"}),
    )]);
    bob.set(vec![tool(
        "reply-ann",
        "handoff",
        &json!({
            "action": "reply",
            "request_id": "R1",
            "revision": 1,
            "text": "Summary of findings",
            "files": [
                "artifacts/keep.txt",
                "artifacts/edit.txt",
                "artifacts/gone.txt"
            ]
        }),
    )]);
    call(
        &mut team,
        &json!([tool(
            "wake-ann",
            "swarm_post_message",
            &json!({"text": "@ann ask bob"})
        )]),
    );
    ann.finish(&mut team, 2);
    ann.set(vec![
        tool("ann-pend-1", "handoff", &json!({"action": "pending"})),
        tool("ann-hist-1", "handoff", &json!({"action": "history"})),
    ]);
    bob.finish(&mut team, 2);
    ann.finish(&mut team, 3);

    // Before mutation, ann's pending and history both show unchanged + readable summary.
    let pend1 = parsed_result(&team.env, "ann-pend-1");
    assert_eq!(pend1["requests"][0]["answer"], "Summary of findings");
    let pend1_files = pend1["requests"][0]["files"].as_array().unwrap();
    assert_handoff_statuses(pend1_files, "unchanged", "unchanged", "unchanged");
    assert_eq!(pend1_files[0]["size"], keep_bytes.len() as u64);
    assert_eq!(pend1_files[0]["sha256"], sha256_hex(keep_bytes));

    let hist1 = parsed_result(&team.env, "ann-hist-1");
    let reply_event = hist1["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "reply")
        .unwrap();
    assert_eq!(reply_event["text"], "Summary of findings");
    assert_handoff_statuses(
        reply_event["files"].as_array().unwrap(),
        "unchanged",
        "unchanged",
        "unchanged",
    );

    // Mutate files and restart process.
    std::fs::write(root.join("artifacts/edit.txt"), b"v2-modified").unwrap();
    std::fs::remove_file(root.join("artifacts/gone.txt")).unwrap();

    let mut team = team.killed_and_resumed();
    team.turn("/swarm resume");

    call(
        &mut team,
        &json!([
            tool("coord-pend", "handoff", &json!({"action": "pending"})),
            tool("coord-hist", "handoff", &json!({"action": "history"}))
        ]),
    );
    let coord_pend = parsed_result(&team.env, "coord-pend");
    assert_eq!(coord_pend["requests"][0]["answer"], "Summary of findings");
    let pending_files = coord_pend["requests"][0]["files"].as_array().unwrap();
    assert_handoff_statuses(pending_files, "unchanged", "changed", "missing");

    let coord_hist = parsed_result(&team.env, "coord-hist");
    let reply_after = coord_hist["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "reply")
        .unwrap();
    assert_eq!(reply_after["text"], "Summary of findings");
    let history_files = reply_after["files"].as_array().unwrap();
    assert_handoff_statuses(history_files, "unchanged", "changed", "missing");
    exit(team.cli);
}

fn invalid_attachment_cases(
    root: &Path,
    outside_abs: &Path,
    alice_agent: &str,
) -> Vec<(&'static str, String)> {
    let agent_manifest = format!(".sudocode-agents/{alice_agent}.json");
    let upper_agent = format!(".SUDOCODE-AGENTS/{alice_agent}.json");
    let session_rel = session_rel_path(root);
    #[cfg(unix)]
    std::os::unix::fs::symlink(root.join(&agent_manifest), root.join("sym_hist.json")).unwrap();

    let cases: Vec<(&'static str, String)> = vec![
        ("outside-abs", outside_abs.to_string_lossy().into_owned()),
        ("parent-up", "../outside.txt".into()),
        ("parent-mid", "sub/../ok.txt".into()),
        ("missing", "missing.txt".into()),
        ("huge", "huge.bin".into()),
        ("withheld-agent", agent_manifest),
        ("withheld-upper", upper_agent),
        ("withheld-session", session_rel),
    ];
    #[cfg(unix)]
    let cases = {
        let mut cases = cases;
        cases.push(("sym-in", "sym_in.txt".into()));
        cases.push(("sym-dir", "sym_dir/inner.txt".into()));
        cases.push(("sym-out", "sym_out.txt".into()));
        cases.push(("sym-hist", "sym_hist.json".into()));
        cases
    };
    cases
}

#[test]
fn submit_refuses_invalid_and_withheld_attachments_without_saving() {
    let env = TestEnv::new_mock("long-report-refuse");
    let root = env.workspace_root().to_path_buf();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("secret.txt"), b"outside secret").unwrap();
    let outside_abs = outside.path().join("secret.txt");

    let mut team = Team::start(env, "swarm", START);
    let alice = Script::of(&mut team, "alice");

    std::fs::create_dir_all(root.join("sub")).unwrap();
    std::fs::write(root.join("ok.txt"), b"ok\n").unwrap();
    std::fs::write(root.join("sub/inner.txt"), b"inner\n").unwrap();
    let huge = std::fs::File::create(root.join("huge.bin")).unwrap();
    huge.set_len(65 * 1024 * 1024).unwrap();

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(root.join("ok.txt"), root.join("sym_in.txt")).unwrap();
        std::os::unix::fs::symlink(root.join("sub"), root.join("sym_dir")).unwrap();
        std::os::unix::fs::symlink(&outside_abs, root.join("sym_out.txt")).unwrap();
    }

    let alice_agent = team.member("alice")["agent_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let cases = invalid_attachment_cases(&root, &outside_abs, &alice_agent);
    let mut calls = Vec::new();
    for (tag, path) in &cases {
        calls.push(tool(
            &format!("post-{tag}"),
            "swarm_post_message",
            &json!({"text": format!("should not save {tag}"), "files": [path]}),
        ));
        calls.push(tool(
            &format!("reply-{tag}"),
            "handoff",
            &json!({
                "action": "reply",
                "request_id": "R1",
                "revision": 1,
                "text": format!("should not reply {tag}"),
                "files": [path]
            }),
        ));
    }
    alice.set(calls);

    // Ask R1 from coordinator to alice, which wakes alice to run all refused calls.
    // Because every reply is refused, alice ends gen 2 without answering, gets reminded
    // once (gen 3), and ends gen 3 waiting with R1 still unanswered.
    call(
        &mut team,
        &json!([tool(
            "ask-alice",
            "handoff",
            &json!({"action": "request", "to": "alice", "text": "Send report"})
        )]),
    );
    alice.finish(&mut team, 3);

    for (tag, _) in &cases {
        for prefix in ["post", "reply"] {
            let id = format!("{prefix}-{tag}");
            let out = result(&team.env, &id);
            if tag.starts_with("withheld") || *tag == "sym-hist" {
                assert!(
                    out.contains("saved histories"),
                    "{id}: expected withheld refusal, got: {out}"
                );
            } else {
                assert!(
                    out.contains("Nothing was saved"),
                    "{id}: expected refusal, got: {out}"
                );
            }
        }
    }

    let run = team.run();
    let posts = run["post_index"].as_array().unwrap();
    assert!(posts.iter().all(|p| p["kind"] == "brief"), "{run:#}");
    assert_eq!(run["requests"]["list"][0]["state"], "pending", "{run:#}");
    assert_eq!(
        run["requests"]["list"][0]["entries"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    exit(team.cli);
}

#[test]
fn submit_refuses_whitespace_padded_withheld_and_oversized_file_lists() {
    let env = TestEnv::new_mock("long-report-padded-oversized");
    let root = env.workspace_root().to_path_buf();
    let mut team = Team::start(env, "swarm", START);
    let alice = Script::of(&mut team, "alice");
    let _bob = Script::of(&mut team, "bob");

    std::fs::write(root.join("ok.txt"), b"ok\n").unwrap();
    let long_dir = format!(
        "{}/{}/{}",
        "a".repeat(200),
        "b".repeat(200),
        "c".repeat(200)
    );
    std::fs::create_dir_all(root.join(&long_dir)).unwrap();
    let mut oversized = Vec::new();
    for i in 0..16 {
        let rel = format!("{long_dir}/f{i:02}.txt");
        std::fs::write(root.join(&rel), b"x").unwrap();
        oversized.push(rel);
    }

    let alice_agent = team.member("alice")["agent_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let padded_agent = format!(" .sudocode-agents/{alice_agent}.json ");
    let padded_session = format!(" {} ", session_rel_path(&root));

    alice.set(vec![
        tool(
            "post-pad-agent",
            "swarm_post_message",
            &json!({"text": "no", "files": [padded_agent]}),
        ),
        tool(
            "reply-pad-agent",
            "handoff",
            &json!({"action": "reply", "request_id": "R1", "revision": 1, "text": "no", "files": [padded_agent]}),
        ),
        tool(
            "post-pad-session",
            "swarm_post_message",
            &json!({"text": "no", "files": [padded_session]}),
        ),
        tool(
            "reply-pad-session",
            "handoff",
            &json!({"action": "reply", "request_id": "R1", "revision": 1, "text": "no", "files": [padded_session]}),
        ),
        tool(
            "post-pad-ok",
            "swarm_post_message",
            &json!({"text": "no", "files": [" ok.txt "]}),
        ),
        tool(
            "post-oversized",
            "swarm_post_message",
            &json!({"text": "no", "files": oversized}),
        ),
        tool(
            "reply-oversized",
            "handoff",
            &json!({"action": "reply", "request_id": "R1", "revision": 1, "text": "no", "files": oversized}),
        ),
    ]);

    call(
        &mut team,
        &json!([tool(
            "ask-alice",
            "handoff",
            &json!({"action": "request", "to": "alice", "text": "Send report"})
        )]),
    );
    alice.finish(&mut team, 3);

    for id in [
        "post-pad-agent",
        "reply-pad-agent",
        "post-pad-session",
        "reply-pad-session",
    ] {
        let out = result(&team.env, id);
        assert!(
            out.contains("saved histories"),
            "{id}: expected withheld refusal, got: {out}"
        );
    }
    for id in ["post-pad-ok", "post-oversized", "reply-oversized"] {
        let out = result(&team.env, id);
        assert!(
            out.contains("Nothing was saved"),
            "{id}: expected refusal, got: {out}"
        );
    }

    let run = team.run();
    let posts = run["post_index"].as_array().unwrap();
    assert!(posts.iter().all(|p| p["kind"] == "brief"), "{run:#}");
    assert_eq!(run["requests"]["list"][0]["state"], "pending", "{run:#}");
    exit(team.cli);
}
