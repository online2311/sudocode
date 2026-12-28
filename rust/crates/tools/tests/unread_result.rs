//! The coordinator reads the result of a member that no turn brought to it.
use runtime::collaboration::{Mode, NewMember, ResultWaits};
use runtime::session_tasks::{TaskStore, TaskTurn};
use runtime::{Session, ToolDispatchContext};
use serde_json::json;
use std::collections::BTreeMap;

const UNREAD: &str = "you have not read their results";

fn context(store: &TaskStore) -> ToolDispatchContext {
    ToolDispatchContext {
        task_turn: Some(TaskTurn::begin(store.clone(), None).unwrap().0),
        ..ToolDispatchContext::default()
    }
}

/// Models use both names.
fn read(name: &str, context: &ToolDispatchContext) -> String {
    let input = json!({name: "one", "block": false});
    tools::GlobalToolRegistry::builtin()
        .execute_with_abort_and_context("pid_output", &input, None, Some(context))
        .unwrap()
}

fn reminder(store: &TaskStore) -> String {
    TaskTurn::begin(store.clone(), None).unwrap().1.unwrap()
}

#[test]
fn a_result_is_read_once_pid_output_returned_it() {
    let dir = std::env::temp_dir().join(format!("unread-result-{}", std::process::id()));
    let agents = dir.join("agents");
    std::fs::create_dir_all(&agents).unwrap();
    std::env::set_var("SUDOCODE_AGENT_STORE", &agents);
    runtime::experiments::init_workspace_flags(&dir, BTreeMap::from([("swarm".into(), true)]));
    let path = dir.join("session.jsonl");
    let session = Session::new()
        .with_persistence_path(&path)
        .with_workspace_root(dir.clone());
    session.save_to_path(&path).unwrap();
    let store = session.task_store().unwrap();
    store.collaborate(Mode::Swarm, "split the work").unwrap();
    let (turn, _) = TaskTurn::begin(store.clone(), None).unwrap();
    let binding = turn.collaboration.unwrap();
    let member = NewMember {
        name: "one".into(),
        role: "worker".into(),
        brief: "Do it".into(),
        files: vec!["one.rs".into()],
        depends_on: Vec::new(),
        required: true,
    };
    binding.enqueue(&member).unwrap();
    binding.activate_queued("one", "one").unwrap();
    binding
        .with_result(Some(ResultWaits::InRun))
        .member_done("one", Some("one".into()), None)
        .unwrap();
    let manifest = json!({
        "agentId": "one", "name": "one", "description": "one", "status": "completed",
        "outputFile": "", "manifestFile": "", "createdAt": "", "derivedState": "completed",
        "result": "It works.",
    });
    std::fs::write(agents.join("one.json"), manifest.to_string()).unwrap();
    assert!(reminder(&store).contains(UNREAD));

    // The mark cannot be saved, and the result is there all the same.
    let turn = context(&store);
    let lock = dir.join("session.writer.lock");
    std::fs::remove_file(&lock).unwrap();
    std::fs::create_dir(&lock).unwrap();
    let output = read("pid", &turn);
    std::fs::remove_dir(&lock).unwrap();
    assert!(output.contains("It works."));
    assert!(reminder(&store).contains(UNREAD));

    assert!(read("task_id", &context(&store)).contains("It works."));
    assert!(!reminder(&store).contains(UNREAD));
    std::fs::remove_dir_all(&dir).unwrap();
}
