//! State of a collaboration run that no terminal journey can hold still.
use std::collections::BTreeMap;

use runtime::collaboration::{Binding, Mode, NewMember};
use runtime::experiments::init_workspace_flags;
use runtime::fs_backend::StdFsBackend;
use runtime::session_tasks::{TaskStore, TaskTurn};
use runtime::Session;
use serde_json::json;

fn swarm() -> (tempfile::TempDir, TaskStore, Binding) {
    let dir = tempfile::tempdir().unwrap();
    init_workspace_flags(dir.path(), BTreeMap::from([("swarm".to_owned(), true)]));
    let session = Session::new()
        .with_persistence_path(dir.path().join("session.jsonl"))
        .with_workspace_root(dir.path().to_path_buf());
    let store = session.task_store().unwrap();
    store.collaborate(Mode::Swarm, "split the work").unwrap();
    let binding = TaskTurn::begin(store.clone(), None)
        .unwrap()
        .0
        .collaboration
        .unwrap();
    (dir, store, binding)
}

fn enqueue(binding: &Binding, name: &str, role: &str, files: &[&str]) {
    binding
        .enqueue(&NewMember {
            name: name.into(),
            role: role.into(),
            brief: "Do it".into(),
            files: files.iter().map(ToString::to_string).collect(),
            depends_on: Vec::new(),
            required: true,
        })
        .unwrap();
}

/// A command of the killed agent can still run and change its files.
#[test]
fn a_killed_member_keeps_its_files_until_its_agent_ends() {
    let (_dir, store, binding) = swarm();
    enqueue(&binding, "first", "worker", &["a.txt"]);
    binding.activate_queued("first", "pid-first").unwrap();
    enqueue(&binding, "second", "worker", &["a.txt"]);
    enqueue(&binding, "third", "worker", &["b.txt"]);
    enqueue(&binding, "check", "verifier", &[]);
    let killed = binding
        .manage("kill", &json!({"name": "first"}), &StdFsBackend)
        .unwrap();
    assert_eq!(killed, "pid-first");
    let status = store.collaborate(Mode::Swarm, "status").unwrap().message;
    assert!(
        status.contains("first (worker) killed") && status.contains("stopping"),
        "{status}"
    );
    assert_eq!(binding.ready_members().unwrap(), ["third"]);

    binding.activate_queued("third", "pid-third").unwrap();
    let claim = binding.record_write("pid-third", "a.txt");
    assert!(claim.unwrap_err().contains("owns this artifact"));

    binding.member_stopped("pid-first").unwrap();
    assert_eq!(binding.ready_members().unwrap(), ["second"]);
    assert!(binding.record_write("pid-third", "a.txt").unwrap());
}

/// The storage limit must not turn finished work into an error.
#[test]
fn a_full_run_still_records_results() {
    let (_dir, store, binding) = swarm();
    enqueue(&binding, "worker", "worker", &["a.txt"]);
    binding.activate_queued("worker", "pid-worker").unwrap();
    // JSON writes each of these characters as six bytes.
    let text = "\u{1}".repeat(4096);
    let error = (0..256)
        .find_map(|post| {
            let input = json!({"text": text});
            let key = format!("call-{post}");
            binding
                .board(None, "swarm_post_message", &input, &key)
                .err()
        })
        .unwrap();
    assert!(error.contains("no room for more text"), "{error}");
    let evidence = Some("done".repeat(4096));
    binding
        .member_done("pid-worker", Some("pid-worker".into()), evidence)
        .unwrap();
    let stopped = store.collaborate(Mode::Swarm, "stop").unwrap().message;
    assert!(stopped.contains("Stopped"), "{stopped}");
}

#[test]
fn swarm_abandon_is_rejected_without_claiming_owner_and_idle_running_status_hints_resume() {
    let dir = tempfile::tempdir().unwrap();
    init_workspace_flags(dir.path(), BTreeMap::from([("swarm".to_owned(), true)]));
    let session_path = dir.path().join("session.jsonl");
    {
        let first = Session::new()
            .with_persistence_path(session_path.clone())
            .with_workspace_root(dir.path().to_path_buf());
        first.save_to_path(&session_path).unwrap();
        let store = first.task_store().unwrap();
        store.collaborate(Mode::Swarm, "split the work").unwrap();
    }

    let resumed = Session::load_from_path(&session_path)
        .unwrap()
        .with_persistence_path(session_path)
        .with_workspace_root(dir.path().to_path_buf());
    let store = resumed.task_store().unwrap();

    // [I-2] /swarm abandon must fail before terminal_cleanup claims run.owner.
    let err = match store.collaborate(Mode::Swarm, "abandon") {
        Ok(reply) => panic!("expected error, got: {}", reply.message),
        Err(err) => err,
    };
    assert_eq!(err, "Use /teamwork abandon");

    // Because run.owner was NOT claimed by the failed abandon, coordinator tools remain gated...
    let binding = TaskTurn::begin(store.clone(), None)
        .unwrap()
        .0
        .collaboration
        .unwrap();
    let gate_err = binding.authorize("swarm").unwrap_err();
    assert!(
        gate_err.contains("Resume this collaboration to claim its execution"),
        "{gate_err}"
    );

    // [I-6] ...and status on an idle Running run whose previous owner retired must hint `/swarm resume`.
    let status = store.collaborate(Mode::Swarm, "status").unwrap().message;
    assert!(
        status.contains("/swarm resume"),
        "expected resume hint in idle Running status, got: {status}"
    );

    store.collaborate(Mode::Swarm, "resume").unwrap();
    binding.authorize("swarm").unwrap();
    let claimed_status = store.collaborate(Mode::Swarm, "status").unwrap().message;
    assert!(
        !claimed_status.contains("/swarm resume"),
        "claimed run status should not prompt resume again: {claimed_status}"
    );
}

#[test]
fn cancelled_unaccepted_peer_offer_blocks_approve_and_shows_stop_guidance() {
    use runtime::agent_mailbox::MailboxEnvelope;
    use runtime::collaboration::PEER_KIND;
    use runtime::mailbox::Mailbox;
    use runtime::turn_input::InputDelivery;

    let dir = tempfile::tempdir().unwrap();
    init_workspace_flags(dir.path(), BTreeMap::from([("teamwork".to_owned(), true)]));
    let session = Session::new()
        .with_persistence_path(dir.path().join("session.jsonl"))
        .with_workspace_root(dir.path().to_path_buf());
    let store = session.task_store().unwrap();
    let mailbox = Mailbox::workspace_local(dir.path(), "author".into());
    let run_id = "5ef7c432-e225-43c0-9384-8d73fb3f1f10";

    let send_event = |event: &str, seq: u8, text: &str| {
        let eid = format!("0b1f7a52-3c1e-4d0a-9f55-0000000000{seq:02x}");
        let body = json!({
            "run": run_id,
            "event": event,
            "event_id": eid,
            "assignment_id": run_id,
            "spec_revision": 1,
            "attempt": 1,
            "text": text,
        });
        store
            .receive_assignment(
                &MailboxEnvelope {
                    from: "lead".into(),
                    to: "author".into(),
                    kind: PEER_KIND.into(),
                    request_id: Some(run_id.into()),
                    send_id: Some(eid),
                    timestamp: 0,
                    summary: None,
                    color: None,
                    delivery: InputDelivery::Queue,
                    body: body.to_string(),
                },
                &mailbox,
            )
            .unwrap()
    };

    let intake = send_event("assign", 1, "Write report.txt");
    assert!(intake.contains("/teamwork accept"), "{intake}");
    let cancel = send_event("cancel_request", 2, "");
    assert!(
        cancel.contains("Peer requests cancellation"),
        "cancel message: {cancel}"
    );

    let status = store.collaborate(Mode::Teamwork, "status").unwrap().message;
    assert!(
        status.contains("Use /teamwork stop to acknowledge"),
        "expected stop guidance in status: {status}"
    );
    assert!(
        !status.contains("/teamwork approve"),
        "cancelled incoming offer must not suggest approve: {status}"
    );

    for cmd in ["approve", "approve 1"] {
        let err = match store.collaborate(Mode::Teamwork, cmd) {
            Ok(reply) => panic!("{cmd} unexpectedly succeeded: {}", reply.message),
            Err(err) => err,
        };
        assert!(
            err.contains("Use /teamwork stop"),
            "unexpected error for {cmd}: {err}"
        );
    }

    let still_interview = store.collaborate(Mode::Teamwork, "status").unwrap().message;
    assert!(
        still_interview.contains("/teamwork Interview"),
        "{still_interview}"
    );
}

fn execute_and_deliver_peer_report(dir: &std::path::Path, root: &std::path::Path, run_id: &str) {
    use runtime::agent_mailbox::MailboxEnvelope;
    use runtime::collaboration::PEER_KIND;
    use runtime::mailbox::Mailbox;
    use runtime::turn_input::InputDelivery;

    let author_box = Mailbox::workspace_local(dir, "author".into());
    let author_session = Session::new()
        .with_persistence_path(dir.join("author.jsonl"))
        .with_workspace_root(root.to_path_buf());
    let author_store = author_session.task_store().unwrap();
    let assign_id = "0b1f7a52-3c1e-4d0a-9f55-000000000021";
    author_store
        .receive_assignment(
            &MailboxEnvelope {
                from: "lead".into(),
                to: "author".into(),
                kind: PEER_KIND.into(),
                request_id: Some(run_id.into()),
                send_id: Some(assign_id.into()),
                timestamp: 0,
                summary: None,
                color: None,
                delivery: InputDelivery::Queue,
                body: json!({
                    "run": run_id,
                    "event": "assign",
                    "event_id": assign_id,
                    "assignment_id": run_id,
                    "spec_revision": 1,
                    "attempt": 1,
                    "text": "Update src/report.txt",
                })
                .to_string(),
            },
            &author_box,
        )
        .unwrap();
    author_store.collaborate(Mode::Teamwork, "accept").unwrap();
    assert!(author_store.send_assignment(&author_box).unwrap());
    let author_binding = TaskTurn::begin(author_store.clone(), None)
        .unwrap()
        .0
        .collaboration
        .unwrap();
    enqueue(&author_binding, "writer", "worker", &["src/report.txt"]);
    author_binding.activate_queued("writer", "pid-w").unwrap();
    std::fs::write(root.join("src/report.txt"), "v1\npeer-change-line\n").unwrap();
    author_binding
        .member_done("pid-w", Some("pid-w".into()), None)
        .unwrap();
    for (name, role, pid, ev) in [
        ("rev", "reviewer", "pid-ar", "pid-ar"),
        ("ver", "verifier", "pid-av", "`true`"),
    ] {
        enqueue(&author_binding, name, role, &[]);
        author_binding.activate_queued(name, pid).unwrap();
        let art = author_binding.artifacts(&StdFsBackend).unwrap();
        author_binding.record_artifacts(pid, art).unwrap();
        author_binding
            .member_done(pid, Some(pid.into()), Some(ev.into()))
            .unwrap();
    }
    author_binding
        .manage("finish", &json!({"action": "finish"}), &StdFsBackend)
        .unwrap();
    author_store
        .collaborate(Mode::Teamwork, "deliver updated report")
        .unwrap();
    assert!(author_store.send_assignment(&author_box).unwrap());
}

#[test]
fn peer_teamwork_contract_includes_peer_deliverables_and_git_diff() {
    use runtime::fs_backend::FsBackend as _;
    use runtime::mailbox::Mailbox;
    use sha2::{Digest, Sha256};

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(root.join("src")).unwrap();
    let git_init = "git init -q && git remote add origin https://github.com/Org/Repo.git && printf 'v1\\n' > src/report.txt && git add src/report.txt && git -c user.name=t -c user.email=t@t commit -q -m init";
    assert!(std::process::Command::new("sh")
        .args(["-c", git_init])
        .current_dir(&root)
        .status()
        .unwrap()
        .success());

    let _scope = runtime::WorkspaceRootScope::enter(&root);
    init_workspace_flags(&root, BTreeMap::from([("teamwork".to_owned(), true)]));
    let session = Session::new()
        .with_persistence_path(dir.path().join("session.jsonl"))
        .with_workspace_root(root.clone());
    let store = session.task_store().unwrap();
    let lead_box = Mailbox::workspace_local(dir.path(), "lead".into());
    store
        .collaborate(
            Mode::Teamwork,
            "[skip-interview] --peer author Update src/report.txt",
        )
        .unwrap();
    assert!(store.send_assignment(&lead_box).unwrap());

    let author_box = Mailbox::workspace_local(dir.path(), "author".into());
    let sent = author_box.read_conversation("lead").unwrap().pop().unwrap();
    let run_id = sent.request_id.unwrap();
    execute_and_deliver_peer_report(dir.path(), &root, &run_id);

    for env in lead_box
        .read_conversation("author")
        .unwrap()
        .into_iter()
        .filter(|e| e.from == "author")
    {
        store.receive_assignment(&env, &lead_box).unwrap();
    }
    let digest = format!("{:x}", Sha256::digest(b"v1\npeer-change-line\n"));
    assert_eq!(
        StdFsBackend
            .read(&root.join("src/report.txt").to_string_lossy())
            .unwrap()
            .len(),
        20,
        "{digest}"
    );
    store.collaborate(Mode::Teamwork, "confirm").unwrap();

    let lead_binding = TaskTurn::begin(store.clone(), None)
        .unwrap()
        .0
        .collaboration
        .unwrap();
    enqueue(&lead_binding, "lead-rev", "reviewer", &[]);
    let rev_contract = lead_binding.contract("lead-rev", &StdFsBackend).unwrap();
    assert!(
        rev_contract.contains("Files to check: [\"src/report.txt\"]"),
        "expected peer deliverable in reviewer contract: {rev_contract}"
    );
    assert!(
        rev_contract.contains("+peer-change-line"),
        "expected peer uncommitted git diff in reviewer contract: {rev_contract}"
    );

    enqueue(&lead_binding, "lead-ver", "verifier", &[]);
    let ver_contract = lead_binding.contract("lead-ver", &StdFsBackend).unwrap();
    assert!(
        ver_contract.contains("Files to check: [\"src/report.txt\"]"),
        "expected peer deliverable in verifier contract: {ver_contract}"
    );
}

#[test]
fn scoped_reviewer_reports_file_digest_change_without_head_move_and_directory_return_scope_allows_nested_writes(
) {
    let dir = tempfile::tempdir().unwrap();
    let _scope = runtime::WorkspaceRootScope::enter(dir.path());
    init_workspace_flags(dir.path(), BTreeMap::from([("teamwork".to_owned(), true)]));
    let session = Session::new()
        .with_persistence_path(dir.path().join("session.jsonl"))
        .with_workspace_root(dir.path().to_path_buf());
    let store = session.task_store().unwrap();
    store
        .collaborate(Mode::Teamwork, "[skip-interview] check scoped review")
        .unwrap();
    let binding = TaskTurn::begin(store.clone(), None)
        .unwrap()
        .0
        .collaboration
        .unwrap();

    std::fs::create_dir_all(dir.path().join("src/nested")).unwrap();
    let target = dir.path().join("src/nested/lib.rs");
    std::fs::write(&target, "pub fn v1() {}\n").unwrap();

    enqueue(&binding, "coder", "worker", &["src/nested/lib.rs"]);
    binding.activate_queued("coder", "pid-coder-1").unwrap();
    binding
        .member_done("pid-coder-1", Some("pid-coder-1".into()), None)
        .unwrap();

    // [M-5] Directory entry in return_scope allows nested files inside it, while blocking outside paths.
    assert!(!binding
        .check_return("coder", "fix nested module", &["src".to_owned()])
        .unwrap());
    binding
        .prepare_return(
            "coder",
            "fix nested module",
            &["src".to_owned()],
            "pid-coder-2",
        )
        .unwrap();
    assert!(
        binding
            .record_write("pid-coder-2", "src/nested/lib.rs")
            .unwrap(),
        "directory return_scope `src` must allow `src/nested/lib.rs`"
    );
    let outside = binding
        .record_write("pid-coder-2", "docs/readme.md")
        .unwrap_err();
    assert!(
        outside.contains("outside targeted return scope"),
        "{outside}"
    );
    binding
        .member_done("pid-coder-2", Some("pid-coder-2".into()), None)
        .unwrap();

    // Scoped reviewer approves `src/nested/lib.rs` at v1.
    enqueue(&binding, "rev-src", "reviewer", &["src/nested/lib.rs"]);
    binding.activate_queued("rev-src", "pid-rev").unwrap();
    let rev_artifacts = binding.artifacts(&StdFsBackend).unwrap();
    binding.record_artifacts("pid-rev", rev_artifacts).unwrap();
    binding
        .member_done("pid-rev", Some("pid-rev".into()), Some("pid-rev".into()))
        .unwrap();

    // Disk file changes without HEAD moving, then verifier runs on the new workspace state.
    std::fs::write(&target, "pub fn v2() {}\n").unwrap();
    enqueue(&binding, "ver", "verifier", &[]);
    binding.activate_queued("ver", "pid-ver").unwrap();
    let ver_artifacts = binding.artifacts(&StdFsBackend).unwrap();
    binding.record_artifacts("pid-ver", ver_artifacts).unwrap();
    binding
        .member_done(
            "pid-ver",
            Some("pid-ver".into()),
            Some("`cargo test`".into()),
        )
        .unwrap();

    // [I-4] finish must report the specific outdated scoped reviewer reason.
    let err = binding
        .manage("finish", &json!({"action": "finish"}), &StdFsBackend)
        .unwrap_err();
    assert!(
        err.contains("The result of reviewer rev-src no longer holds")
            && err.contains("\"src/nested/lib.rs\" changed"),
        "expected specific outdated scoped reviewer reason, got: {err}"
    );
}

#[test]
fn multi_generation_member_retains_past_agent_ids_and_stopping_reserves_files() {
    let dir = tempfile::tempdir().unwrap();
    init_workspace_flags(dir.path(), BTreeMap::from([("swarm".to_owned(), true)]));
    let session = Session::new()
        .with_persistence_path(dir.path().join("session.jsonl"))
        .with_workspace_root(dir.path().to_path_buf());
    let store = session.task_store().unwrap();
    store
        .collaborate(Mode::Swarm, "track multi-gen pids")
        .unwrap();
    let binding = TaskTurn::begin(store, None)
        .unwrap()
        .0
        .collaboration
        .unwrap();

    enqueue(&binding, "alpha", "worker", &["shared.rs"]);
    binding.activate_queued("alpha", "pid-gen1").unwrap();
    binding
        .member_done("pid-gen1", Some("cp-1".into()), None)
        .unwrap();

    binding
        .board(
            None,
            "swarm_post_message",
            &json!({"text": "@alpha follow up"}),
            "post-1",
        )
        .unwrap();
    binding
        .reserve(
            "alpha",
            "worker",
            "pid-gen2",
            "initial",
            &["shared.rs".into()],
            true,
        )
        .unwrap();
    binding
        .member_done("pid-gen2", Some("cp-2".into()), None)
        .unwrap();

    assert_eq!(
        binding.member_agent_ids("alpha").unwrap(),
        vec!["pid-gen1".to_owned(), "pid-gen2".to_owned()]
    );
    assert_eq!(
        binding.member_agent_ids_by_pid("pid-gen1").unwrap(),
        vec!["pid-gen1".to_owned(), "pid-gen2".to_owned()]
    );

    // Kill while `"waiting"` and mark `stopping = true` while a child task is still winding down.
    let killed = binding
        .manage("kill", &json!({"name": "alpha"}), &StdFsBackend)
        .unwrap();
    assert_eq!(killed, "pid-gen2");
    binding.set_member_stopping("alpha", true).unwrap();

    enqueue(&binding, "beta", "worker", &["other.rs"]);
    binding.activate_queued("beta", "pid-beta").unwrap();
    let conflict = binding.record_write("pid-beta", "shared.rs").unwrap_err();
    assert!(conflict.contains("owns this artifact"), "{conflict}");

    binding.set_member_stopping("alpha", false).unwrap();
    assert!(binding.record_write("pid-beta", "shared.rs").unwrap());
}
