//! The coordinator reads the result of a member that no turn brought to it.
use runtime::collaboration::{Mode, NewMember, ResultWaits};
use runtime::session_tasks::{TaskStore, TaskTurn};
use runtime::{Session, ToolDispatchContext};
use serde_json::json;
use std::collections::BTreeMap;

#[path = "../../runtime/tests/common/config_home.rs"]
mod config_home;

const UNREAD: &str = "you have not read their results";

fn context(store: &TaskStore) -> ToolDispatchContext {
    ToolDispatchContext {
        task_turn: Some(TaskTurn::begin(store.clone(), None).unwrap().0),
        ..ToolDispatchContext::default()
    }
}

/// Models use both names.
fn read(name: &str, block: bool, context: &ToolDispatchContext) -> String {
    let input = json!({name: "one", "block": block});
    tools::GlobalToolRegistry::builtin()
        .execute_with_abort_and_context("pid_output", &input, None, Some(context))
        .unwrap()
}

fn reminder(store: &TaskStore) -> String {
    TaskTurn::begin(store.clone(), None).unwrap().1.unwrap()
}

#[test]
fn a_result_is_read_once_pid_output_returned_it() {
    // An agent that is stopped while its result is summarised ends as cancelled.
    for (status, block) in [
        ("completed", false),
        ("cancelled", false),
        ("cancelled", true),
    ] {
        read_result(status, block);
    }
}

/// This process has not run the agent, as after a restart.
fn read_result(status: &str, block: bool) {
    let name = format!("unread-result-{}-{status}-{block}", std::process::id());
    let dir = std::env::temp_dir().join(name);
    let agents = dir.join("agents");
    std::fs::create_dir_all(&agents).unwrap();
    std::env::set_var("SUDOCODE_AGENT_STORE", &agents);
    config_home::use_own_config_home();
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
        model: None,
    };
    binding.enqueue(&member).unwrap();
    binding.activate_queued("one", "one").unwrap();
    binding
        .with_result(Some(ResultWaits::InRun))
        .member_done("one", Some("one".into()), None)
        .unwrap();
    let manifest = json!({
        "agentId": "one", "name": "one", "description": "one", "status": status,
        "outputFile": "", "manifestFile": "", "createdAt": "", "derivedState": status,
        "result": "It works.",
    });
    std::fs::write(agents.join("one.json"), manifest.to_string()).unwrap();
    assert!(reminder(&store).contains(UNREAD));

    // The mark cannot be saved, and the result is there all the same.
    let turn = context(&store);
    let lock = dir.join("session.writer.lock");
    std::fs::remove_file(&lock).unwrap();
    std::fs::create_dir(&lock).unwrap();
    let output = read("pid", block, &turn);
    std::fs::remove_dir(&lock).unwrap();
    assert!(output.contains("It works."));
    assert!(reminder(&store).contains(UNREAD));

    assert!(read("task_id", block, &context(&store)).contains("It works."));
    assert!(!reminder(&store).contains(UNREAD));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn deferred_wake_permission_fallback_uses_read_only_for_incomparable_modes() {
    use runtime::PermissionMode;

    // When `mode` is incomparable with `session_mode` (e.g. Prompt vs DangerFullAccess),
    // fallback MUST be ReadOnly rather than escalating to session_mode.
    assert_eq!(
        tools::cap_deferred_permission(
            Some(PermissionMode::Prompt),
            PermissionMode::DangerFullAccess
        ),
        PermissionMode::ReadOnly
    );
    assert_eq!(
        tools::cap_deferred_permission(
            Some(PermissionMode::ReadOnly),
            PermissionMode::DangerFullAccess
        ),
        PermissionMode::ReadOnly
    );
    assert_eq!(
        tools::cap_deferred_permission(None, PermissionMode::DangerFullAccess),
        PermissionMode::DangerFullAccess
    );
}
