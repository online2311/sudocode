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
