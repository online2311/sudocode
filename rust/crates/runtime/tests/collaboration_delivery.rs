//! `/teamwork deliver` reads files and asks Git without holding the session.
#![cfg(unix)]
use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::time::{Duration, Instant};

use runtime::agent_mailbox::MailboxEnvelope;
use runtime::collaboration::{Binding, Mode, NewMember, PEER_KIND};
use runtime::experiments::init_workspace_flags;
use runtime::fs_backend::StdFsBackend;
use runtime::mailbox::Mailbox;
use runtime::session_tasks::{TaskStore, TaskTurn};
use runtime::turn_input::InputDelivery;
use runtime::{Session, ToolDispatchContext};
use serde_json::{json, Value};

#[path = "common/config_home.rs"]
mod config_home;

const RUN: &str = "5ef7c432-e225-43c0-9384-8d73fb3f1ffb";

fn wait_for(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !path.exists() {
        assert!(Instant::now() < deadline, "{} is missing", path.display());
        std::thread::sleep(Duration::from_millis(5));
    }
}

struct ProcessGuard {
    original_cwd: Option<std::path::PathBuf>,
    original_path: Option<std::ffi::OsString>,
    answer: std::path::PathBuf,
}

impl ProcessGuard {
    fn enter(cwd: &Path, shim_dir: &Path) -> Self {
        let original_cwd = std::env::current_dir().ok();
        let original_path = std::env::var_os("PATH");
        pause_git(shim_dir);
        std::env::set_current_dir(cwd).unwrap();
        Self {
            original_cwd,
            original_path,
            answer: shim_dir.join("answer"),
        }
    }
}

impl Drop for ProcessGuard {
    fn drop(&mut self) {
        let _ = std::fs::write(&self.answer, "");
        match &self.original_path {
            Some(path) => std::env::set_var("PATH", path),
            None => std::env::remove_var("PATH"),
        }
        if let Some(cwd) = &self.original_cwd {
            let _ = std::env::set_current_dir(cwd);
        }
    }
}

/// Only `git` in this process pauses, so the commands of the test itself run
/// before `PATH` changes.
fn pause_git(dir: &Path) {
    let found = std::process::Command::new("sh")
        .args(["-c", "command -v git"])
        .output()
        .unwrap();
    let git = String::from_utf8(found.stdout).unwrap();
    let shim = dir.join("git");
    let script = format!(
        "#!/bin/sh\ncd_to=$PWD\ntouch '{0}/asked'\nwhile [ ! -e '{0}/answer' ]; do sleep 0.01; done\ncd \"$cd_to\" && exec {1} \"$@\"\n",
        dir.display(),
        git.trim()
    );
    std::fs::write(&shim, script).unwrap();
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::var("PATH").unwrap();
    std::env::set_var("PATH", format!("{}:{path}", dir.display()));
}

/// Another agent assigns work to this session, which accepts it.
fn accept_offer(store: &TaskStore, dir: &Path) {
    let mailbox = Mailbox::workspace_local(dir, "author".into());
    let id = "0b1f7a52-3c1e-4d0a-9f55-000000000001";
    let offer = json!({
        "run":RUN, "event":"assign", "event_id":id, "assignment_id":RUN,
        "spec_revision":1, "attempt":1, "text":"Write a.txt"
    });
    let reply = store.receive_assignment(
        &MailboxEnvelope {
            from: "lead".into(),
            to: "author".into(),
            kind: PEER_KIND.into(),
            request_id: Some(RUN.into()),
            send_id: Some(id.into()),
            timestamp: 0,
            summary: None,
            color: None,
            delivery: InputDelivery::Queue,
            body: offer.to_string(),
        },
        &mailbox,
    );
    assert!(reply.unwrap().contains("/teamwork accept"));
    store.collaborate(Mode::Teamwork, "accept").unwrap();
    assert!(store.send_assignment(&mailbox).unwrap());
}

/// Finish goes without optional workers that never ran, so the delivery does too.
fn finish_without_optional_workers(binding: &Binding) {
    let add = |name: &str, role: &str, files: &[&str], depends_on: &[&str], required| {
        let member = NewMember {
            name: name.into(),
            role: role.into(),
            brief: "Do it".into(),
            files: files.iter().map(ToString::to_string).collect(),
            depends_on: depends_on.iter().map(ToString::to_string).collect(),
            required,
            model: None,
        };
        binding.enqueue(&member).unwrap();
    };
    let manage = |input: Value| {
        let action = input["action"].as_str().unwrap();
        binding.manage(action, &input, &StdFsBackend).unwrap()
    };
    add("gone", "worker", &["gone.txt"], &[], true);
    add("blocked", "worker", &["blocked.txt"], &["gone"], false);
    manage(json!({"action": "kill", "name": "gone"}));
    add("failed", "worker", &["failed.txt"], &[], false);
    for attempt in 0..3 {
        let pid = format!("pid-failed-{attempt}");
        binding.activate_queued("failed", &pid).unwrap();
        binding.release_launch(&pid, "no host").unwrap();
    }
    for (name, role) in [("review", "reviewer"), ("verify", "verifier")] {
        add(name, role, &[], &[], true);
        binding.activate_queued(name, name).unwrap();
        let artifacts = binding.artifacts(&StdFsBackend).unwrap();
        binding.record_artifacts(name, artifacts).unwrap();
        let evidence = Some("ok".to_owned());
        binding
            .member_done(name, Some(name.into()), evidence)
            .unwrap();
    }
    let finished = manage(json!({"action": "finish"}));
    for left in ["blocked (worker) blocked", "failed (worker) failed"] {
        assert!(finished.contains(left), "{left}: {finished}");
    }
}

#[test]
fn a_delivery_does_not_hold_the_session_while_git_answers() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("work");
    let shim = dir.path().join("bin");
    std::fs::create_dir_all(&shim).unwrap();
    std::fs::create_dir_all(&root).unwrap();
    let commit = "git init -q && git -c user.name=t -c user.email=t@t commit -q --allow-empty -m 1";
    let made = std::process::Command::new("sh")
        .args(["-c", commit])
        .current_dir(&root)
        .status();
    assert!(made.unwrap().success());
    std::fs::write(root.join("a.txt"), "done").unwrap();
    config_home::use_own_config_home();
    init_workspace_flags(&root, BTreeMap::from([("teamwork".to_owned(), true)]));
    let session = Session::new()
        .with_persistence_path(dir.path().join("session.jsonl"))
        .with_workspace_root(root.clone());
    let store = session.task_store().unwrap();

    accept_offer(&store, dir.path());
    let turn = TaskTurn::begin(store.clone(), None).unwrap().0;
    let binding = turn.collaboration.unwrap();
    let enqueue = |name: &str, required| {
        let member = NewMember {
            name: name.into(),
            role: "worker".into(),
            brief: "Do it".into(),
            files: vec![format!("{name}.txt")],
            depends_on: Vec::new(),
            required,
            model: None,
        };
        binding.enqueue(&member).unwrap();
    };
    enqueue("a", true);
    binding.activate_queued("a", "pid-a").unwrap();
    binding
        .member_done("pid-a", Some("pid-a".into()), None)
        .unwrap();

    let _guard = ProcessGuard::enter(&root, &shim);
    let deliver = || {
        let store = store.clone();
        std::thread::spawn(move || store.collaborate(Mode::Teamwork, "deliver finished"))
    };
    let delivery = deliver();
    wait_for(&shim.join("asked"));
    let started = Instant::now();
    enqueue("b", false);
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(!delivery.is_finished());
    std::fs::write(shim.join("answer"), "").unwrap();
    let error = delivery.join().unwrap().map(|r| r.message).unwrap_err();
    assert!(error.contains("The run changed"), "{error}");

    binding
        .manage("kill", &json!({"name":"b"}), &StdFsBackend)
        .unwrap();
    let handoff = |pid: Option<&str>, input: Value| {
        let call = ToolDispatchContext {
            tool_use_id: Some(input.to_string()),
            ..ToolDispatchContext::default()
        };
        binding.handoff(pid, &input, &call).unwrap();
    };
    let answer = |action: &str, id: &str| json!({"action": action, "request_id": id, "revision": 1, "text": "8080"});
    // A delivered worker gets new work while Git answers.
    for file in ["asked", "answer"] {
        std::fs::remove_file(shim.join(file)).unwrap();
    }
    let delivery = deliver();
    wait_for(&shim.join("asked"));
    let work = json!({"action": "request", "to": "a", "text": "Which host?"});
    handoff(None, work);
    std::fs::write(shim.join("answer"), "").unwrap();
    for delivery in [delivery, deliver()] {
        let error = delivery.join().unwrap().map(|r| r.message).unwrap_err();
        assert!(error.contains("Resolve unfinished workers"), "{error}");
    }
    binding.reserve("a", "pid-a2").unwrap();
    handoff(Some("pid-a2"), answer("reply", "R1"));
    handoff(None, answer("resolve", "R1"));
    // It ends with a question, so its work is not complete.
    let question = json!({"action": "request", "to": "coordinator", "text": "Which port?"});
    handoff(Some("pid-a2"), question);
    let done = |pid: &str| binding.member_done(pid, Some(pid.into()), None).unwrap();
    done("pid-a2");
    let error = deliver().join().unwrap().map(|r| r.message).unwrap_err();
    assert!(error.contains("Resolve unfinished workers"), "{error}");
    handoff(None, answer("reply", "R2"));
    binding.reserve("a", "pid-a3").unwrap();
    handoff(Some("pid-a3"), answer("resolve", "R2"));
    done("pid-a3");

    finish_without_optional_workers(&binding);
    let delivered = deliver().join().unwrap().map(|r| r.message).unwrap();
    assert!(delivered.contains("Delivered"), "{delivered}");
}
