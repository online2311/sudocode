//! State of a collaboration run that no terminal journey can hold still.
use std::collections::BTreeMap;

use runtime::collaboration::{
    init_rate_limits, Binding, Handoff, Mode, NewMember, Pause, RateLimitConfig, ResultWaits,
    Undecided,
};
use runtime::experiments::init_workspace_flags;
use runtime::fs_backend::StdFsBackend;
use runtime::session_tasks::{TaskStore, TaskTurn};
use runtime::{ExhaustedQuota, QuotaUsage, Session, ToolDispatchContext};
use serde_json::json;

#[path = "common/config_home.rs"]
mod config_home;

fn swarm() -> (tempfile::TempDir, TaskStore, Binding) {
    let dir = tempfile::tempdir().unwrap();
    config_home::use_own_config_home();
    init_workspace_flags(dir.path(), BTreeMap::from([("swarm".to_owned(), true)]));
    let path = dir.path().join("session.jsonl");
    let session = Session::new()
        .with_persistence_path(path.clone())
        .with_workspace_root(dir.path().to_path_buf());
    session.save_to_path(&path).unwrap();
    let store = session.task_store().unwrap();
    store.collaborate(Mode::Swarm, "split the work").unwrap();
    let binding = TaskTurn::begin(store.clone(), None)
        .unwrap()
        .0
        .collaboration
        .unwrap();
    (dir, store, binding)
}

fn call(id: &str) -> ToolDispatchContext {
    ToolDispatchContext {
        tool_use_id: Some(id.into()),
        ..ToolDispatchContext::default()
    }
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
            model: None,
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

fn status(store: &TaskStore) -> String {
    store.collaborate(Mode::Swarm, "status").unwrap().message
}

fn start(binding: &Binding, name: &str, role: &str, files: &[&str]) -> String {
    enqueue(binding, name, role, files);
    let pid = format!("pid-{name}");
    binding.activate_queued(name, &pid).unwrap();
    pid
}

fn done(binding: &Binding, pid: &str, evidence: Option<&str>) {
    binding
        .member_done(pid, Some(pid.into()), evidence.map(str::to_owned))
        .unwrap();
}

/// Add a check again and start it, as the tool does once nothing is in its way.
fn repeat(
    binding: &Binding,
    name: &str,
    role: &str,
    pid: &str,
    brief: &str,
    files: &[String],
) -> Result<(), String> {
    binding.recheck(&NewMember {
        name: name.into(),
        role: role.into(),
        brief: brief.into(),
        files: files.to_vec(),
        depends_on: Vec::new(),
        required: true,
        model: None,
    })?;
    binding.activate_queued(name, pid)
}

fn give_back(binding: &Binding, name: &str, pid: &str, scope: &str) -> Result<(), String> {
    binding.prepare_return(name, "again", &[scope.to_owned()], pid)
}

fn kill(binding: &Binding, name: &str) {
    binding
        .manage("kill", &json!({"name": name}), &StdFsBackend)
        .unwrap();
}

/// What a failed worker wrote can be incomplete.
#[test]
fn a_failed_worker_keeps_its_files_until_it_is_returned_or_killed() {
    let (_dir, store, binding) = swarm();
    let first = start(&binding, "first", "worker", &["a.txt"]);
    assert!(binding.record_write(&first, "w.txt").unwrap());
    for (name, file) in [("same", "a.txt"), ("wrote", "w.txt"), ("other", "b.txt")] {
        enqueue(&binding, name, "worker", &[file]);
    }
    enqueue(&binding, "check", "verifier", &[]);
    enqueue(&binding, "review", "reviewer", &["b.txt"]);
    binding.member_done(&first, None, None).unwrap();

    assert_eq!(binding.ready_members().unwrap(), ["other"]);
    let waiting = binding.describe("same").unwrap()["reason"].to_string();
    assert!(waiting.contains("return first or kill it"), "{waiting}");
    let report = status(&store);
    assert!(report.contains("holds its files"), "{report}");
    assert!(!report.contains("The process that ran"), "{report}");
    binding.activate_queued("other", "pid-other").unwrap();
    let refused = binding.record_write("pid-other", "a.txt").unwrap_err();
    assert!(refused.contains("Worker first failed"), "{refused}");
    done(&binding, "pid-other", None);
    assert_eq!(binding.ready_members().unwrap(), Vec::<String>::new());

    // A relaunch that never ran changes nothing about the files.
    give_back(&binding, "first", "pid-lost", "a.txt").unwrap();
    binding.fail_launch("pid-lost", "no model").unwrap();
    assert_eq!(binding.ready_members().unwrap(), Vec::<String>::new());
    kill(&binding, "first");
    assert_eq!(binding.ready_members().unwrap(), ["same", "wrote"]);
}

/// Only a running run has the commands that release them.
#[test]
fn the_status_names_held_files_only_while_they_can_be_released() {
    let work = Work::delivered(Mode::Teamwork, &["a.rs"]);
    let lost = start(&work.binding, "lost", "worker", &["b.rs"]);
    work.binding.member_done(&lost, None, None).unwrap();
    let run = |args: &str| work.store.collaborate(Mode::Teamwork, args).unwrap();
    let held = "holds its files until returned or killed";
    let failed = "lost (worker) failed";
    assert!(run("status").message.contains(held));
    let revised = run(r#"spec {"constraints":"keep it short"}"#).message;
    assert!(revised.contains(failed), "{revised}");
    assert!(!revised.contains(held), "{revised}");
    assert!(run("approve 2").message.contains(held));
    run("stop");
    let stopped = run("status").message;
    assert!(stopped.contains(failed), "{stopped}");
    assert!(!stopped.contains(held), "{stopped}");
}

fn pause(binding: &Binding, pid: &str) -> String {
    let quota = ExhaustedQuota {
        model: "some-model".into(),
        usage: QuotaUsage {
            used: Some("100%".into()),
            remaining: None,
        },
    };
    binding.pause(pid, &Pause::Quota(quota)).unwrap()
}

fn saved_run(dir: &tempfile::TempDir) -> serde_json::Value {
    let text = std::fs::read_to_string(dir.path().join("session.tasks.json")).unwrap();
    serde_json::from_str::<serde_json::Value>(&text).unwrap()["collaboration"].clone()
}

#[test]
fn a_paused_worker_keeps_its_files_and_unread_calls() {
    let (dir, store, binding) = swarm();
    let first = start(&binding, "first", "worker", &["a.txt"]);
    enqueue(&binding, "same", "worker", &["a.txt"]);
    enqueue(&binding, "other", "worker", &["b.txt"]);
    binding
        .enqueue(&NewMember {
            name: "after".into(),
            role: "worker".into(),
            brief: "Do it".into(),
            files: vec!["c.txt".into()],
            depends_on: vec!["first".into()],
            required: true,
            model: None,
        })
        .unwrap();
    let post = json!({"text": "@first look"});
    binding
        .board(None, "swarm_post_message", &post, &call("call"))
        .unwrap();
    // It read the call, but the turn that read it was never saved.
    let read = binding.board(Some(&first), "swarm_read_board", &json!({}), &call("read"));
    assert!(read.unwrap().contains("@first look"));
    let note = pause(&binding, &first);
    assert!(note.contains("used 100%, remaining unknown"), "{note}");
    assert!(note.contains("return first"), "{note}");

    let member = &saved_run(&dir)["members"]["first"];
    assert_eq!(member["status"], "paused", "{member:#}");
    assert_eq!(
        (&member["pending"], &member["read"]),
        (&json!(5), &json!(1))
    );
    // Nothing starts it, takes its files or gives up on it.
    assert_eq!(binding.ready_members().unwrap(), ["other"]);
    ask(&binding, "", "first", "Which port?");
    assert_eq!(binding.ready_members().unwrap(), ["other"]);
    assert!(wake(&binding, "first", "pid-woken").is_err());
    let waiting = &binding.called_since(1).unwrap()[0];
    let reason = waiting.reason.as_deref().unwrap();
    assert!(reason.contains("It is paused (the quota of"), "{reason}");
    // Those that wait for it say so.
    let after = binding.describe("after").unwrap();
    assert_eq!(after["status"], "queued");
    let expected = "It waits for first, which is paused.";
    assert_eq!(after["reason"], expected);
    assert!(status(&store).contains(expected));
    // One that is at work does not hide the paused one.
    start(&binding, "busy", "worker", &["d.txt"]);
    let last = NewMember {
        name: "last".into(),
        depends_on: vec!["after".into(), "busy".into()],
        ..binding.assignment("after").unwrap()
    };
    binding.enqueue(&last).unwrap();
    assert_eq!(binding.describe("last").unwrap()["reason"], expected);
    let refused = binding.activate_queued("same", "pid-same").unwrap_err();
    assert!(refused.contains("Worker first is paused"), "{refused}");
    let report = status(&store);
    assert!(report.contains("first (worker) paused"), "{report}");
    assert!(report.contains("called by #5"), "{report}");

    give_back(&binding, "first", "pid-first-2", "a.txt").unwrap();
    let page = binding.board(
        Some("pid-first-2"),
        "swarm_read_board",
        &json!({}),
        &call("again"),
    );
    assert!(page.unwrap().contains("@first look"));
    // A pause during the return keeps what the return was for.
    pause(&binding, "pid-first-2");
    assert!(status(&store).contains("holds its files"));
    kill(&binding, "first");
    assert_eq!(binding.ready_members().unwrap(), ["other", "same"]);
}

#[test]
fn a_paused_check_is_no_failed_round() {
    let (dir, _store, binding) = swarm();
    let worker = start(&binding, "worker", "worker", &["a.txt"]);
    done(&binding, &worker, None);
    let check = start(&binding, "check", "verifier", &["a.txt"]);
    pause(&binding, &check);
    let files = binding.check_files("check").unwrap().unwrap();
    assert_eq!(files, ["a.txt"]);
    // The same assignment runs again as soon as the coordinator asks for it.
    let existing = binding.existing_assignment("check", "verifier", "Do it", None);
    assert_eq!(existing.unwrap(), None);
    repeat(
        &binding,
        "check",
        "verifier",
        "pid-check-2",
        "Do it",
        &files,
    )
    .unwrap();
    let run = saved_run(&dir);
    assert_eq!(run["members"]["check"]["status"], "working");
    assert!(run.get("prior_checks").is_none(), "{run:#}");

    // An attempt that failed runs again as well, but it stays on record.
    let (dir, _store, binding) = swarm();
    let worker = start(&binding, "worker", "worker", &["a.txt"]);
    done(&binding, &worker, None);
    let check = start(&binding, "check", "verifier", &["a.txt"]);
    binding.member_done(&check, None, None).unwrap();
    assert_eq!(binding.check_files("check").unwrap().unwrap(), files);
    let again = repeat(
        &binding,
        "check",
        "verifier",
        "pid-check-2",
        "Do it",
        &files,
    );
    again.unwrap();
    let run = saved_run(&dir);
    assert_eq!(run["prior_checks"].as_array().unwrap().len(), 1);
}

/// The last round before the limit, once with a pause and once with a failure.
#[test]
fn a_paused_check_is_open_but_counts_as_no_round() {
    for paused in [true, false] {
        let (_dir, _store, binding) = reviewed_swarm();
        for number in 1..=3 {
            round(&binding, number, &["a.txt"], None);
        }
        give_back(&binding, "worker", "pid-last", "a.txt").unwrap();
        done(&binding, "pid-last", None);
        let last = start(&binding, "last", "reviewer", &["a.txt"]);
        let beside = start(&binding, "beside", "reviewer", &["a.txt"]);
        if paused {
            pause(&binding, &last);
            assert_eq!(binding.rework_limit().unwrap(), None);
            done(&binding, &beside, None);
        } else {
            done(&binding, &last, None);
        }
        let limit = binding.rework_limit().unwrap().unwrap();
        let open = if paused { "beside, last." } else { "last." };
        let open = format!("Unresolved checks: {open}");
        assert!(limit.contains(&open), "{limit}");
    }
}

#[test]
fn a_member_that_never_ran_holds_nothing() {
    let (_dir, _store, binding) = swarm();
    let lost = start(&binding, "lost", "worker", &["a.txt"]);
    enqueue(&binding, "same", "worker", &["a.txt"]);
    binding.fail_launch(&lost, "no model").unwrap();
    assert_eq!(binding.ready_members().unwrap(), ["same"]);
    kill(&binding, "same");
    enqueue(&binding, "third", "worker", &["a.txt"]);
    assert_eq!(binding.ready_members().unwrap(), ["third"]);
}

#[test]
fn failed_workers_of_one_file_do_not_lock_each_other() {
    let (_dir, _store, binding) = swarm();
    let one = start(&binding, "one", "worker", &["a.txt"]);
    done(&binding, &one, None);
    let two = start(&binding, "two", "worker", &["a.txt"]);
    binding.member_done(&two, None, None).unwrap();

    give_back(&binding, "one", "pid-one-2", "a.txt").unwrap();
    assert!(binding.record_write("pid-one-2", "a.txt").unwrap());
    let busy = give_back(&binding, "two", "pid-two-2", "a.txt").unwrap_err();
    assert!(busy.contains("Another active member"), "{busy}");
    binding.member_done("pid-one-2", None, None).unwrap();
    give_back(&binding, "two", "pid-two-2", "a.txt").unwrap();
    done(&binding, "pid-two-2", None);
    // The other one still holds the file.
    enqueue(&binding, "check", "verifier", &[]);
    assert_eq!(binding.ready_members().unwrap(), Vec::<String>::new());
    give_back(&binding, "one", "pid-one-3", "a.txt").unwrap();
    done(&binding, "pid-one-3", None);
    assert_eq!(binding.ready_members().unwrap(), ["check"]);
}

#[test]
fn reviewers_run_beside_one_verifier_and_no_worker() {
    let (_dir, _store, binding) = swarm();
    let worker = start(&binding, "worker", "worker", &["a.txt"]);
    for (name, role) in [
        ("review-1", "reviewer"),
        ("review-2", "reviewer"),
        ("verify-1", "verifier"),
        ("verify-2", "verifier"),
    ] {
        enqueue(&binding, name, role, &[]);
    }
    assert_eq!(binding.ready_members().unwrap(), Vec::<String>::new());
    done(&binding, &worker, None);
    let together = ["review-1", "review-2", "verify-1"];
    assert_eq!(binding.ready_members().unwrap(), together);
    for name in together {
        // Each one is still ready after the one before it started.
        assert!(binding.ready_members().unwrap().contains(&name.to_owned()));
        binding
            .activate_queued(name, &format!("pid-{name}"))
            .unwrap();
    }
    assert!(binding.activate_queued("verify-2", "pid-x").is_err());

    let again = json!({"text": "@worker look again"});
    binding
        .board(None, "swarm_post_message", &again, &call("call"))
        .unwrap();
    enqueue(&binding, "later", "worker", &["b.txt"]);
    assert_eq!(binding.ready_members().unwrap(), Vec::<String>::new());
    assert!(give_back(&binding, "worker", "pid-y", "a.txt").is_err());
    done(&binding, "pid-verify-1", Some("`true`"));
    assert_eq!(binding.ready_members().unwrap(), ["verify-2"]);
    done(&binding, "pid-review-1", None);
    done(&binding, "pid-review-2", None);
    // Changed work comes before the check that would judge it.
    assert_eq!(binding.ready_members().unwrap(), ["later", "worker"]);
}

/// Return the worker, then let one check of the new work end.
fn round(binding: &Binding, number: u32, files: &[&str], evidence: Option<&str>) {
    let pid = format!("pid-worker-{number}");
    give_back(binding, "worker", &pid, "a.txt").unwrap();
    done(binding, &pid, None);
    let check = start(binding, &format!("check-{number}"), "reviewer", files);
    done(binding, &check, evidence);
}

fn reviewed_swarm() -> (tempfile::TempDir, TaskStore, Binding) {
    let (dir, store, binding) = swarm();
    let worker = start(&binding, "worker", "worker", &["a.txt"]);
    done(&binding, &worker, None);
    let check = start(&binding, "check-0", "reviewer", &["a.txt"]);
    done(&binding, &check, None);
    (dir, store, binding)
}

#[test]
fn only_changed_work_that_fails_again_counts_as_a_round() {
    let (_dir, store, binding) = reviewed_swarm();
    round(&binding, 1, &["a.txt"], None);
    round(&binding, 2, &["a.txt"], None);
    round(&binding, 3, &["a.txt"], None);
    // None of these is a fourth round.
    let again = start(&binding, "again", "reviewer", &["a.txt"]);
    done(&binding, &again, None);
    let other = start(&binding, "other", "reviewer", &["b.txt"]);
    done(&binding, &other, None);
    give_back(&binding, "worker", "pid-lost", "a.txt").unwrap();
    binding.fail_launch("pid-lost", "no model").unwrap();
    let same_work = start(&binding, "same-work", "reviewer", &["a.txt"]);
    done(&binding, &same_work, None);
    give_back(&binding, "worker", "pid-change", "a.txt").unwrap();
    done(&binding, "pid-change", None);
    let cut = start(&binding, "cut", "reviewer", &["a.txt"]);
    binding.member_done(&cut, None, None).unwrap();
    let blocked = start(&binding, "blocked", "verifier", &["a.txt"]);
    binding
        .member_environment_blocked(&blocked, "no tool")
        .unwrap();
    kill(&binding, "blocked");
    assert_eq!(binding.rework_limit().unwrap(), None);
    store.collaborate(Mode::Swarm, "resume").unwrap();

    let fourth = start(&binding, "fourth", "reviewer", &["a.txt"]);
    done(&binding, &fourth, None);
    let limit = binding.rework_limit().unwrap().unwrap();
    assert!(limit.contains("4 rounds in a row"), "{limit}");
    assert!(limit.contains("fourth"), "{limit}");
}

#[test]
fn a_pass_resets_the_streak_of_its_check_only() {
    let (_dir, _store, binding) = reviewed_swarm();
    for number in 1..=3 {
        round(&binding, number, &["a.txt"], None);
    }
    round(&binding, 4, &["a.txt"], Some("ok"));
    for number in 5..=7 {
        round(&binding, number, &["a.txt"], None);
    }
    let other = start(&binding, "other", "reviewer", &["b.txt"]);
    done(&binding, &other, Some("ok"));
    assert_eq!(binding.rework_limit().unwrap(), None);
    round(&binding, 8, &["a.txt"], None);
    assert!(binding.rework_limit().unwrap().is_some());
}

#[test]
fn the_rework_limit_stops_new_work_until_the_user_resumes() {
    let (_dir, store, binding) = reviewed_swarm();
    for number in 1..=3 {
        round(&binding, number, &["a.txt"], None);
    }
    give_back(&binding, "worker", "pid-last", "a.txt").unwrap();
    done(&binding, "pid-last", None);
    let last = start(&binding, "last", "reviewer", &["a.txt"]);
    let beside = start(&binding, "beside", "verifier", &[]);
    enqueue(&binding, "queued", "verifier", &[]);
    done(&binding, &last, None);

    // A running check still reports.
    done(&binding, &beside, Some("`true`"));
    let again = json!({"text": "@worker look again"});
    binding
        .board(None, "swarm_post_message", &again, &call("call"))
        .unwrap();
    assert_eq!(binding.ready_members().unwrap(), Vec::<String>::new());
    let new = NewMember {
        name: "new".into(),
        role: "worker".into(),
        brief: "Do it".into(),
        files: Vec::new(),
        depends_on: Vec::new(),
        required: true,
        model: None,
    };
    let finish = binding.manage("finish", &json!({}), &StdFsBackend);
    for refused in [
        binding.enqueue(&new).unwrap_err(),
        binding.activate_queued("queued", "pid-q").unwrap_err(),
        give_back(&binding, "worker", "pid-r", "a.txt").unwrap_err(),
        binding.reserve("worker", "pid-w").unwrap_err(),
        finish.unwrap_err(),
        status(&store),
    ] {
        for part in [
            "Rework limit reached",
            "Unresolved checks: last",
            "/swarm resume",
        ] {
            assert!(refused.contains(part), "{part}: {refused}");
        }
    }
    kill(&binding, "queued");
    kill(&binding, "last");
    let finish = binding.manage("finish", &json!({}), &StdFsBackend);
    assert!(finish.unwrap_err().contains("Rework limit reached"));

    store.collaborate(Mode::Swarm, "resume").unwrap();
    assert_eq!(binding.ready_members().unwrap(), ["worker"]);
    // The work that already failed is no new round.
    let same_work = start(&binding, "same-work", "reviewer", &["a.txt"]);
    done(&binding, &same_work, None);
    for number in 10..=12 {
        round(&binding, number, &["a.txt"], None);
    }
    assert_eq!(binding.rework_limit().unwrap(), None);
    round(&binding, 13, &["a.txt"], None);
    assert!(binding.rework_limit().unwrap().is_some());
}

#[test]
fn a_run_stops_after_32_rounds_of_different_checks() {
    let (_dir, store, binding) = reviewed_swarm();
    let mut number = 0;
    for _ in 0..2 {
        for left in (0..32).rev() {
            number += 1;
            round(&binding, number, &[&format!("{number}.txt")], None);
            assert_eq!(binding.rework_limit().unwrap().is_some(), left == 0);
            kill(&binding, &format!("check-{number}"));
        }
        let limit = binding.rework_limit().unwrap().unwrap();
        assert!(limit.contains("failed in 32 rounds"), "{limit}");
        store.collaborate(Mode::Swarm, "resume").unwrap();
        assert_eq!(binding.rework_limit().unwrap(), None);
    }
}

#[test]
fn rework_counts_survive_a_restart_and_older_runs_still_load() {
    let (dir, store, binding) = reviewed_swarm();
    for number in 1..=3 {
        round(&binding, number, &["a.txt"], None);
    }
    drop((store, binding));
    let path = dir.path().join("session.jsonl");
    let tasks = path.with_extension("tasks.json");
    let saved = std::fs::read(&tasks).unwrap();
    let reopen = || {
        let session = Session::load_from_path(&path)
            .unwrap()
            .with_persistence_path(path.clone())
            .with_workspace_root(dir.path().to_path_buf());
        let store = session.task_store().unwrap();
        store.collaborate(Mode::Swarm, "resume").unwrap();
        let turn = TaskTurn::begin(store, None).unwrap().0;
        turn.collaboration.unwrap()
    };
    let binding = reopen();
    round(&binding, 4, &["a.txt"], None);
    assert!(binding.rework_limit().unwrap().is_some());
    drop(binding);

    let mut older: serde_json::Value = serde_json::from_slice(&saved).unwrap();
    let run = older["collaboration"].as_object_mut().unwrap();
    assert!(run.remove("rework").is_some());
    for member in run["members"].as_object_mut().unwrap().values_mut() {
        let member = member.as_object_mut().unwrap();
        member.remove("held");
        assert!(member.remove("failed_launches").is_some());
    }
    std::fs::write(&tasks, serde_json::to_vec(&older).unwrap()).unwrap();
    let binding = reopen();
    round(&binding, 4, &["a.txt"], None);
    assert_eq!(binding.rework_limit().unwrap(), None);
}

/// The storage limit must not turn finished work into an error.
#[test]
fn a_full_run_still_records_results() {
    let (_dir, store, binding) = swarm();
    enqueue(&binding, "worker", "worker", &["a.txt"]);
    binding.activate_queued("worker", "pid-worker").unwrap();
    // JSON writes each of these characters as six bytes (36 KB < 40 KB PAGE_BYTES).
    let brief = "\u{1}".repeat(6_000);
    let error = (0..255)
        .find_map(|index| {
            let member = NewMember {
                name: format!("queued-{index}"),
                role: "worker".into(),
                brief: brief.clone(),
                files: Vec::new(),
                depends_on: Vec::new(),
                required: true,
                model: None,
            };
            binding.enqueue(&member).err()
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
    config_home::use_own_config_home();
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
        gate_err.contains("Only the user can change that, with /swarm resume"),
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

/// The session `lead` sends this to the session of `store`. Returns the notice.
fn peer_event(
    store: &TaskStore,
    mailbox: &runtime::mailbox::Mailbox,
    event: &str,
    seq: u8,
    text: &str,
) -> String {
    let run_id = "5ef7c432-e225-43c0-9384-8d73fb3f1f10";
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
    let envelope = runtime::agent_mailbox::MailboxEnvelope {
        from: "lead".into(),
        to: "author".into(),
        kind: runtime::collaboration::PEER_KIND.into(),
        request_id: Some(run_id.into()),
        send_id: Some(eid),
        timestamp: 0,
        summary: None,
        color: None,
        delivery: runtime::turn_input::InputDelivery::Queue,
        body: body.to_string(),
    };
    store.receive_assignment(&envelope, mailbox).unwrap()
}

/// Only the user's stop makes the end of the members no news. If the peer ends the
/// run, the coordinator still has to learn of its members.
#[test]
fn a_run_that_its_peer_ended_was_not_stopped_by_the_user() {
    for by_peer in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        config_home::use_own_config_home();
        init_workspace_flags(dir.path(), BTreeMap::from([("teamwork".to_owned(), true)]));
        let session = Session::new()
            .with_persistence_path(dir.path().join("session.jsonl"))
            .with_workspace_root(dir.path().to_path_buf());
        let store = session.task_store().unwrap();
        let lead = runtime::mailbox::Mailbox::workspace_local(dir.path(), "lead".into());
        let task = "[skip-interview] --peer author Write report.txt";
        store.collaborate(Mode::Teamwork, task).unwrap();
        assert!(store.send_assignment(&lead).unwrap());
        let turn = TaskTurn::begin(store.clone(), None).unwrap().0;
        let binding = turn.collaboration.unwrap();
        assert!(!binding.is_stopped());

        if by_peer {
            let author = runtime::mailbox::Mailbox::workspace_local(dir.path(), "author".into());
            let mut sent = author.read_conversation("lead").unwrap().pop().unwrap();
            let mut body: serde_json::Value = serde_json::from_str(&sent.body).unwrap();
            let event = "0b1f7a52-3c1e-4d0a-9f55-000000000031";
            body["event"] = json!("cancelled");
            body["event_id"] = json!(event);
            sent.body = body.to_string();
            sent.send_id = Some(event.into());
            (sent.from, sent.to) = (sent.to, sent.from);
            store.receive_assignment(&sent, &lead).unwrap();
        } else {
            store.collaborate(Mode::Teamwork, "stop").unwrap();
        }
        let status = store.collaborate(Mode::Teamwork, "status").unwrap().message;
        assert!(status.contains("/teamwork Stopped"), "{status}");
        assert_eq!(binding.is_stopped(), !by_peer);
        let reminder = TaskTurn::begin(store, None).unwrap().1.unwrap_or_default();
        let told = reminder.contains("The user stopped the run with /teamwork stop.");
        assert_eq!(told, !by_peer, "{reminder}");
    }
}

/// `finish` accepted the work before the user ended the assignment.
#[test]
fn a_stop_after_finish_does_not_call_the_work_unverified() {
    let dir = tempfile::tempdir().unwrap();
    let _scope = runtime::WorkspaceRootScope::enter(dir.path());
    config_home::use_own_config_home();
    init_workspace_flags(dir.path(), BTreeMap::from([("teamwork".to_owned(), true)]));
    let session = Session::new()
        .with_persistence_path(dir.path().join("session.jsonl"))
        .with_workspace_root(dir.path().to_path_buf());
    let store = session.task_store().unwrap();
    let mailbox = runtime::mailbox::Mailbox::workspace_local(dir.path(), "author".into());
    peer_event(&store, &mailbox, "assign", 1, "Write report.txt");
    store.collaborate(Mode::Teamwork, "accept").unwrap();
    assert!(store.send_assignment(&mailbox).unwrap());
    let turn = TaskTurn::begin(store.clone(), None).unwrap().0;
    let binding = turn.collaboration.unwrap();
    std::fs::write(dir.path().join("report.txt"), "report").unwrap();
    done(
        &binding,
        &start(&binding, "writer", "worker", &["report.txt"]),
        None,
    );
    for role in ["reviewer", "verifier"] {
        let pid = start(&binding, role, role, &[]);
        let artifacts = binding.artifacts(&StdFsBackend).unwrap();
        binding.record_artifacts(&pid, artifacts).unwrap();
        done(&binding, &pid, Some("ok"));
    }
    binding.manage("finish", &json!({}), &StdFsBackend).unwrap();
    // The stop can come twice, as long as the peer has not got it.
    for _ in 0..2 {
        store.collaborate(Mode::Teamwork, "stop").unwrap();
    }
    let reminder = TaskTurn::begin(store, None).unwrap().1.unwrap();
    assert!(reminder.contains("The user stopped the run"), "{reminder}");
    assert!(
        reminder.contains("its work was verified before"),
        "{reminder}"
    );
    assert!(!reminder.contains("not verified"), "{reminder}");
}

/// Ask the worker `to`. `pid` is the member that asks, or the coordinator if it
/// is empty. Returns the number of the event.
fn ask(binding: &Binding, pid: &str, to: &str, text: &str) -> u64 {
    let input = json!({"action": "request", "to": to, "text": text});
    let context = call(&format!("{pid}-{input}"));
    let pid = (!pid.is_empty()).then_some(pid);
    match binding.handoff(pid, &input, &context).unwrap() {
        Handoff::Saved { event, .. } => event,
        Handoff::Page(page) => panic!("{page}"),
    }
}

/// The member `pid` answers `request` of the coordinator, which accepts that.
fn settle(binding: &Binding, pid: &str, request: &str) {
    for (pid, action) in [(Some(pid), "reply"), (None, "resolve")] {
        let input = json!({"action": action, "request_id": request, "revision": 1, "text": "8080"});
        let context = call(&input.to_string());
        binding.handoff(pid, &input, &context).unwrap();
    }
}

#[test]
fn a_peer_that_cancels_keeps_a_delivered_worker_from_starting() {
    let dir = tempfile::tempdir().unwrap();
    config_home::use_own_config_home();
    init_workspace_flags(dir.path(), BTreeMap::from([("teamwork".to_owned(), true)]));
    let session = Session::new()
        .with_persistence_path(dir.path().join("session.jsonl"))
        .with_workspace_root(dir.path().to_path_buf());
    let store = session.task_store().unwrap();
    let mailbox = runtime::mailbox::Mailbox::workspace_local(dir.path(), "author".into());
    peer_event(&store, &mailbox, "assign", 1, "Write report.txt");
    store.collaborate(Mode::Teamwork, "accept").unwrap();
    assert!(store.send_assignment(&mailbox).unwrap());
    let turn = TaskTurn::begin(store.clone(), None).unwrap().0;
    let binding = turn.collaboration.unwrap();
    let writer = start(&binding, "writer", "worker", &["report.txt"]);
    done(&binding, &writer, None);
    peer_event(&store, &mailbox, "cancel_request", 2, "");

    let event = ask(&binding, "", "writer", "Which port?");
    // The run would refuse it, so nobody tries.
    assert!(binding.reserve("writer", "pid-again").is_err());
    assert_eq!(binding.ready_members().unwrap(), [""; 0]);
    let receipt = binding.handoff_receipt(event).unwrap().unwrap();
    assert_eq!(receipt["execution"], "queued", "{receipt}");
    let reason = receipt["reason"].to_string();
    assert!(
        reason.contains("The peer requested cancellation"),
        "{receipt}"
    );
}

#[test]
fn cancelled_unaccepted_peer_offer_blocks_approve_and_shows_stop_guidance() {
    use runtime::mailbox::Mailbox;

    let dir = tempfile::tempdir().unwrap();
    config_home::use_own_config_home();
    init_workspace_flags(dir.path(), BTreeMap::from([("teamwork".to_owned(), true)]));
    let session = Session::new()
        .with_persistence_path(dir.path().join("session.jsonl"))
        .with_workspace_root(dir.path().to_path_buf());
    let store = session.task_store().unwrap();
    let mailbox = Mailbox::workspace_local(dir.path(), "author".into());
    let send_event = |event: &str, seq, text: &str| peer_event(&store, &mailbox, event, seq, text);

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

/// A run whose peer delivered `src/report.txt` and whose user confirmed it.
fn confirmed_peer_run() -> (
    tempfile::TempDir,
    std::path::PathBuf,
    runtime::WorkspaceRootScope,
    Binding,
) {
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

    let scope = runtime::WorkspaceRootScope::enter(&root);
    config_home::use_own_config_home();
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

    let lead_binding = TaskTurn::begin(store, None)
        .unwrap()
        .0
        .collaboration
        .unwrap();
    (dir, root, scope, lead_binding)
}

#[test]
fn peer_teamwork_contract_includes_peer_deliverables_and_git_diff() {
    let (_dir, _root, _scope, lead_binding) = confirmed_peer_run();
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

/// The names of a peer decide what the user confirms.
#[test]
fn a_peer_reply_shows_hidden_characters_as_the_status_does() {
    use runtime::agent_mailbox::MailboxEnvelope;
    use runtime::collaboration::PEER_KIND;
    use runtime::mailbox::Mailbox;
    use runtime::turn_input::InputDelivery;

    let dir = tempfile::tempdir().unwrap();
    init_workspace_flags(dir.path(), BTreeMap::from([("teamwork".to_owned(), true)]));
    let store = Session::new()
        .with_persistence_path(dir.path().join("session.jsonl"))
        .with_workspace_root(dir.path().to_path_buf())
        .task_store()
        .unwrap();
    let mailbox = Mailbox::workspace_local(dir.path(), "lead".into());
    let offer = "[skip-interview] --peer author Update the report";
    store.collaborate(Mode::Teamwork, offer).unwrap();
    assert!(store.send_assignment(&mailbox).unwrap());
    let author = Mailbox::workspace_local(dir.path(), "author".into());
    let run = author.read_conversation("lead").unwrap().pop().unwrap();
    let run = run.request_id.unwrap();

    let receive = |seq: u8, event: &str, text: &str, more: serde_json::Value| {
        let id = format!("0b1f7a52-3c1e-4d0a-9f55-0000000000{seq:02x}");
        let mut body = json!({
            "run": run, "event": event, "event_id": id, "assignment_id": run,
            "spec_revision": 1, "attempt": 1, "text": text,
        });
        let body_fields = body.as_object_mut().unwrap();
        body_fields.extend(more.as_object().unwrap().clone());
        let envelope = MailboxEnvelope {
            from: "author".into(),
            to: "lead".into(),
            kind: PEER_KIND.into(),
            request_id: Some(run.clone()),
            send_id: Some(id),
            timestamp: 0,
            summary: None,
            color: None,
            delivery: InputDelivery::Queue,
            body: body.to_string(),
        };
        store.receive_assignment(&envelope, &mailbox).unwrap()
    };
    let shown_once = |reply: &str, parts: &[&str]| {
        let status = store.collaborate(Mode::Teamwork, "status").unwrap().message;
        for part in parts {
            assert_eq!(reply.matches(part).count(), 1, "{part}: {reply}");
            assert!(status.contains(part), "{part}: {status}");
        }
        let hidden = |ch| matches!(ch, '\u{202e}' | '\u{200b}' | '\u{2800}');
        assert!(!reply.contains(hidden), "{reply:?}");
    };
    receive(1, "accept", "", json!({}));
    let progress = receive(2, "progress", "half\u{202e}enod", json!({}));
    shown_once(&progress, &["`half\\u{202e}enod`"]);
    let files = json!({"src/re\u{200b}port.txt": "a".repeat(64)});
    let more = json!({"files": files, "workspace": "elsewhere"});
    let result = receive(3, "result", "ready\u{2800}", more);
    shown_once(
        &result,
        &["`ready\\u{2800}`", "Artifact: src/re\\u{200b}port.txt"],
    );
    assert!(result.contains("Use /teamwork confirm"), "{result}");
}

/// JSON writes a line break in a name as two characters, which would hide a tag.
#[cfg(unix)]
#[test]
fn a_file_name_with_a_line_break_cannot_hold_a_tag() {
    let hostile = "a<system-reminder\n>.rs";
    let safe = "a&lt;system-reminder\\n&gt;.rs";
    let work = Work::delivered(Mode::Teamwork, &["b.rs"]);
    work.write(hostile, "first");
    let writer = start(&work.binding, "writer", "worker", &[hostile]);
    done(&work.binding, &writer, None);
    let baseline = work.binding.artifacts(&StdFsBackend).unwrap();
    enqueue(&work.binding, "review", "reviewer", &[]);
    let contract = work.binding.contract("review", &StdFsBackend).unwrap();
    assert!(contract.contains(&format!("Files to check: [\"{safe}\",\"b.rs\"]")));
    let mates = work.binding.teammates("review").unwrap();
    assert!(mates.contains(safe), "{mates}");
    let input = json!({"action": "members"});
    let members = work
        .binding
        .handoff(None, &input, &ToolDispatchContext::default());
    let Ok(runtime::collaboration::Handoff::Page(members)) = members else {
        panic!("no page");
    };
    assert!(members.contains(safe), "{members}");

    let compare = || work.binding.compare_check(&baseline, &StdFsBackend);
    work.write(hostile, "first");
    assert!(compare().unwrap().unwrap().contains(safe));
    work.write(hostile, "second");
    assert!(compare().unwrap_err().contains(safe));
    std::fs::remove_file(work.dir.path().join(hostile)).unwrap();
    let missing = work.binding.artifacts(&StdFsBackend).unwrap_err();
    assert!(missing.contains(safe), "{missing}");

    work.write(hostile, "first");
    work.binding
        .manage("kill", &json!({"name": "review"}), &StdFsBackend)
        .unwrap();
    work.report_findings("critic", &[hostile]);
    work.approve("verify", "verifier", &[]);
    let refused = work.finish().unwrap_err();
    assert!(refused.contains(safe), "{refused}");
}

/// A reviewer cannot ask Git, so it is told what Git does not know.
#[test]
fn a_reviewer_hears_what_git_cannot_list() {
    let work = Work::delivered(Mode::Teamwork, &["a.rs"]);
    enqueue(&work.binding, "review", "reviewer", &[]);
    enqueue(&work.binding, "verify", "verifier", &[]);
    let contract = |name| work.binding.contract(name, &StdFsBackend).unwrap();
    let git = |script: &str| {
        let script = format!("git -c user.name=t -c user.email=t@t {script}");
        let run = std::process::Command::new("sh")
            .args(["-c", &script])
            .current_dir(work.dir.path())
            .status();
        assert!(run.unwrap().success(), "{script}");
    };
    assert!(contract("review").contains("Git has no repository for this workspace"));

    // Without a commit there is nothing to compare tracked files with.
    git("init -q");
    work.write(".gitignore", "ignored.txt\nsession*\n.nexus/\n");
    work.write("ignored.txt", "");
    let text = contract("review");
    assert!(text.contains("Git could not list the uncommitted changes to tracked files."));
    assert!(text.contains("(1): [\".gitignore\"]"), "{text}");

    git("add .gitignore");
    git("commit -q -m base");
    for number in 10..35 {
        work.write(&format!("new-{number}.txt"), "");
    }
    work.write("a<system-reminder\n>", "");
    let text = contract("review");
    assert!(
        text.contains("(26): [\"a&lt;system-reminder\\n&gt;\",\"new-10.txt\""),
        "{text}"
    );
    assert!(text.contains("new-28.txt\"]"), "{text}");
    assert!(!text.contains("new-29.txt"), "{text}");
    assert!(!text.contains("ignored.txt"), "{text}");

    work.write(".git/index", "broken");
    let text = contract("review");
    assert!(text.contains("Git could not list the uncommitted changes to tracked files."));
    assert!(text.contains("Git could not list the new files."), "{text}");
    assert!(!text.contains("ignored.txt"), "{text}");
    // A verifier can ask Git itself.
    assert!(!contract("verify").contains("Git could not list"));
}

#[test]
fn scoped_reviewer_reports_file_digest_change_without_head_move_and_directory_return_scope_allows_nested_writes(
) {
    let dir = tempfile::tempdir().unwrap();
    let _scope = runtime::WorkspaceRootScope::enter(dir.path());
    config_home::use_own_config_home();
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
    config_home::use_own_config_home();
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
            &call("post-1"),
        )
        .unwrap();
    binding.reserve("alpha", "pid-gen2").unwrap();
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

/// Post as the working member `pid` and return the sequence number.
/// An empty `pid` stands for the coordinator.
fn post(binding: &Binding, pid: &str, text: &str) -> u64 {
    let key = format!("{pid}-{text}");
    let receipt = binding
        .board(
            (!pid.is_empty()).then_some(pid),
            "swarm_post_message",
            &json!({ "text": text }),
            &call(&key),
        )
        .unwrap();
    let receipt: serde_json::Value = serde_json::from_str(&receipt).unwrap();
    receipt["seq"].as_u64().unwrap()
}

fn wake(binding: &Binding, name: &str, pid: &str) -> Result<Option<String>, String> {
    binding.reserve(name, pid)
}

#[test]
fn a_called_member_starts_once_and_only_when_nothing_holds_it() {
    let (_dir, _store, binding) = swarm();
    let idle = start(&binding, "idle", "worker", &["a.txt"]);
    done(&binding, &idle, None);
    let poster = start(&binding, "poster", "worker", &["b.txt"]);
    // Thanks take no mention, so nobody starts to read them.
    let thanks = post(&binding, &poster, "Thanks idle, that works.");
    assert_eq!(binding.called_since(thanks).unwrap(), []);
    assert_eq!(binding.ready_members().unwrap(), [""; 0]);
    let first = post(&binding, &poster, "@idle one");
    assert_eq!(binding.called_since(first).unwrap()[0].name, "idle");
    // An earlier call does not count for a later post of somebody else.
    let other = post(&binding, &poster, "@nobody two");
    assert_eq!(binding.called_since(other).unwrap(), []);
    assert_eq!(binding.ready_members().unwrap(), ["idle"]);

    let barrier = std::sync::Barrier::new(8);
    let won = std::thread::scope(|scope| {
        let start = |index: usize| {
            let (binding, barrier) = (binding.clone(), &barrier);
            scope.spawn(move || {
                barrier.wait();
                wake(&binding, "idle", &format!("pid-race-{index}")).is_ok()
            })
        };
        let racers: Vec<_> = (0..8).map(start).collect();
        racers
            .into_iter()
            .map(|racer| usize::from(racer.join().unwrap()))
            .sum::<usize>()
    });
    assert_eq!(won, 1);
    let current = binding.member_agent_ids("idle").unwrap();
    done(&binding, current.last().unwrap(), None);

    // A failed worker holds the file of the called one.
    let owner = start(&binding, "owner", "worker", &[]);
    post(&binding, &owner, "@idle three");
    assert!(binding.record_write(&owner, "a.txt").is_ok());
    binding.member_done(&owner, None, None).unwrap();
    assert_eq!(binding.ready_members().unwrap(), [""; 0]);
    assert!(wake(&binding, "idle", "pid-held").is_err());
    kill(&binding, "owner");
    assert_eq!(binding.ready_members().unwrap(), ["idle"]);
}

/// The texts on the page that starts `pid`. They count as read once its session
/// is saved.
fn read(binding: &Binding, pid: &str) -> Vec<String> {
    let page = binding.unread_page(pid).unwrap();
    let page: serde_json::Value = serde_json::from_str(&page).unwrap();
    let posts = page["messages"].as_array().unwrap();
    let text = |post: &serde_json::Value| post["text"].as_str().unwrap().to_owned();
    posts.iter().map(text).collect()
}

/// A member reads, waits and ends, and a post comes in between. A wait for any
/// post hears an ordinary one, and other waits hear a call.
#[test]
fn a_post_around_a_wait_starts_the_member_once() {
    let parked = |since: u64| json!({"parked": true, "since": since});
    for (mentions_only, news) in [(true, "@reader look"), (false, "look")] {
        for moment in ["before", "after", "read", "saved"] {
            let case = format!("{moment} mentions_only={mentions_only}");
            let (_dir, _store, binding) = swarm();
            let reader = start(&binding, "reader", "worker", &["a.txt"]);
            let poster = start(&binding, "poster", "worker", &["b.txt"]);
            let wait = |since: u64| {
                let input = json!({"since": since, "mentions_only": mentions_only});
                let answer = binding.board(Some(&reader), "swarm_wait", &input, &call("wait"));
                answer.map(|text| serde_json::from_str::<serde_json::Value>(&text).unwrap())
            };
            post(&binding, &poster, "earlier");
            assert_eq!(
                read(&binding, &reader),
                ["Brief for poster (worker): Do it", "earlier"]
            );
            // Nobody can skip what it has not read.
            let refused = wait(4).unwrap_err();
            assert!(refused.contains("read up to #3"), "{refused}");

            let mut unread = vec![news];
            if moment == "before" {
                // The wait returns the post, but the result is never saved.
                post(&binding, &poster, news);
                assert_eq!(wait(3).unwrap()["messages"][0]["text"], news, "{case}");
            } else {
                assert_eq!(wait(3).unwrap(), parked(3), "{case}");
            }
            if moment == "after" || moment == "read" {
                post(&binding, &poster, news);
            }
            if moment == "read" {
                assert_eq!(read(&binding, &reader), [news], "{case}");
                unread = vec!["@reader again"];
                post(&binding, &poster, unread[0]);
            }
            done(&binding, &reader, None);
            if moment == "saved" {
                assert_eq!(binding.ready_members().unwrap(), [""; 0], "{case}");
                post(&binding, &poster, news);
            }
            assert_eq!(binding.ready_members().unwrap(), ["reader"], "{case}");
            wake(&binding, "reader", "pid-reader-2").unwrap();
            assert_eq!(read(&binding, "pid-reader-2"), unread, "{case}");
            assert_eq!(binding.ready_members().unwrap(), [""; 0], "{case}");
            done(&binding, "pid-reader-2", None);
            assert_eq!(binding.ready_members().unwrap(), [""; 0], "{case}");
            // The wait was over once it started again.
            post(&binding, &poster, "for nobody");
            assert_eq!(binding.ready_members().unwrap(), [""; 0], "{case}");
            assert_eq!(binding.member_agent_ids("reader").unwrap().len(), 2);
        }
    }
}

/// Nothing ran for the request, so the member still hears what it waited for.
#[test]
fn a_failed_launch_does_not_end_a_wait_for_any_post() {
    for moment in ["after", "during"] {
        let (_dir, _store, binding) = swarm();
        let reader = start(&binding, "reader", "worker", &["a.txt"]);
        let poster = start(&binding, "poster", "worker", &["b.txt"]);
        assert_eq!(
            read(&binding, &reader),
            ["Brief for poster (worker): Do it"]
        );
        let input = json!({"mentions_only": false});
        let context = call("wait");
        binding
            .board(Some(&reader), "swarm_wait", &input, &context)
            .unwrap();
        done(&binding, &reader, None);
        ask(&binding, "", "reader", "Which port?");
        for attempt in ["pid-lost-1", "pid-lost-2"] {
            wake(&binding, "reader", attempt).unwrap();
            if moment == "during" && attempt == "pid-lost-2" {
                post(&binding, &poster, "look");
            }
            binding.release_launch(attempt, "no model").unwrap();
        }
        let give = json!({"action": "request", "request_id": "R1", "revision": 1, "to": "poster", "text": "Which port?"});
        binding.handoff(None, &give, &call("give")).unwrap();
        if moment == "after" {
            assert_eq!(binding.ready_members().unwrap(), [""; 0]);
            post(&binding, &poster, "look");
        }
        assert_eq!(binding.ready_members().unwrap(), ["reader"], "{moment}");
        wake(&binding, "reader", "pid-reader-2").unwrap();
        assert_eq!(read(&binding, "pid-reader-2"), ["look"], "{moment}");
        done(&binding, "pid-reader-2", None);
        // Now the wait is over.
        post(&binding, &poster, "for nobody");
        assert_eq!(binding.ready_members().unwrap(), [""; 0], "{moment}");
    }
}

/// Nobody retries it by itself, so one evaluation costs one attempt.
#[test]
fn a_failed_launch_gives_the_place_back_a_few_times() {
    let (_dir, store, binding) = swarm();
    let idle = start(&binding, "idle", "worker", &[]);
    done(&binding, &idle, None);
    enqueue(&binding, "new", "worker", &["b.txt"]);
    let poster = start(&binding, "poster", "worker", &["c.txt"]);
    let seq = post(&binding, &poster, "@idle look");
    for attempt in 0..3 {
        assert_eq!(binding.ready_members().unwrap(), ["idle", "new"]);
        let pid = format!("pid-lost-{attempt}");
        let checkpoint = wake(&binding, "idle", &pid).unwrap();
        assert_eq!(checkpoint.as_deref(), Some(idle.as_str()));
        binding.release_launch(&pid, "no model").unwrap();
        assert_eq!(binding.member_agent_ids("idle").unwrap(), [idle.as_str()]);
        let pid = format!("pid-new-{attempt}");
        binding.activate_queued("new", &pid).unwrap();
        binding.release_launch(&pid, "no model").unwrap();
    }
    assert_eq!(binding.ready_members().unwrap(), [""; 0]);
    let report = status(&store);
    assert!(report.contains("idle (worker) waiting"), "{report}");
    assert!(report.contains("new (worker) failed"), "{report}");
    let calls = binding.called_since(seq).unwrap();
    assert_eq!(calls.len(), 1);
    let reason = calls[0].reason.as_deref().unwrap();
    assert!(reason.contains("3 launches failed") && reason.contains("no model"));
    // It does not start for this call by itself.
    assert!(calls[0].refused, "{calls:?}");

    for name in ["idle", "new"] {
        give_back(&binding, name, &format!("pid-{name}-back"), "a.txt").unwrap();
        done(&binding, &format!("pid-{name}-back"), None);
    }
    // The call is older than the new checkpoint, but nobody read it.
    assert_eq!(binding.ready_members().unwrap(), ["idle"]);
}

/// Run `test` while the state of the session cannot be read or written.
fn without_storage(dir: &std::path::Path, test: impl FnOnce()) {
    let saved = dir.join("session.tasks.json");
    let aside = dir.join("aside");
    std::fs::rename(&saved, &aside).unwrap();
    std::fs::create_dir(&saved).unwrap();
    test();
    std::fs::remove_dir(&saved).unwrap();
    std::fs::rename(&aside, &saved).unwrap();
}

/// Otherwise the member would look busy until the process ends.
#[test]
fn a_claim_that_could_not_be_released_is_released_later() {
    let (dir, _store, binding) = swarm();
    done(&binding, &start(&binding, "idle", "worker", &[]), None);
    enqueue(&binding, "new", "worker", &["b.txt"]);
    let poster = start(&binding, "poster", "worker", &["c.txt"]);
    post(&binding, &poster, "@idle look");
    wake(&binding, "idle", "pid-lost").unwrap();
    binding.activate_queued("new", "pid-new").unwrap();
    without_storage(dir.path(), || {
        assert!(binding.release_launch("pid-lost", "no model").is_err());
        assert!(binding.fail_launch("pid-new", "no model").is_err());
        assert!(binding.ready_members().is_err());
    });

    assert_eq!(binding.ready_members().unwrap(), ["idle"]);
    assert_eq!(binding.describe("new").unwrap()["status"], "failed");
    // It is done once, and never to a later claim.
    wake(&binding, "idle", "pid-idle-2").unwrap();
    assert_eq!(binding.ready_members().unwrap(), [""; 0]);
}

/// Nobody else reports for a member whose agent ended.
#[test]
fn a_result_that_could_not_be_recorded_fails_the_member_later() {
    let (dir, store, binding) = swarm();
    let one = start(&binding, "one", "worker", &["a.txt"]);
    let two = start(&binding, "two", "worker", &["b.txt"]);
    enqueue(&binding, "same", "worker", &["b.txt"]);
    without_storage(dir.path(), || {
        let saved = binding.member_done(&one, Some(one.clone()), None);
        assert!(saved.is_err());
        assert!(binding.member_done(&two, None, None).is_err());
    });
    // Nothing runs, so the check for a stalled run settles them.
    let stalled = binding.stalled(&|_| false).unwrap().unwrap();
    assert!(stalled.reason.contains("Worker one failed"), "{stalled:?}");
    let member = binding.describe("one").unwrap();
    assert_eq!(member["status"], "failed");
    let reason = member["reason"].to_string();
    assert!(reason.contains("could not be saved"), "{reason}");
    // Its agent ran, so its files stay held until somebody decides.
    assert_eq!(binding.ready_members().unwrap(), [""; 0]);
    give_back(&binding, "one", "pid-one-2", "a.txt").unwrap();
    done(&binding, "pid-one-2", None);
    kill(&binding, "two");
    assert_eq!(binding.ready_members().unwrap(), ["same"]);

    let check = start(&binding, "check", "verifier", &[]);
    without_storage(dir.path(), || {
        let blocked = binding.member_environment_blocked(&check, "no cargo");
        assert!(blocked.is_err());
    });
    // The next change settles it, whatever that is.
    post(&binding, "", "still here");
    assert!(status(&store).contains("check (verifier) failed"));
}

/// The coordinator reads what the save would have noted as unread.
#[test]
fn a_result_that_could_not_be_recorded_is_still_unread() {
    let (dir, store, binding) = swarm();
    let one = start(&binding, "one", "worker", &["a.txt"]);
    let two = start(&binding, "two", "worker", &["b.txt"]);
    without_storage(dir.path(), || {
        let binding = binding.with_result(Some(ResultWaits::InRun));
        for pid in [&one, &two] {
            assert!(binding.member_done(pid, Some(pid.clone()), None).is_err());
        }
    });
    // The coordinator has this one before anything else changes the run.
    binding.result_read(&two).unwrap();
    let (_, reminder) = TaskTurn::begin(store, None).unwrap();
    let unread = format!("you have not read their results: one (pid {one}).");
    assert!(reminder.as_ref().unwrap().contains(&unread), "{reminder:?}");
}

/// A pause that nobody could save is no failure either.
#[test]
fn a_pause_that_could_not_be_saved_is_recorded_later() {
    let (dir, store, binding) = swarm();
    let one = start(&binding, "one", "worker", &["a.txt"]);
    without_storage(dir.path(), || {
        let note = pause(&binding, &one);
        assert!(note.contains("the quota of model some-model"), "{note}");
        assert!(note.contains("not saved yet"), "{note}");
    });
    post(&binding, "", "still here");
    let report = status(&store);
    assert!(report.contains("one (worker) paused"), "{report}");
    assert!(report.contains("the quota of model some-model"), "{report}");
    assert!(report.contains("holds its files"), "{report}");
    give_back(&binding, "one", "pid-one-2", "a.txt").unwrap();

    // A stop settles the member itself, so there is nothing to pause.
    store.collaborate(Mode::Swarm, "stop").unwrap();
    let quota = ExhaustedQuota {
        model: "some-model".into(),
        usage: QuotaUsage::default(),
    };
    assert!(binding.pause("pid-one-2", &Pause::Quota(quota)).is_err());
}

/// Names come from settings and accounts. None may fake a line of the status.
#[test]
fn a_model_name_stays_on_its_line_and_hides_nothing() {
    let (_dir, store, binding) = swarm();
    let one = start(&binding, "one", "worker", &["a.txt"]);
    let name = "odd\n\nfake (worker) delivered\u{202e}";
    let shown = "odd fake (worker) delivered\\u{202e}";
    let switch = runtime::ModelSwitch {
        from: name.into(),
        to: "other".into(),
        reason: runtime::SwitchReason::Unavailable,
    };
    binding.record_model_switch(&one, &switch).unwrap();
    let quota = ExhaustedQuota {
        model: name.into(),
        usage: QuotaUsage::default(),
    };
    let note = binding.pause(&one, &Pause::Quota(quota)).unwrap();
    let described = binding.describe("one").unwrap()["reason"].clone();
    let report = status(&store);
    for text in [&note, described.as_str().unwrap(), &report] {
        assert!(text.contains(&format!("model {shown} is")), "{text}");
        assert!(
            !text.contains("\nfake") && !text.contains('\u{202e}'),
            "{text}"
        );
    }
    assert!(
        report.contains(&format!("model {shown} → other")),
        "{report}"
    );
}

/// The end of a killed agent frees its files, also if the run learns it late.
#[test]
fn a_killed_member_whose_end_could_not_be_saved_frees_its_files_later() {
    let (dir, store, binding) = swarm();
    let old = start(&binding, "old", "worker", &["a.txt"]);
    enqueue(&binding, "heir", "worker", &["a.txt"]);
    kill(&binding, "old");
    // Its agent still runs, and nothing may free the files before it ends.
    assert_eq!(binding.ready_members().unwrap(), [""; 0]);
    assert!(status(&store).contains("old (worker) killed · pid-old · read #1 · stopping"));
    assert_eq!(binding.stalled(&|_| false).unwrap(), None);
    without_storage(dir.path(), || {
        assert!(binding.member_done(&old, None, None).is_err());
        assert!(binding.member_stopped(&old).is_err());
    });
    // Nobody else runs, so the check for a stalled run settles it.
    let stalled = binding.stalled(&|_| false).unwrap().unwrap();
    assert_eq!(stalled.reason, "Ready to start with the next turn: heir.");
    let report = status(&store);
    assert!(report.contains("old (worker) killed"), "{report}");
    assert!(!report.contains("stopping"), "{report}");
    assert_eq!(binding.ready_members().unwrap(), ["heir"]);

    // Another process saves the session, so this one can only read it.
    let heir = "pid-heir";
    binding.activate_queued("heir", heir).unwrap();
    kill(&binding, "heir");
    let lock = std::fs::File::options()
        .write(true)
        .open(dir.path().join("session.writer.lock"))
        .unwrap();
    lock.lock().unwrap();
    let busy = binding.member_stopped(heir).unwrap_err();
    assert_eq!(busy, "session_commit_busy");
    drop(lock);
    assert!(binding.stalled(&|_| false).unwrap().is_some());
    let report = status(&store);
    assert!(report.contains("heir (worker) killed"), "{report}");
    assert!(!report.contains("stopping"), "{report}");
}

/// The host refused these starts, so they say nothing about the member.
#[test]
fn a_postponed_start_is_no_failed_launch() {
    let (_dir, store, binding) = swarm();
    enqueue(&binding, "new", "worker", &[]);
    for attempt in 0..5 {
        assert_eq!(binding.ready_members().unwrap(), ["new"], "{attempt}");
        let pid = format!("pid-{attempt}");
        binding.activate_queued("new", &pid).unwrap();
        binding.postpone_launch(&pid, "The user controls").unwrap();
    }
    let report = status(&store);
    assert!(report.contains("new (worker) queued"), "{report}");
    let reason = binding.describe("new").unwrap()["reason"].to_string();
    assert!(reason.contains("The user controls"), "{reason}");
}

#[test]
fn a_dependent_waits_while_its_upstream_has_new_work() {
    for mode in [Mode::Teamwork, Mode::Swarm] {
        let work = Work::delivered(mode, &["a.rs"]);
        let binding = &work.binding;
        let mut next = binding.assignment("on-a").unwrap();
        next.name = "next".into();
        next.files = vec!["b.rs".into()];
        next.depends_on = vec!["on-a".into()];
        binding.enqueue(&next).unwrap();
        assert_eq!(binding.ready_members().unwrap(), ["next"]);
        ask(binding, "", "on-a", "Which port?");
        assert_eq!(binding.ready_members().unwrap(), ["on-a"]);
        assert!(binding.activate_queued("next", "pid-early").is_err());
        if mode == Mode::Swarm {
            let seq = post(binding, "", "@next look");
            let called = binding.called_since(seq).unwrap();
            let reason = called[0].reason.as_deref();
            assert_eq!(reason, Some("It waits for on-a."));
        }
        wake(binding, "on-a", "pid-again").unwrap();
        settle(binding, "pid-again", "R1");
        done(binding, "pid-again", None);
        assert_eq!(binding.ready_members().unwrap(), ["next"]);
    }
}

/// Their briefs were written for the earlier task.
#[test]
fn a_corrected_task_drops_members_that_never_ran() {
    let work = Work::delivered(Mode::Teamwork, &["a.rs"]);
    for (name, launches) in [("waits", 1), ("failed", 3)] {
        enqueue(&work.binding, name, "worker", &[name]);
        for attempt in 0..launches {
            let pid = format!("pid-{name}-{attempt}");
            work.binding.activate_queued(name, &pid).unwrap();
            work.binding.release_launch(&pid, "no model").unwrap();
        }
    }
    let failed = work.binding.describe("failed").unwrap();
    assert_eq!(failed["status"], "failed", "{failed}");
    let command = |args: &str| work.store.collaborate(Mode::Teamwork, args).unwrap();
    command(r#"spec {"objective":"another task"}"#);
    let report = command("status").message;
    assert!(report.contains("on-a (worker)"), "{report}");
    command("approve 2");
    let turn = TaskTurn::begin(work.store.clone(), None).unwrap().0;
    let binding = turn.collaboration.unwrap();
    for name in ["waits", "failed"] {
        assert!(!report.contains(&format!("{name} (worker)")), "{report}");
        let mut again = binding.assignment("on-a").unwrap();
        again.name = name.into();
        again.brief = "Do the other task".into();
        again.files = vec![name.into()];
        binding.enqueue(&again).unwrap();
    }
    assert_eq!(binding.ready_members().unwrap(), ["failed", "waits"]);
}

/// Their briefs were written for the earlier task, but what they found still counts.
#[test]
fn a_corrected_task_does_not_repeat_a_check_by_itself() {
    let work = Work::delivered(Mode::Teamwork, &["a.rs"]);
    let binding = &work.binding;
    work.report_findings("queued", &["a.rs"]);
    let mut check = binding.assignment("queued").unwrap();
    check.name = "blocked".into();
    check.depends_on = vec!["on-a".into()];
    binding.enqueue(&check).unwrap();
    binding.activate_queued("blocked", "pid-blocked").unwrap();
    done(binding, "pid-blocked", None);
    give_back(binding, "on-a", "pid-lost", "a.rs").unwrap();
    binding.member_done("pid-lost", None, None).unwrap();
    let checks = ["blocked", "queued"];
    for name in checks {
        let mut again = binding.assignment(name).unwrap();
        again.brief = "Judge the first task".into();
        binding.recheck(&again).unwrap();
        assert_eq!(binding.describe(name).unwrap()["status"], name);
    }

    let command = |args: &str| work.store.collaborate(Mode::Teamwork, args).unwrap();
    command(r#"spec {"objective":"another task"}"#);
    command("approve 2");
    let turn = TaskTurn::begin(work.store.clone(), None).unwrap().0;
    let binding = turn.collaboration.unwrap();
    give_back(&binding, "on-a", "pid-back", "a.rs").unwrap();
    done(&binding, "pid-back", None);
    assert_eq!(binding.ready_members().unwrap(), [""; 0]);
    let report = command("status").message;
    for name in checks {
        let failed = format!("\n{name} (reviewer) failed");
        assert!(report.contains(&failed), "{report}");
        assert!(report.contains("the task was revised"), "{report}");
        let mut again = binding.assignment(name).unwrap();
        again.brief = "Judge the other task".into();
        binding.recheck(&again).unwrap();
    }
    assert_eq!(binding.ready_members().unwrap(), checks);
}

/// The user can go on as soon as the session can be saved again.
#[test]
fn a_command_settles_what_could_not_be_saved() {
    let work = Work::delivered(Mode::Teamwork, &["a.rs"]);
    let ran = start(&work.binding, "ran", "worker", &["b.rs"]);
    let killed = start(&work.binding, "killed", "worker", &["c.rs"]);
    kill(&work.binding, "killed");
    without_storage(work.dir.path(), || {
        assert!(work.binding.member_done(&ran, None, None).is_err());
        assert!(work.binding.member_stopped(&killed).is_err());
    });
    let correction = r#"spec {"objective":"another task"}"#;
    work.store.collaborate(Mode::Teamwork, correction).unwrap();
    let report = work.store.collaborate(Mode::Teamwork, "status").unwrap();
    let report = report.message;
    assert!(report.contains("ran (worker) failed"), "{report}");
    assert!(report.contains("killed (worker) killed"), "{report}");
    assert!(!report.contains("stopping"), "{report}");
}

#[test]
fn a_member_that_was_woken_too_often_refuses_a_call() {
    let (dir, store, binding) = swarm();
    init_rate_limits(
        dir.path(),
        RateLimitConfig {
            window_secs: 60,
            member_posts_per_window: 10_000,
            run_posts_per_window: 10_000,
            broadcast_recipients_per_window: 10_000,
            wakes_per_window: 10_000,
        },
    );
    done(&binding, &start(&binding, "idle", "worker", &[]), None);
    let poster = start(&binding, "poster", "worker", &["b.txt"]);
    // The first generation ran, and 63 more may start.
    for attempt in 0..63 {
        post(&binding, &poster, &format!("@idle {attempt}"));
        let pid = format!("pid-idle-{attempt}");
        wake(&binding, "idle", &pid).unwrap();
        done(&binding, &pid, None);
    }
    let seq = post(&binding, &poster, "@idle once more");
    assert_eq!(binding.ready_members().unwrap(), [""; 0]);
    assert!(wake(&binding, "idle", "pid-more").is_err());
    let calls = binding.called_since(seq).unwrap();
    assert!(calls[0].refused, "{calls:?}");
    assert!(status(&store).contains("called by #66 · wake budget exhausted"));
}

#[test]
fn a_call_says_what_each_member_waits_for() {
    let (_dir, _store, binding) = swarm();
    done(
        &binding,
        &start(&binding, "idle", "worker", &["a.txt"]),
        None,
    );
    start(&binding, "busy", "worker", &["b.txt"]);
    let lost = start(&binding, "lost", "worker", &["c.txt"]);
    binding.member_done(&lost, None, None).unwrap();
    binding
        .enqueue(&NewMember {
            name: "next".into(),
            role: "worker".into(),
            brief: "Do it".into(),
            files: Vec::new(),
            depends_on: vec!["busy".into()],
            required: true,
            model: None,
        })
        .unwrap();
    let poster = start(&binding, "poster", "worker", &["d.txt"]);
    let seq = post(&binding, &poster, "@all look");
    let reasons: BTreeMap<_, _> = binding
        .called_since(seq)
        .unwrap()
        .into_iter()
        .map(|call| {
            assert!(!call.refused);
            (call.name, call.reason)
        })
        .collect();
    assert_eq!(reasons["idle"], None);
    for (name, part) in [
        ("busy", "at work"),
        ("lost", "Return it to continue"),
        ("next", "waits for busy"),
    ] {
        let reason = reasons[name].as_deref().unwrap();
        assert!(reason.contains(part), "{name}: {reason}");
    }
}

/// No board shows a request between Teamwork members.
#[test]
fn new_work_starts_a_delivered_teamwork_worker_once() {
    let work = Work::delivered(Mode::Teamwork, &["a.rs"]);
    let binding = &work.binding;
    let shown = |state: &str| {
        let report = work.store.collaborate(Mode::Teamwork, "status").unwrap();
        assert!(report.message.contains(state), "{}", report.message);
    };
    shown("on-a (worker) delivered");
    assert_eq!(binding.describe("on-a").unwrap()["status"], "delivered");
    let input = json!({"action": "request", "to": "nobody", "text": "Which port?"});
    assert!(binding.handoff(None, &input, &call("nobody")).is_err());
    assert_eq!(binding.ready_members().unwrap(), [""; 0]);

    ask(binding, "", "on-a", "Which port?");
    shown("has new work");
    assert_eq!(binding.ready_members().unwrap(), ["on-a"]);
    wake(binding, "on-a", "pid-lost").unwrap();
    binding.release_launch("pid-lost", "no model").unwrap();
    assert_eq!(binding.ready_members().unwrap(), ["on-a"]);

    wake(binding, "on-a", "pid-again").unwrap();
    assert_eq!(binding.ready_members().unwrap(), [""; 0]);
    // This generation may not see what arrives while it runs.
    ask(binding, "", "on-a", "Which path?");
    settle(binding, "pid-again", "R1");
    done(binding, "pid-again", None);
    assert_eq!(binding.ready_members().unwrap(), ["on-a"]);
    let assert_open = || {
        let finish = binding.manage("finish", &json!({}), &StdFsBackend);
        let refused = finish.unwrap_err();
        assert!(refused.contains("R2 round 1"), "{refused}");
    };
    assert_open();

    // What a failed generation took is not done either.
    wake(binding, "on-a", "pid-failed").unwrap();
    assert!(binding.requests_for("pid-failed").unwrap().is_some());
    binding.member_done("pid-failed", None, None).unwrap();
    give_back(binding, "on-a", "pid-back", "a.rs").unwrap();
    done(binding, "pid-back", None);
    assert_eq!(binding.ready_members().unwrap(), [""; 0]);
    assert_open();
}

/// A finished member and the coordinator can look for ready members at once.
#[test]
fn one_of_several_starters_gets_a_member() {
    for mode in [Mode::Teamwork, Mode::Swarm] {
        let work = Work::delivered(mode, &["a.rs"]);
        let binding = &work.binding;
        ask(binding, "", "on-a", "Which port?");
        enqueue(binding, "new", "worker", &["b.rs"]);
        let barrier = std::sync::Barrier::new(6);
        let won = std::thread::scope(|scope| {
            let starts: Vec<_> = (0..6)
                .map(|starter| {
                    let barrier = &barrier;
                    scope.spawn(move || {
                        barrier.wait();
                        let woke = wake(binding, "on-a", &format!("pid-woke-{starter}"));
                        let new = binding.activate_queued("new", &format!("pid-new-{starter}"));
                        (usize::from(woke.is_ok()), usize::from(new.is_ok()))
                    })
                })
                .collect();
            starts
                .into_iter()
                .map(|start| start.join().unwrap())
                .fold((0, 0), |sum, won| (sum.0 + won.0, sum.1 + won.1))
        });
        assert_eq!(won, (1, 1));
        assert_eq!(binding.ready_members().unwrap(), [""; 0]);
    }
}

/// The launch asks for its actor after the session knows the agent.
#[test]
fn a_stop_between_reservation_and_registration_ends_the_launch() {
    let (_dir, store, binding) = swarm();
    let idle = start(&binding, "idle", "worker", &[]);
    done(&binding, &idle, None);
    let poster = start(&binding, "poster", "worker", &["b.txt"]);
    post(&binding, &poster, "@idle look");
    wake(&binding, "idle", "pid-late").unwrap();
    assert_eq!(binding.actor("pid-late").unwrap(), "idle");
    store.collaborate(Mode::Swarm, "stop").unwrap();
    assert!(binding.actor("pid-late").is_err());
    assert!(binding.release_launch("pid-late", "stopped").is_err());
    assert!(binding.ready_members().is_err());
    assert!(wake(&binding, "idle", "pid-after").is_err());
}

#[test]
fn members_start_outside_a_turn_only_with_a_known_and_ordered_mode() {
    use runtime::background_tasks::BackgroundTasks;
    use runtime::PermissionMode::{Allow, DangerFullAccess, Prompt, ReadOnly, WorkspaceWrite};
    use std::sync::{Arc, Mutex};
    assert_eq!(DangerFullAccess.lower(ReadOnly), Some(ReadOnly));
    assert_eq!(WorkspaceWrite.lower(Allow), Some(WorkspaceWrite));
    assert_eq!(Prompt.lower(Prompt), Some(Prompt));
    assert_eq!(Prompt.lower(ReadOnly), None);
    assert_eq!(Allow.lower(Prompt), None);

    let tasks = BackgroundTasks::default();
    let child = tasks.for_agent("poster");
    assert_eq!(child.permission_mode(), None);
    assert!(child.outside_turn().is_err());
    let mode = Arc::new(Mutex::new(DangerFullAccess));
    tasks.bind_permissions(
        Arc::clone(&mode),
        runtime::RuntimePermissionRuleConfig::default(),
    );
    assert_eq!(child.permission_mode(), Some(DangerFullAccess));
    *mode.lock().unwrap() = ReadOnly;
    assert_eq!(child.permission_mode(), Some(ReadOnly));

    assert_eq!(child.outside_turn(), Ok(ReadOnly));
    let epoch = tasks.begin_pause(|| ());
    assert_eq!(child.outside_turn(), Err("The user controls the tools now"));
    tasks.resume_operations(epoch).unwrap();
    assert_eq!(child.outside_turn(), Ok(ReadOnly));
    tasks.begin_shutdown();
    assert_eq!(child.outside_turn(), Err("The session is closing"));
}

#[test]
fn a_stall_is_reported_once_per_state() {
    let (_dir, store, binding) = swarm();
    let reason = || {
        let stalled = binding.stalled(&|_| false).unwrap();
        stalled.map(|stalled| stalled.reason)
    };
    assert_eq!(reason(), None);
    let owner = start(&binding, "owner", "worker", &["a.txt"]);
    assert_eq!(reason(), None);
    binding.member_done(&owner, None, None).unwrap();
    // Its result is still on the way to the coordinator.
    assert_eq!(binding.stalled(&|pid| pid == owner).unwrap(), None);
    let held = "Worker owner failed and holds its files until it is returned or retired. The next step is for coordinator: return owner.";
    assert_eq!(reason().as_deref(), Some(held));
    assert_eq!(reason(), None);
    // A turn of a reopened session reads the same saved state.
    let reopened = TaskTurn::begin(store.clone(), None).unwrap().0;
    let reopened = reopened.collaboration.unwrap();
    assert_eq!(reopened.stalled(&|_| false).unwrap(), None);

    enqueue(&binding, "later", "worker", &["b.txt"]);
    kill(&binding, "owner");
    assert_eq!(
        reason().as_deref(),
        Some("Ready to start with the next turn: later."),
        "{}",
        status(&store)
    );
    binding.activate_queued("later", "pid-later").unwrap();
    let seq = post(&binding, "pid-later", "done");
    assert_eq!(seq, 3);
    done(&binding, "pid-later", None);
    let missing =
        "No verifier has approved the work yet. The next step is for coordinator: add a verifier.";
    assert_eq!(reason().as_deref(), Some(missing));
    let check = start(&binding, "check", "verifier", &[]);
    done(&binding, &check, None);
    let failed = "Check check gave no evidence. The next step is for coordinator: add the check check again with a revised brief.";
    assert_eq!(reason().as_deref(), Some(failed));
    store.collaborate(Mode::Swarm, "stop").unwrap();
    assert_eq!(reason(), None);
}

/// A coordinator turn whose model only says "ok".
struct Coordinator;

#[async_trait::async_trait]
impl runtime::ApiClient for Coordinator {
    async fn stream(
        &mut self,
        _request: runtime::ApiRequest,
    ) -> Result<runtime::AssistantEventStream, runtime::RuntimeError> {
        use runtime::AssistantEvent::{MessageStop, TextDelta};
        let events = [Ok(TextDelta("ok".into())), Ok(MessageStop)];
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

struct Host {
    tasks: runtime::background_tasks::BackgroundTasks,
    completions: runtime::subagent_completion::Completions,
    stalls: Vec<String>,
}

impl runtime::RuntimeObserver for Host {
    fn background_tasks(&self) -> Option<runtime::background_tasks::BackgroundTasks> {
        Some(self.tasks.clone())
    }

    fn completion_due(&self, started: Option<&str>) -> bool {
        self.completions.due(started)
    }

    fn on_collaboration_stalled(&mut self, stalled: &runtime::collaboration::Stalled) {
        self.stalls.push(stalled.reason.clone());
    }
}

/// The task of an agent ends before the session has its result.
#[tokio::test]
async fn a_result_on_its_way_is_no_stall() {
    use runtime::background_tasks::{BackgroundTask, BackgroundTaskKind, BackgroundTaskStatus};
    use runtime::{SubagentIdentity, SubagentLifecycle, SubagentPhase};
    let dir = tempfile::tempdir().unwrap();
    config_home::use_own_config_home();
    init_workspace_flags(dir.path(), BTreeMap::from([("swarm".to_owned(), true)]));
    let session = Session::new()
        .with_persistence_path(dir.path().join("session.jsonl"))
        .with_workspace_root(dir.path().to_path_buf());
    let store = session.task_store().unwrap();
    store.collaborate(Mode::Swarm, "split the work").unwrap();
    let turn = TaskTurn::begin(store, None).unwrap().0;
    let binding = turn.collaboration.unwrap();
    let owner = start(&binding, "owner", "worker", &[]);
    done(&binding, &owner, None);

    let mut host = Host {
        tasks: runtime::background_tasks::BackgroundTasks::default(),
        completions: runtime::subagent_completion::Completions::default(),
        stalls: Vec::new(),
    };
    let lifecycle = |phase| SubagentLifecycle {
        completion_notification: (phase == SubagentPhase::Finished).then(|| "result".into()),
        tool_call_id: "add".into(),
        assistant_message_id: None,
        phase,
        seq: 0,
        agent: SubagentIdentity {
            agent_id: owner.clone(),
            name: "owner".into(),
            description: "worker owner".into(),
            subagent_type: None,
            model: None,
            color: None,
            background: true,
        },
        status: None,
        started_at: None,
        completed_at: None,
        raw_output: None,
        outside_turn: true,
    };
    host.completions.begin();
    host.completions
        .lifecycle(&lifecycle(SubagentPhase::Started));
    let task = BackgroundTask::new(owner.clone(), BackgroundTaskKind::Agent, "owner".into());
    host.tasks.register(task, runtime::HookAbortSignal::new());
    host.tasks.update(&owner, |task| {
        task.status = BackgroundTaskStatus::Completed;
    });

    let mut coordinator = runtime::ConversationRuntime::new(
        session,
        Coordinator,
        runtime::StaticToolExecutor::new(),
        runtime::PermissionPolicy::new(runtime::PermissionMode::ReadOnly),
        runtime::SystemPrompt::default(),
    );
    let prompt = |text: &str| vec![runtime::ContentBlock::Text { text: text.into() }];
    coordinator
        .run_turn_with_blocks(prompt("the result is on its way"), None, Some(&mut host))
        .await
        .unwrap();
    assert_eq!(host.stalls, [""; 0]);
    host.completions
        .lifecycle(&lifecycle(SubagentPhase::Finished));
    coordinator
        .run_turn_with_blocks(prompt("it waits for the next turn"), None, Some(&mut host))
        .await
        .unwrap();
    assert_eq!(host.stalls, [""; 0]);
    host.completions.close();
    assert_eq!(host.completions.drain().len(), 1);
    coordinator
        .run_turn_with_blocks(prompt("here it is"), None, Some(&mut host))
        .await
        .unwrap();
    assert_eq!(
        host.stalls,
        ["No verifier has approved the work yet. The next step is for coordinator: add a verifier."]
    );
}

/// Local work replaces a delivered file. Nothing else excuses a difference.
#[test]
fn only_files_of_local_workers_may_differ_from_a_peer_delivery() {
    let (_dir, root, _scope, binding) = confirmed_peer_run();
    let report = root.join("src/report.txt");
    let artifacts = || binding.artifacts(&StdFsBackend);
    let mismatch = || {
        let error = artifacts().unwrap_err();
        assert!(error.contains("Peer artifact mismatch"), "{error}");
    };
    artifacts().unwrap();
    std::fs::write(&report, "edited\n").unwrap();
    mismatch();
    let lost = start(&binding, "lost", "worker", &["src/report.txt"]);
    binding.fail_launch(&lost, "no model").unwrap();
    mismatch();
    kill(&binding, "lost");
    let other = start(&binding, "other", "worker", &[]);
    assert!(binding.record_write(&other, "notes.txt").unwrap());
    mismatch();

    assert!(binding.record_write(&other, "src/report.txt").unwrap());
    let edited = artifacts().unwrap();
    assert!(edited.digests()["src/report.txt"].is_some());
    std::fs::remove_file(&report).unwrap();
    assert!(artifacts().unwrap().digests()["src/report.txt"].is_none());

    let commit = "git -c user.name=t -c user.email=t@t commit -q --allow-empty -m next";
    let committed = std::process::Command::new("sh")
        .args(["-c", commit])
        .current_dir(&root)
        .status();
    assert!(committed.unwrap().success());
    let error = artifacts().unwrap_err();
    assert!(error.contains("base revision mismatch"), "{error}");
}

const NO_OVERALL_REVIEW: &str = "No reviewer has approved all deliverables together yet. The next step is for coordinator: add a reviewer without files.";
const NOT_FINISHED: &str = "The work is delivered but not finished. The next step is for coordinator: call teamwork(action=finish).";
const OMIT_FILES: &str = "Omit files, so that it checks all deliverables.";

/// A running collaboration whose deliverables are real files.
struct Work {
    dir: tempfile::TempDir,
    _scope: runtime::WorkspaceRootScope,
    store: TaskStore,
    binding: Binding,
}

fn owner(file: &str) -> String {
    format!("on-{}", file.trim_end_matches(".rs"))
}

impl Work {
    /// Workers delivered `files`.
    fn delivered(mode: Mode, files: &[&str]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let scope = runtime::WorkspaceRootScope::enter(dir.path());
        let flags = ["teamwork", "swarm"].map(|flag| (flag.to_owned(), true));
        config_home::use_own_config_home();
        init_workspace_flags(dir.path(), BTreeMap::from(flags));
        let session = Session::new()
            .with_persistence_path(dir.path().join("session.jsonl"))
            .with_workspace_root(dir.path().to_path_buf());
        let store = session.task_store().unwrap();
        let task = match mode {
            Mode::Teamwork => "[skip-interview] split the work",
            Mode::Swarm => "split the work",
        };
        store.collaborate(mode, task).unwrap();
        let turn = TaskTurn::begin(store.clone(), None).unwrap().0;
        let work = Self {
            dir,
            _scope: scope,
            store,
            binding: turn.collaboration.unwrap(),
        };
        for file in files {
            work.write(file, "first");
            let pid = start(&work.binding, &owner(file), "worker", &[file]);
            done(&work.binding, &pid, None);
        }
        work
    }

    fn write(&self, file: &str, text: &str) {
        std::fs::write(self.dir.path().join(file), text).unwrap();
    }

    /// Start a check and record what it judges.
    fn check(&self, name: &str, role: &str, files: &[&str]) -> String {
        let pid = start(&self.binding, name, role, files);
        self.judge(&pid);
        pid
    }

    fn judge(&self, pid: &str) {
        let artifacts = self.binding.artifacts(&StdFsBackend).unwrap();
        self.binding.record_artifacts(pid, artifacts).unwrap();
    }

    fn approve(&self, name: &str, role: &str, files: &[&str]) {
        done(&self.binding, &self.check(name, role, files), Some("ok"));
    }

    fn report_findings(&self, name: &str, files: &[&str]) {
        done(&self.binding, &self.check(name, "reviewer", files), None);
    }

    /// A verifier reports a failure.
    fn fail(&self, name: &str, files: &[&str]) {
        done(&self.binding, &self.check(name, "verifier", files), None);
    }

    /// Start a worker the way its launch does.
    fn begin(&self, name: &str, files: &[&str]) -> String {
        let pid = start(&self.binding, name, "worker", files);
        self.binding
            .record_before(&pid, None, &StdFsBackend)
            .unwrap();
        pid
    }

    /// Return the worker of `file` and let it write `text`.
    fn correct(&self, file: &str, text: &str) {
        let pid = format!("pid-{file}-{text}");
        give_back(&self.binding, &owner(file), &pid, file).unwrap();
        self.write(file, text);
        done(&self.binding, &pid, None);
    }

    fn retry(&self, name: &str, brief: &str, pid: &str, files: &[&str]) -> Result<(), String> {
        let files: Vec<_> = files.iter().map(ToString::to_string).collect();
        repeat(&self.binding, name, "reviewer", pid, brief, &files)?;
        self.judge(pid);
        Ok(())
    }

    /// The coordinator cannot retire this check.
    fn assert_kept(&self, name: &str) {
        let kill = self
            .binding
            .manage("kill", &json!({"name": name}), &StdFsBackend);
        let refused = kill.unwrap_err();
        assert!(refused.contains("needs no retiring"), "{refused}");
    }

    fn finish(&self) -> Result<String, String> {
        self.binding.manage("finish", &json!({}), &StdFsBackend)
    }

    /// Why the run stands still. The user must not know this state yet.
    fn stall(&self) -> String {
        let stalled = self.binding.stalled(&|_| false).unwrap();
        stalled.unwrap().reason
    }

    fn assert_open(&self, reviewer: &str) {
        self.assert_open_for("Reviewer", reviewer);
    }

    fn assert_open_for(&self, role: &str, name: &str) {
        let refused = self.finish().unwrap_err();
        let expected = format!("{role} {name} has open findings on");
        assert!(refused.contains(&expected), "{refused}");
        assert!(refused.contains("Return the work"), "{refused}");
    }
}

#[test]
fn an_approval_does_not_outweigh_findings_on_the_same_content() {
    let cases = [
        (Mode::Swarm, true, &["a.rs"][..]),
        (Mode::Swarm, false, &["a.rs"]),
        (Mode::Swarm, false, &[]),
        (Mode::Teamwork, true, &["a.rs"]),
        (Mode::Teamwork, false, &["a.rs"]),
    ];
    for (mode, findings_first, judged) in cases {
        let work = Work::delivered(mode, &["a.rs", "c.rs"]);
        let critic = work.check("critic", "reviewer", judged);
        let friend = work.check("friend", "reviewer", &["a.rs"]);
        if findings_first {
            done(&work.binding, &critic, None);
            done(&work.binding, &friend, Some("ok"));
        } else {
            done(&work.binding, &friend, Some("ok"));
            done(&work.binding, &critic, None);
        }
        // Later work on another file, and an approval that only came then.
        work.correct("c.rs", "second");
        work.approve("other", "reviewer", &["c.rs"]);
        work.approve("late", "reviewer", &["a.rs"]);
        work.approve("verify", "verifier", &[]);
        work.assert_open("critic");
        let kill = work
            .binding
            .manage("kill", &json!({"name": "critic"}), &StdFsBackend);
        if mode == Mode::Teamwork {
            assert!(kill.unwrap_err().contains("needs no retiring"));
            work.assert_open("critic");
        } else {
            work.finish().unwrap();
        }
    }
}

/// The approval of the other reviewer stays valid.
#[test]
fn a_swarm_finishes_once_the_reviewer_with_findings_is_killed() {
    for findings_first in [true, false] {
        let work = Work::delivered(Mode::Swarm, &["a.rs"]);
        let critic = work.check("critic", "reviewer", &["a.rs"]);
        let friend = work.check("friend", "reviewer", &[]);
        work.approve("verify", "verifier", &[]);
        if findings_first {
            done(&work.binding, &critic, None);
            done(&work.binding, &friend, Some("ok"));
        } else {
            done(&work.binding, &friend, Some("ok"));
            done(&work.binding, &critic, None);
        }
        work.assert_open("critic");
        kill(&work.binding, "critic");
        work.finish().unwrap();
    }
}

#[test]
fn corrected_work_that_a_new_reviewer_approves_ends_the_findings() {
    for mode in [Mode::Swarm, Mode::Teamwork] {
        for judged in [&["a.rs"][..], &[]] {
            let work = Work::delivered(mode, &["a.rs", "c.rs"]);
            work.report_findings("critic", judged);
            work.correct("a.rs", "second");
            if judged.is_empty() {
                // Nobody knows which file the findings mean.
                work.approve("part", "reviewer", &["a.rs"]);
                work.approve("verify-part", "verifier", &[]);
                work.assert_open("critic");
            }
            work.approve("again", "reviewer", &[]);
            work.approve("verify", "verifier", &[]);

            // The judged content must not come back.
            work.write("a.rs", "first");
            work.assert_open("critic");
            work.write("a.rs", "second");
            work.finish().unwrap();
        }
    }
}

#[test]
fn findings_on_several_files_need_one_approval_of_all() {
    let work = Work::delivered(Mode::Swarm, &["a.rs", "b.rs"]);
    work.report_findings("critic", &["a.rs", "b.rs"]);
    work.correct("a.rs", "second");
    work.approve("only-a", "reviewer", &["a.rs"]);
    work.approve("only-b", "reviewer", &["b.rs"]);
    work.approve("verify", "verifier", &[]);
    work.assert_open("critic");
    work.approve("both", "reviewer", &["a.rs", "b.rs"]);
    work.finish().unwrap();
}

/// Once all of it changed, nobody has to know which file the findings mean.
#[test]
fn separate_approvals_of_all_corrected_files_end_findings() {
    let work = Work::delivered(Mode::Teamwork, &["a.rs", "b.rs"]);
    work.report_findings("critic", &["a.rs", "b.rs"]);
    work.correct("a.rs", "second");
    work.correct("b.rs", "second");
    work.retry("critic", "Look again", "pid-hangs", &["a.rs", "b.rs"])
        .unwrap();
    kill(&work.binding, "critic");
    work.binding.member_stopped("pid-hangs").unwrap();
    work.approve("only-a", "reviewer", &["a.rs"]);
    work.approve("verify", "verifier", &[]);
    assert!(work.finish().is_err(), "nobody approved b.rs");
    work.approve("only-b", "reviewer", &["b.rs"]);
    work.write("a.rs", "first");
    work.assert_open("critic");
    work.write("a.rs", "second");
    // The findings are gone, but nobody has judged both files together.
    let refused = work.finish().unwrap_err();
    assert!(refused.contains("covers only some"), "{refused}");
    work.approve("whole", "reviewer", &[]);
    work.finish().unwrap();
}

/// An approval of content that changed again covers nothing.
#[test]
fn an_outdated_approval_does_not_help_to_end_findings() {
    let work = Work::delivered(Mode::Teamwork, &["a.rs", "b.rs"]);
    work.report_findings("critic", &["a.rs", "b.rs"]);
    work.correct("a.rs", "second");
    work.approve("only-a", "reviewer", &["a.rs"]);
    work.correct("b.rs", "second");
    // The user can change it as well, which returns no worker.
    work.write("a.rs", "third");
    work.approve("only-b", "reviewer", &["b.rs"]);
    // Only findings that ended leave no trace in a check that failed.
    work.retry("critic", "Look again", "pid-breaks", &["a.rs", "b.rs"])
        .unwrap();
    work.binding.member_done("pid-breaks", None, None).unwrap();
    let stalled = work.binding.stalled(&|_| false).unwrap().unwrap();
    assert!(stalled.reason.contains("critic failed"), "{stalled:?}");
}

#[test]
fn a_file_that_was_removed_or_restored_counts_as_changed() {
    let work = Work::delivered(Mode::Swarm, &["a.rs", "c.rs"]);
    let removed = work.dir.path().join("a.rs");
    work.report_findings("critic", &["a.rs"]);
    give_back(&work.binding, "on-a", "pid-removes", "a.rs").unwrap();
    std::fs::remove_file(&removed).unwrap();
    done(&work.binding, "pid-removes", None);
    kill(&work.binding, "on-a");
    work.approve("verify", "verifier", &[]);
    assert!(work.finish().unwrap_err().contains("\"a.rs\""));
    work.report_findings("misses-it", &[]);
    work.approve("again", "reviewer", &[]);
    work.assert_open("misses-it");
    let restores = start(&work.binding, "restores", "worker", &["a.rs"]);
    work.write("a.rs", "second");
    done(&work.binding, &restores, None);
    work.approve("last", "reviewer", &[]);
    work.approve("verify-last", "verifier", &[]);
    work.finish().unwrap();
}

#[test]
fn a_retry_that_passes_ends_its_findings_and_one_that_breaks_does_not() {
    let work = Work::delivered(Mode::Teamwork, &["a.rs", "c.rs"]);
    work.report_findings("critic", &["a.rs"]);
    work.retry("critic", "Look again", "pid-breaks", &["a.rs"])
        .unwrap();
    work.binding.member_done("pid-breaks", None, None).unwrap();
    // After other work, only open findings keep a check from being retired.
    work.correct("c.rs", "second");
    work.assert_kept("critic");
    work.retry("critic", "Look once more", "pid-passes", &["a.rs"])
        .unwrap();
    done(&work.binding, "pid-passes", Some("ok"));
    work.approve("whole", "reviewer", &[]);
    work.approve("verify", "verifier", &[]);
    work.finish().unwrap();
}

/// Members that join or leave change the set of deliverables, not the work.
#[test]
fn other_members_do_not_end_findings() {
    for mode in [Mode::Swarm, Mode::Teamwork] {
        for joins in [true, false] {
            let work = Work::delivered(mode, &["a.rs"]);
            work.write("docs.md", "docs");
            if joins {
                work.report_findings("critic", &[]);
                work.approve("friend", "reviewer", &["a.rs", "docs.md"]);
            } else {
                work.approve("friend", "reviewer", &["docs.md"]);
                work.report_findings("critic", &[]);
                kill(&work.binding, "friend");
                work.approve("again", "reviewer", &[]);
            }
            work.approve("verify", "verifier", &[]);
            work.assert_open("critic");
        }
    }
}

/// Nobody corrected anything, so a new reviewer cannot outweigh the findings.
#[test]
fn work_without_a_result_does_not_end_findings_on_everything() {
    let cases = [
        (Mode::Swarm, "failed"),
        (Mode::Teamwork, "failed"),
        (Mode::Swarm, "unchanged"),
        (Mode::Teamwork, "unchanged"),
        (Mode::Swarm, "noop"),
        (Mode::Teamwork, "noop"),
        (Mode::Teamwork, "spec"),
        (Mode::Swarm, "earlier"),
        (Mode::Teamwork, "earlier"),
    ];
    let mut ended = Vec::new();
    for (mode, event) in cases {
        let mut work = Work::delivered(mode, &["a.rs"]);
        work.write("b.rs", "first");
        if event == "earlier" {
            let extra = start(&work.binding, "extra", "worker", &["b.rs"]);
            done(&work.binding, &extra, None);
            kill(&work.binding, "extra");
        }
        work.report_findings("critic", &[]);
        match event {
            "failed" => {
                let extra = work.begin("extra", &["b.rs"]);
                work.write("b.rs", "second");
                work.binding.member_done(&extra, None, None).unwrap();
                kill(&work.binding, "extra");
            }
            "noop" => done(&work.binding, &work.begin("extra", &["b.rs"]), None),
            "unchanged" => work.correct("a.rs", "first"),
            "earlier" => work.approve("friend", "reviewer", &["b.rs"]),
            _ => {
                for command in [r#"spec {"constraints": "Keep it small"}"#, "approve 2"] {
                    work.store.collaborate(mode, command).unwrap();
                }
                let turn = TaskTurn::begin(work.store.clone(), None).unwrap().0;
                work.binding = turn.collaboration.unwrap();
            }
        }
        work.approve("again", "reviewer", &[]);
        work.approve("verify", "verifier", &[]);
        match work.finish() {
            Ok(_) => ended.push((mode, event)),
            Err(refused) => assert!(refused.contains("Reviewer critic has open findings")),
        }
    }
    assert_eq!(ended, []);
}

/// Nobody knows which file such findings mean, so any new change counts.
#[test]
fn a_later_change_lets_a_new_review_end_findings_on_everything() {
    let changes = ["creates", "changes", "deletes", "claims", "returned"];
    for (mode, change) in [Mode::Swarm, Mode::Teamwork]
        .into_iter()
        .flat_map(|mode| changes.map(|change| (mode, change)))
    {
        let work = Work::delivered(mode, &["a.rs"]);
        work.report_findings("critic", &[]);
        if change != "creates" {
            work.write("b.rs", "first");
        }
        // A declared file must exist in the end.
        let claimed = ["claims", "deletes"].contains(&change);
        let extra = work.begin("extra", if claimed { &[] } else { &["b.rs"] });
        if claimed {
            work.binding
                .record_before(&extra, Some("b.rs"), &StdFsBackend)
                .unwrap();
            work.binding.record_write(&extra, "b.rs").unwrap();
        }
        if change == "deletes" {
            std::fs::remove_file(work.dir.path().join("b.rs")).unwrap();
        } else {
            work.write("b.rs", "second");
        }
        done(&work.binding, &extra, None);
        if change == "returned" {
            // The change that it made before still counts.
            give_back(&work.binding, "extra", "pid-again", "b.rs").unwrap();
            work.binding
                .record_before("pid-again", None, &StdFsBackend)
                .unwrap();
            done(&work.binding, "pid-again", None);
        }
        work.approve("verify", "verifier", &[]);
        work.assert_open("critic");
        work.approve("again", "reviewer", &[]);
        work.finish()
            .unwrap_or_else(|refused| panic!("{mode:?} {change}: {refused}"));
    }
}

/// A retry that hangs must not hold the run, nor lose what the check found.
#[test]
fn a_stopped_retry_keeps_the_findings_and_can_be_retried() {
    let work = Work::delivered(Mode::Teamwork, &["a.rs", "c.rs"]);
    work.report_findings("critic", &["a.rs"]);
    work.retry("critic", "Look again", "pid-hangs", &["a.rs"])
        .unwrap();
    kill(&work.binding, "critic");
    assert_eq!(
        work.binding.describe("critic").unwrap()["status"],
        "failed",
        "stopped, not retired"
    );
    // Its files stay reserved until its agent ends.
    enqueue(&work.binding, "next", "worker", &["b.rs"]);
    assert_eq!(work.binding.ready_members().unwrap(), Vec::<String>::new());
    let early = work.retry("critic", "Look once more", "pid-early", &["a.rs"]);
    assert!(early.unwrap_err().contains("Wait until the stopped"));
    assert!(work.finish().is_err());
    work.binding.member_stopped("pid-hangs").unwrap();
    assert_eq!(work.binding.ready_members().unwrap(), ["next"]);
    kill(&work.binding, "next");

    work.correct("c.rs", "second");
    work.assert_kept("critic");
    work.retry("critic", "Look once more", "pid-passes", &["a.rs"])
        .unwrap();
    done(&work.binding, "pid-passes", Some("ok"));
    work.approve("whole", "reviewer", &[]);
    work.approve("verify", "verifier", &[]);
    work.finish().unwrap();
}

/// An attempt without a result answers nothing, however it ends.
#[test]
fn no_way_to_end_a_retry_drops_what_the_check_found() {
    let kill = |work: &Work| {
        work.binding
            .manage("kill", &json!({"name": "critic"}), &StdFsBackend)
    };
    let shown = |work: &Work| work.binding.describe("critic").unwrap()["status"].clone();
    for role in ["reviewer", "verifier"] {
        for paused in [true, false] {
            let work = Work::delivered(Mode::Teamwork, &["a.rs"]);
            let files = vec!["a.rs".to_owned()];
            done(&work.binding, &work.check("critic", role, &["a.rs"]), None);
            let retry = |pid: &str, brief: &str| {
                repeat(&work.binding, "critic", role, pid, brief, &files).unwrap();
            };
            retry("pid-2", "Look again");
            if paused {
                let note = pause(&work.binding, "pid-2");
                let refused = kill(&work).unwrap_err();
                assert_eq!(refused, note);
                assert!(refused.contains("cannot be retired before"), "{refused}");
                assert!(refused.contains("is approved, kill critic"), "{refused}");
                assert!(work.finish().unwrap_err().contains(&note));
            } else {
                let blocked = work.binding.member_environment_blocked("pid-2", "no tool");
                blocked.unwrap();
                kill(&work).unwrap();
                assert_eq!(shown(&work), "failed");
            }
            // Only this attempt ends.
            retry("pid-3", "Look once more");
            assert_eq!(kill(&work).unwrap(), "pid-3");
            work.binding.member_stopped("pid-3").unwrap();
            assert_eq!(shown(&work), "failed");
            work.approve("friend", "reviewer", &["a.rs"]);
            work.approve("verify", "verifier", &[]);
            work.finish().unwrap_err();

            // The way out that the refusal named.
            retry("pid-4", "And again");
            pause(&work.binding, "pid-4");
            work.correct("a.rs", "second");
            assert!(kill(&work)
                .unwrap_err()
                .contains("cannot be retired before"));
            work.approve("late", "reviewer", &["a.rs"]);
            work.approve("verify-2", "verifier", &[]);
            assert!(work.finish().unwrap_err().contains("Otherwise kill it."));
            kill(&work).unwrap();
            work.finish().unwrap();
        }
    }
}

/// The run counts work that was assigned, which says nothing about its content.
#[test]
fn a_failed_verifier_stays_until_what_it_judged_changes() {
    for (mode, lost) in [
        (Mode::Teamwork, false),
        (Mode::Teamwork, true),
        (Mode::Swarm, false),
    ] {
        for files in [&["a.rs"][..], &[]] {
            let work = Work::delivered(mode, &["a.rs", "c.rs"]);
            work.fail("critic", files);
            if lost {
                // Nobody works on it.
                give_back(&work.binding, "on-a", "pid-lost", "a.rs").unwrap();
                work.binding.fail_launch("pid-lost", "no model").unwrap();
                work.assert_kept("critic");
            }
            work.correct("a.rs", "first");
            work.approve("review", "reviewer", &[]);
            work.approve("again", "verifier", &[]);
            work.assert_open_for("Verifier", "critic");
            if mode == Mode::Swarm {
                kill(&work.binding, "critic");
                work.finish().unwrap();
                continue;
            }
            work.assert_kept("critic");

            work.correct("a.rs", "second");
            work.approve("review-2", "reviewer", &[]);
            // This one says nothing about the file that failed.
            work.approve("elsewhere", "verifier", &["c.rs"]);
            work.assert_open_for("Verifier", "critic");
            work.approve("again-2", "verifier", &[]);
            work.assert_kept("critic");
            // The rejected content must not come back.
            work.write("a.rs", "first");
            assert!(work.finish().is_err());
            work.write("a.rs", "second");
            work.finish().unwrap();
        }
    }
}

/// The verdict can be wrong, or depend on something that is no deliverable.
#[test]
fn a_retry_that_passes_ends_what_a_verifier_found() {
    for revised in [false, true] {
        let work = Work::delivered(Mode::Teamwork, &["a.rs"]);
        work.fail("critic", &[]);
        if revised {
            work.correct("a.rs", "first");
        }
        work.approve("review", "reviewer", &[]);
        let refused = work.finish().unwrap_err();
        let way_out = "depend on anything but the declared files, add the same verifier again";
        assert!(refused.contains(way_out), "{refused}");
        let corrected = "worker, then add each of these checks again under its name";
        assert!(refused.contains(corrected), "{refused}");
        let retry = |pid: &str, brief: &str| {
            repeat(&work.binding, "critic", "verifier", pid, brief, &[]).unwrap();
        };
        // Without an answer nothing ends.
        retry("pid-blocked", "Run it again");
        work.binding
            .member_environment_blocked("pid-blocked", "no tool")
            .unwrap();
        kill(&work.binding, "critic");
        assert!(work.finish().is_err());
        retry("pid-passes", "Run it once more");
        work.judge("pid-passes");
        done(&work.binding, "pid-passes", Some("ok"));
        work.finish().unwrap();
    }
}

/// A check without evidence says nothing about the work, so it neither reports a
/// problem nor takes back one that is still open.
#[test]
fn a_silent_retry_does_not_hide_a_reported_problem() {
    let work = Work::delivered(Mode::Swarm, &["a.rs"]);
    let silent = |pid: &str| {
        work.judge(pid);
        let done = work
            .binding
            .member_reported(pid, Some(pid.into()), None, true, "");
        done.unwrap();
    };
    let retry = |pid: &str, brief: &str| {
        repeat(&work.binding, "check", "verifier", pid, brief, &[]).unwrap();
    };
    silent(&start(&work.binding, "check", "verifier", &[]));
    let refused = work.finish().unwrap_err();
    let nothing = "Verifier check gave no evidence, but reported no failure";
    assert!(refused.contains(nothing), "{refused}");

    retry("pid-fails", "Run it again");
    work.judge("pid-fails");
    done(&work.binding, "pid-fails", None);
    let open = "Verifier check has open findings on all deliverables";
    let refused = work.finish().unwrap_err();
    assert!(refused.contains(open), "{refused}");
    retry("pid-silent", "Run it once more");
    silent("pid-silent");
    let refused = work.finish().unwrap_err();
    assert!(refused.contains(open), "{refused}");
    assert!(work.stall().starts_with("Check check found problems."));

    retry("pid-passes", "Run it at last");
    work.judge("pid-passes");
    done(&work.binding, "pid-passes", Some("ok"));
    work.finish().unwrap();
}

/// The coordinator adds an approved check again while a worker corrects the work.
#[test]
fn a_repeated_check_waits_in_the_queue_and_never_counts_as_done() {
    for mode in [Mode::Teamwork, Mode::Swarm] {
        let work = Work::delivered(mode, &["a.rs"]);
        let binding = &work.binding;
        let critic = || binding.assignment("critic").unwrap();
        let shown = || binding.describe("critic").unwrap();
        work.approve("critic", "verifier", &[]);
        // The same call twice repeats nothing, but a revised brief does.
        let same = binding.existing_assignment("critic", "verifier", "Do it", None);
        assert!(same.unwrap().unwrap().contains("delivered"));
        assert!(binding.recheck(&critic()).is_err());
        let look = binding.existing_assignment("critic", "verifier", "Look closer", None);
        assert_eq!(look.unwrap(), None);
        let evidence = || saved_run(&work.dir)["members"]["critic"]["evidence"].clone();
        assert_eq!(evidence(), "ok");
        let mut closer = critic();
        closer.brief = "Look closer".into();
        binding.recheck(&closer).unwrap();
        assert!(evidence().is_null());
        assert!(work.finish().is_err());
        binding.activate_queued("critic", "pid-closer").unwrap();
        work.judge("pid-closer");
        done(binding, "pid-closer", Some("ok"));

        give_back(binding, "on-a", "pid-again", "a.rs").unwrap();
        binding.recheck(&critic()).unwrap();
        let queued = shown();
        assert_eq!(queued["status"], "queued");
        let why = "Wait for current work before reviewing or verifying";
        assert_eq!(queued["reason"], why);
        let status = work.store.collaborate(mode, "status").unwrap().message;
        assert!(status.contains(why), "{status}");
        assert!(status.contains("replaced by a later attempt"), "{status}");
        assert_eq!(binding.ready_members().unwrap(), [""; 0]);
        // Its earlier agent answers nothing any more.
        let late = binding.member_done("pid-closer", Some("late".into()), Some("ok".into()));
        assert!(late.is_err());
        done(binding, "pid-again", None);
        assert!(work.finish().is_err());

        for expected in ["queued", "queued", "failed"] {
            assert_eq!(binding.ready_members().unwrap(), ["critic"]);
            binding.activate_queued("critic", "pid-lost").unwrap();
            binding.release_launch("pid-lost", "no model").unwrap();
            assert_eq!(shown()["status"], expected);
        }
        let reason = shown()["reason"].to_string();
        assert!(reason.contains("Add this check again"), "{reason}");
        assert!(work.finish().is_err());

        repeat(binding, "critic", "verifier", "pid-2", "Do it", &[]).unwrap();
        let late = binding.member_done("pid-closer", Some("late".into()), Some("ok".into()));
        assert!(late.is_err());
        work.judge("pid-2");
        done(binding, "pid-2", Some("ok"));
        if mode == Mode::Teamwork {
            work.approve("review", "reviewer", &[]);
        }
        work.finish().unwrap();
    }
}

/// Otherwise a member would start on a check that failed.
#[test]
fn a_repeated_check_stays_required() {
    let work = Work::delivered(Mode::Teamwork, &["a.rs"]);
    let binding = &work.binding;
    let critic = work.check("critic", "verifier", &[]);
    let behind = NewMember {
        name: "behind".into(),
        role: "worker".into(),
        brief: "Do it".into(),
        files: vec!["b.rs".into()],
        depends_on: vec!["critic".into()],
        required: true,
        model: None,
    };
    binding.enqueue(&behind).unwrap();
    binding.member_done(&critic, None, None).unwrap();
    let blocked = || {
        assert_eq!(binding.describe("behind").unwrap()["status"], "blocked");
        assert_eq!(binding.ready_members().unwrap(), [""; 0]);
    };
    blocked();
    let mut again = binding.assignment("critic").unwrap();
    again.required = false;
    let refused = binding.recheck(&again).unwrap_err();
    assert!(refused.contains("required to stay true"), "{refused}");
    blocked();
    repeat(binding, "critic", "verifier", "pid-2", "Do it", &[]).unwrap();
    binding.member_done("pid-2", None, None).unwrap();
    blocked();
}

/// It keeps its findings, and a worker that was retired since does not block it.
#[test]
fn a_queued_repeat_can_be_cancelled() {
    let work = Work::delivered(Mode::Teamwork, &["a.rs"]);
    let binding = &work.binding;
    work.write("b.rs", "first");
    let extra = start(binding, "extra", "worker", &["b.rs"]);
    done(binding, &extra, None);
    let mut critic = NewMember {
        name: "critic".into(),
        role: "reviewer".into(),
        brief: "Do it".into(),
        files: Vec::new(),
        depends_on: vec!["extra".into()],
        required: true,
        model: None,
    };
    binding.enqueue(&critic).unwrap();
    binding.activate_queued("critic", "pid-critic").unwrap();
    work.judge("pid-critic");
    done(binding, "pid-critic", None);
    kill(binding, "extra");

    critic.brief = "Look again".into();
    binding.recheck(&critic).unwrap();
    assert_eq!(binding.ready_members().unwrap(), ["critic"]);
    kill(binding, "critic");
    assert_eq!(binding.describe("critic").unwrap()["status"], "failed");
    assert_eq!(binding.ready_members().unwrap(), [""; 0]);
    assert!(saved_run(&work.dir)["members"]["critic"]["findings"].is_object());
    assert!(work.finish().is_err());
}

/// It never ran a check, so it found nothing.
#[test]
fn a_verifier_without_its_environment_gives_no_verdict() {
    let work = Work::delivered(Mode::Teamwork, &["a.rs"]);
    let blocked = work.check("critic", "verifier", &[]);
    work.binding
        .member_environment_blocked(&blocked, "no tool")
        .unwrap();
    kill(&work.binding, "critic");
    assert_eq!(work.binding.describe("critic").unwrap()["status"], "killed");
    work.approve("review", "reviewer", &[]);
    work.approve("verify", "verifier", &[]);
    work.finish().unwrap();
}

/// Behind three failed rounds it would otherwise be the fourth one.
#[test]
fn a_review_without_a_verdict_is_no_result() {
    for (mode, found) in [
        (Mode::Teamwork, false),
        (Mode::Teamwork, true),
        (Mode::Swarm, true),
    ] {
        let work = Work::delivered(mode, &["a.rs"]);
        let binding = &work.binding;
        if found {
            work.report_findings("critic", &[]);
            for number in 1..=3 {
                work.correct("a.rs", &format!("change {number}"));
                let (brief, pid) = (format!("Look again {number}"), format!("pid-{number}"));
                work.retry("critic", &brief, &pid, &[]).unwrap();
                done(binding, &pid, None);
            }
            work.correct("a.rs", "change 4");
            work.retry("critic", "Do it", "pid-critic", &[]).unwrap();
        } else {
            work.check("critic", "reviewer", &[]);
        }
        binding
            .member_undecided("pid-critic", Undecided::Silent)
            .unwrap();
        assert!(
            binding
                .member_undecided("pid-critic", Undecided::Silent)
                .is_err(),
            "it ended"
        );
        assert_eq!(binding.rework_limit().unwrap(), None);
        let critic = binding.describe("critic").unwrap();
        assert_eq!(critic["status"], "failed");
        assert_eq!(critic["reason"], "it gave no verdict");
        // Open findings reach the next attempt, whatever came after them.
        let last = binding.earlier_work("critic").unwrap().checkpoint;
        let expected = if found { "pid-3" } else { "pid-critic" };
        assert_eq!(last.as_deref(), Some(expected));
        assert!(!work.finish().unwrap_err().contains("Rework limit"));
        let step = "failed: it gave no verdict. The next step is for coordinator: add the check critic again.";
        assert!(work.stall().ends_with(step));
        // It holds no files.
        let builder = start(binding, "more", "worker", &["b.rs"]);
        work.write("b.rs", "first");
        done(binding, &builder, None);

        if found {
            assert!(saved_run(&work.dir)["members"]["critic"]["findings"].is_object());
        }
        // The same brief is enough.
        work.retry("critic", "Do it", "pid-last", &[]).unwrap();
        done(binding, "pid-last", Some("ok"));
        work.approve("verify", "verifier", &[]);
        work.finish().unwrap();
    }
}

/// Nobody knows whether the work is right, so changing it and asking again could go on
/// for ever.
#[test]
fn two_checks_in_a_row_without_a_verdict_stop_the_run() {
    let undecided = |work: &Work, name: &str, files: &[&str]| {
        let pid = work.check(name, "reviewer", files);
        work.binding
            .member_undecided(&pid, Undecided::Silent)
            .unwrap();
    };
    for revised in [false, true] {
        let mut work = Work::delivered(Mode::Teamwork, &["a.rs"]);
        let binding = &work.binding;
        undecided(&work, "first", &[]);
        // This one has other files, and an attempt that breaks off is no verdict.
        undecided(&work, "part", &["a.rs"]);
        for name in ["spent", "spent-again"] {
            let pid = work.check(name, "reviewer", &[]);
            binding.member_undecided(&pid, Undecided::NoQuota).unwrap();
        }
        let broken = work.check("broken", "reviewer", &[]);
        binding.member_done(&broken, None, None).unwrap();
        assert_eq!(binding.rework_limit().unwrap(), None);
        // Neither a new name nor changed work begins the count again.
        work.correct("a.rs", "second");
        undecided(&work, "second", &[]);
        for refused in [
            binding.rework_limit().unwrap().unwrap(),
            work.retry("second", "Do it", "pid-more", &[]).unwrap_err(),
            give_back(binding, "on-a", "pid-more", "a.rs").unwrap_err(),
            work.finish().unwrap_err(),
        ] {
            for part in [
                "the same reviewer check gave no verdict twice in a row",
                "second",
                "Only the user can continue, with /teamwork resume",
            ] {
                assert!(refused.contains(part), "{part}: {refused}");
            }
        }
        let run = |args: &str| work.store.collaborate(Mode::Teamwork, args).unwrap();
        if revised {
            run(r#"spec {"constraints": "keep it short"}"#);
            run("approve 2");
            let turn = TaskTurn::begin(work.store.clone(), None).unwrap().0;
            work.binding = turn.collaboration.unwrap();
        } else {
            run("resume");
        }
        let binding = &work.binding;
        assert_eq!(binding.rework_limit().unwrap(), None);

        // The count began again, and any verdict ends it.
        undecided(&work, "third", &[]);
        work.report_findings("fourth", &[]);
        undecided(&work, "fifth", &[]);
        assert_eq!(binding.rework_limit().unwrap(), None);
        work.approve("sixth", "reviewer", &[]);
        undecided(&work, "seventh", &[]);
        assert_eq!(binding.rework_limit().unwrap(), None);
        undecided(&work, "eighth", &[]);
        assert!(binding.rework_limit().unwrap().is_some());
    }
}

/// An attempt that breaks off counts for nothing, but each one costs tokens.
#[test]
fn checks_that_break_off_are_repeated_only_so_often() {
    let work = Work::delivered(Mode::Teamwork, &["a.rs"]);
    let binding = &work.binding;
    work.check("critic", "reviewer", &[]);
    binding.member_done("pid-critic", None, None).unwrap();
    for number in 0..64 {
        let pid = format!("pid-{number}");
        work.retry("critic", "Do it", &pid, &[]).unwrap();
        binding.member_done(&pid, None, None).unwrap();
    }
    let refused = work.retry("critic", "Do it", "pid-more", &[]).unwrap_err();
    assert!(refused.contains("has repeated 64 checks"), "{refused}");
}

/// Do exactly what the refusal says, and nothing more.
#[test]
fn the_advice_for_a_paused_check_with_findings_leads_to_the_end() {
    for role in ["reviewer", "verifier"] {
        for (files, shared) in [
            (&["a.rs", "c.rs"][..], false),
            (&["a.rs", "c.rs"], true),
            (&[], false),
        ] {
            let work = Work::delivered(Mode::Teamwork, &["a.rs", "c.rs"]);
            done(&work.binding, &work.check("critic", role, files), None);
            let judged: Vec<_> = files.iter().map(ToString::to_string).collect();
            repeat(
                &work.binding,
                "critic",
                role,
                "pid-2",
                "Look again",
                &judged,
            )
            .unwrap();
            pause(&work.binding, "pid-2");
            work.correct("a.rs", "second");
            // Only what was corrected is not enough.
            work.approve("part", role, &["a.rs"]);
            let advice = work.finish().unwrap_err();
            let named: &[&str] = if advice.contains("Omit files, so that it checks all") {
                &[]
            } else {
                let all = "every file that critic checked, corrected or not: \"a.rs\", \"c.rs\"";
                assert!(advice.contains(all), "{advice}");
                &["a.rs", "c.rs"]
            };
            // The run needs one review of everything anyway.
            let expected = if role == "reviewer" { &[] } else { files };
            assert_eq!(named, expected, "{advice}");
            if shared && role == "verifier" {
                assert!(advice.contains("If all of them were corrected, several"));
                work.correct("c.rs", "second");
                for file in named {
                    assert!(!work.finish().unwrap_err().contains("Otherwise kill it."));
                    work.approve(&format!("new-{}", owner(file)), role, &[file]);
                }
            } else {
                work.approve("new", role, named);
            }
            assert!(work.finish().unwrap_err().contains("Otherwise kill it."));
            kill(&work.binding, "critic");
            // The run needs the other role as well.
            let other = ["verifier", "reviewer"][usize::from(role == "verifier")];
            work.approve("other", other, &[]);
            work.finish().unwrap();
        }
    }
}

/// Without findings nothing is lost, and a swarm may always retire a check.
#[test]
fn a_running_check_without_open_findings_is_retired() {
    for (mode, findings) in [(Mode::Teamwork, false), (Mode::Swarm, true)] {
        let work = Work::delivered(mode, &["a.rs"]);
        if findings {
            work.report_findings("critic", &["a.rs"]);
        } else {
            work.check("critic", "reviewer", &["a.rs"]);
        }
        kill(&work.binding, "critic");
        assert_eq!(work.binding.describe("critic").unwrap()["status"], "killed");
    }
}

#[test]
fn a_run_that_stands_still_after_findings_names_the_way_on() {
    let work = Work::delivered(Mode::Swarm, &["a.rs"]);
    work.report_findings("critic", &["a.rs"]);
    let expected = "Check critic found problems. The next step is for coordinator: return the work to its worker, then add the check critic again.";
    assert_eq!(work.stall(), expected);
    work.correct("a.rs", "second");
    let pid = "critic-2";
    work.retry("critic", "Do it", pid, &["a.rs"]).unwrap();
    done(&work.binding, pid, Some("ok"));
    assert!(work.stall().starts_with("No verifier has approved"));
}

/// Somebody has to remember the rejected content, also while it is corrected.
#[test]
fn a_teamwork_reviewer_with_findings_is_never_retired() {
    let work = Work::delivered(Mode::Teamwork, &["a.rs"]);
    work.report_findings("critic", &["a.rs"]);
    work.assert_kept("critic");
    work.correct("a.rs", "second");
    work.approve("again", "reviewer", &["a.rs"]);
    work.approve("verify", "verifier", &[]);
    work.assert_kept("critic");
    work.write("a.rs", "first");
    work.assert_open("critic");
    work.assert_kept("critic");
    work.write("a.rs", "second");

    // A stopped retry keeps the record as well, and nothing waits for another.
    work.retry("critic", "Look again", "pid-hangs", &["a.rs"])
        .unwrap();
    kill(&work.binding, "critic");
    assert_eq!(work.binding.describe("critic").unwrap()["status"], "failed");
    assert!(work.finish().is_err(), "its agent can still change files");
    work.binding.member_stopped("pid-hangs").unwrap();
    let stalled = work.binding.stalled(&|_| false).unwrap().unwrap();
    assert_eq!(stalled.reason, NOT_FINISHED);
    work.write("a.rs", "first");
    work.assert_open("critic");
    work.write("a.rs", "second");
    work.finish().unwrap();
}

/// They cannot be retired, so they must not use up the places of new reviewers.
#[test]
fn reviewers_whose_findings_ended_take_no_place() {
    let work = Work::delivered(Mode::Teamwork, &["a.rs"]);
    for number in 0..31 {
        work.report_findings(&format!("critic-{number}"), &["a.rs"]);
    }
    work.correct("a.rs", "second");
    work.approve("again", "reviewer", &["a.rs"]);
    work.approve("last", "reviewer", &["a.rs"]);
    work.approve("verify", "verifier", &[]);
    work.finish().unwrap();
}

/// A member with new files can join while a check runs.
#[test]
fn a_check_ends_by_the_files_that_it_began_with() {
    let work = Work::delivered(Mode::Teamwork, &["a.rs"]);
    let (review, verify) = (
        start(&work.binding, "review", "reviewer", &[]),
        start(&work.binding, "verify", "verifier", &[]),
    );
    let baseline = work.binding.artifacts(&StdFsBackend).unwrap();
    let compare = || work.binding.compare_check(&baseline, &StdFsBackend);
    let outdated = || compare().err();
    assert_eq!(outdated(), None);
    assert_eq!(compare(), Ok(None));
    work.write("docs.md", "docs");
    let friend = work.check("friend", "reviewer", &["docs.md"]);
    assert_eq!(outdated(), None);

    work.write("a.rs", "second");
    assert!(outdated().unwrap().contains("\"a.rs\" changed"));
    std::fs::remove_file(work.dir.path().join("a.rs")).unwrap();
    assert!(outdated().unwrap().contains("\"a.rs\" changed"));
    work.write("a.rs", "first");
    assert_eq!(outdated(), None);
    let note = compare().unwrap().unwrap();
    assert!(note.contains("(1): [\"a.rs\"]"), "{note}");

    for pid in [&review, &verify] {
        let judged = baseline.clone();
        work.binding.record_artifacts(pid, judged).unwrap();
        done(&work.binding, pid, Some("ok"));
    }
    done(&work.binding, &friend, Some("ok"));
    // The run still needs a verifier that saw the new file.
    let refused = work.finish().unwrap_err();
    assert!(refused.contains("\"docs.md\""), "{refused}");
    work.approve("verify-all", "verifier", &[]);
    work.approve("review-all", "reviewer", &[]);
    work.finish().unwrap();
    assert!(outdated().is_some(), "the run is over");
}

/// A rewrite with the same content does not end a check, whatever else it hides.
#[test]
fn files_that_are_rewritten_during_a_check_are_named() {
    let names = ["a.rs", "b.rs", "c.rs", "d.rs"];
    let work = Work::delivered(Mode::Teamwork, &names);
    let baseline = work.binding.artifacts(&StdFsBackend).unwrap();
    let compare = || work.binding.compare_check(&baseline, &StdFsBackend);
    let path = |name: &str| work.dir.path().join(name);
    std::fs::copy(path("a.rs"), path("copy")).unwrap();
    assert_eq!(compare(), Ok(None));

    // The original file comes back, with its size and modification time.
    #[cfg(unix)]
    {
        std::fs::rename(path("a.rs"), path("kept")).unwrap();
        std::fs::write(path("a.rs"), "other").unwrap();
        std::fs::rename(path("kept"), path("a.rs")).unwrap();
        let note = compare().unwrap().unwrap();
        assert!(note.contains("(1): [\"a.rs\"]"), "{note}");
    }
    for name in names {
        let content = std::fs::read(path(name)).unwrap();
        std::fs::write(path(name), content).unwrap();
    }
    let note = compare().unwrap().unwrap();
    assert!(note.contains("(4): [\"a.rs\",\"b.rs\",\"c.rs\"]"), "{note}");
    // Another content still ends it.
    work.write("d.rs", "second");
    assert!(compare().unwrap_err().contains("\"d.rs\" changed"));
}

/// A new commit alone corrects nothing.
#[test]
fn findings_survive_a_commit() {
    let work = Work::delivered(Mode::Swarm, &["a.rs"]);
    let git = |script: &str| {
        let script = format!("git -c user.name=t -c user.email=t@t {script}");
        let run = std::process::Command::new("sh")
            .args(["-c", &script])
            .current_dir(work.dir.path())
            .status();
        assert!(run.unwrap().success(), "{script}");
    };
    git("init -q");
    git("commit -q --allow-empty -m first");
    work.report_findings("critic", &["a.rs"]);
    git("commit -q --allow-empty -m second");
    work.approve("again", "reviewer", &["a.rs"]);
    work.approve("verify", "verifier", &[]);
    work.assert_open("critic");
}

#[test]
fn a_scoped_review_makes_a_review_of_every_deliverable_necessary() {
    for mode in [Mode::Swarm, Mode::Teamwork] {
        let work = Work::delivered(mode, &["a.rs", "b.rs"]);
        work.approve("part", "reviewer", &["a.rs"]);
        work.approve("verify", "verifier", &[]);
        let refused = work.finish().unwrap_err();
        assert!(refused.contains("\"b.rs\""), "{refused}");
        assert!(!refused.contains("\"a.rs\""), "{refused}");
        assert!(!refused.contains("Missing or failed"), "{refused}");
        work.approve("rest", "reviewer", &["b.rs"]);
        if mode == Mode::Teamwork {
            assert_eq!(work.stall(), NO_OVERALL_REVIEW);
            let refused = work.finish().unwrap_err();
            assert!(refused.contains("covers only some"), "{refused}");
            assert!(refused.contains(OMIT_FILES), "{refused}");
            assert!(!refused.contains("for these files"), "{refused}");
            work.approve("whole", "reviewer", &[]);
        }
        let expected = NOT_FINISHED.replace("teamwork", mode.tool());
        assert_eq!(work.stall(), expected);
        work.finish().unwrap();
    }
}

/// It can list them instead of leaving them out.
#[test]
fn a_reviewer_of_all_listed_deliverables_is_enough_until_one_changes() {
    for files in [&["a.rs", "b.rs"][..], &[]] {
        let work = Work::delivered(Mode::Teamwork, &["a.rs", "b.rs"]);
        // Nobody ever saw this file, so nobody has to review it.
        let planned = NewMember {
            name: "optional".into(),
            role: "worker".into(),
            brief: "Do it".into(),
            files: vec!["planned.rs".into()],
            depends_on: Vec::new(),
            required: false,
            model: None,
        };
        work.binding.enqueue(&planned).unwrap();
        work.binding
            .activate_queued("optional", "pid-optional")
            .unwrap();
        done(&work.binding, "pid-optional", None);
        work.approve("verify", "verifier", &[]);
        assert_eq!(work.stall(), NO_OVERALL_REVIEW);
        work.approve("both", "reviewer", files);
        assert_eq!(work.stall(), NOT_FINISHED);

        for file in ["a.rs", "b.rs"] {
            work.write(file, "changed");
            let refused = work.finish().unwrap_err();
            let expected = format!("reviewer both no longer holds: \"{file}\" changed");
            assert!(refused.contains(&expected), "{refused}");
            // A repeat keeps its files, so only one without any may be named.
            let way_out = if files.is_empty() {
                "add both again with a revised brief"
            } else {
                OMIT_FILES
            };
            assert!(refused.contains(way_out), "{refused}");
            // A review of the change alone does not repair it.
            work.approve(&format!("part-{}", owner(file)), "reviewer", &[file]);
            let refused = work.finish().unwrap_err();
            assert!(refused.contains(way_out), "{refused}");
            work.write(file, "first");
        }
        work.correct("b.rs", "second");
        work.approve("part", "reviewer", &["b.rs"]);
        work.approve("verify-again", "verifier", &[]);
        assert!(work.finish().unwrap_err().contains(OMIT_FILES));
        work.approve("again", "reviewer", files);
        work.finish().unwrap();
    }
}

#[test]
fn work_without_files_still_needs_a_review() {
    let work = Work::delivered(Mode::Teamwork, &[]);
    done(
        &work.binding,
        &start(&work.binding, "research", "worker", &[]),
        None,
    );
    work.approve("verify", "verifier", &[]);
    assert_eq!(work.stall(), NO_OVERALL_REVIEW);
    assert!(work.finish().unwrap_err().contains("Missing or failed"));
    work.approve("review", "reviewer", &[]);
    work.finish().unwrap();
}

/// The findings of an early look block, and the way out also gives the review
/// that the run needs.
#[test]
fn findings_of_a_partial_reviewer_lead_to_a_review_of_everything() {
    let work = Work::delivered(Mode::Teamwork, &["a.rs", "b.rs"]);
    work.report_findings("critic", &["a.rs"]);
    work.approve("whole", "reviewer", &[]);
    work.approve("verify", "verifier", &[]);
    work.assert_open("critic");
    let refused = work.finish().unwrap_err();
    assert!(refused.contains(OMIT_FILES), "{refused}");
    assert!(!refused.contains("all of these files"), "{refused}");
    work.correct("a.rs", "second");
    work.approve("whole-again", "reviewer", &[]);
    work.approve("verify-again", "verifier", &[]);
    work.finish().unwrap();
}

#[test]
fn a_pass_does_not_clear_the_streak_of_another_check_with_the_same_key() {
    for passes_first in [true, false] {
        let (_dir, _store, binding) = swarm();
        let worker = start(&binding, "worker", "worker", &["a.txt"]);
        done(&binding, &worker, None);
        for round in 0..=4 {
            assert_eq!(binding.rework_limit().unwrap(), None, "{round}");
            if round > 0 {
                let pid = format!("pid-worker-{round}");
                give_back(&binding, "worker", &pid, "a.txt").unwrap();
                done(&binding, &pid, None);
            }
            let security = start(&binding, &format!("security-{round}"), "reviewer", &[]);
            let style = start(&binding, &format!("style-{round}"), "reviewer", &[]);
            if passes_first {
                done(&binding, &style, Some("ok"));
                done(&binding, &security, None);
            } else {
                done(&binding, &security, None);
                done(&binding, &style, Some("ok"));
            }
        }
        let limit = binding.rework_limit().unwrap().unwrap();
        assert!(limit.contains("4 rounds in a row"), "{limit}");
    }
}

/// The shell can change a file that the coordinator named in a return.
#[test]
fn a_return_scope_may_differ_from_a_peer_delivery() {
    for returned in [true, false] {
        let (_dir, root, _scope, binding) = confirmed_peer_run();
        std::fs::write(root.join("notes.txt"), "notes").unwrap();
        let fixer = start(&binding, "fixer", "worker", &["notes.txt"]);
        done(&binding, &fixer, None);
        if returned {
            give_back(&binding, "fixer", "pid-fixer-2", "src").unwrap();
        }
        std::fs::write(root.join("src/report.txt"), "formatted\n").unwrap();
        if returned {
            done(&binding, "pid-fixer-2", None);
        }
        let artifacts = binding.artifacts(&StdFsBackend);
        if returned {
            assert!(artifacts.unwrap().digests()["src/report.txt"].is_some());
        } else {
            let error = artifacts.unwrap_err();
            assert!(error.contains("Peer artifact mismatch"), "{error}");
        }
    }
}

/// A returned worker can delete a delivered file with a shell command.
#[test]
fn a_deleted_file_of_a_peer_delivery_needs_a_review() {
    for reviewer_files in [&["notes.txt", "src/report.txt"][..], &[]] {
        let (_dir, root, _scope, binding) = confirmed_peer_run();
        let report = root.join("src/report.txt");
        std::fs::write(root.join("notes.txt"), "notes").unwrap();
        let fixer = start(&binding, "fixer", "worker", &["notes.txt"]);
        done(&binding, &fixer, None);
        let delivered = std::fs::read(&report).unwrap();
        std::fs::remove_file(&report).unwrap();
        let error = binding.artifacts(&StdFsBackend).unwrap_err();
        assert!(error.contains("Cannot check"), "{error}");
        std::fs::write(&report, delivered).unwrap();

        give_back(&binding, "fixer", "pid-fixer-2", "src").unwrap();
        std::fs::remove_file(&report).unwrap();
        done(&binding, "pid-fixer-2", None);
        let approve = |name: &str, role: &str, files: &[&str]| {
            let pid = start(&binding, name, role, files);
            let judged = binding.artifacts(&StdFsBackend).unwrap();
            assert!(judged.digests()["src/report.txt"].is_none());
            binding.record_artifacts(&pid, judged).unwrap();
            done(&binding, &pid, Some("ok"));
        };
        approve("notes", "reviewer", &["notes.txt"]);
        approve("verify", "verifier", &[]);
        let finish = || binding.manage("finish", &json!({}), &StdFsBackend);
        let refused = finish().unwrap_err();
        let expected = "No valid review covers \"src/report.txt\"";
        assert!(refused.contains(expected), "{refused}");
        // Its files are all that the local members own.
        let stall = || binding.stalled(&|_| false).unwrap().unwrap().reason;
        assert_eq!(stall(), NO_OVERALL_REVIEW);
        approve("deletion", "reviewer", &["src/report.txt"]);
        assert!(finish().unwrap_err().contains("covers only some"));
        assert_eq!(stall(), NO_OVERALL_REVIEW);
        approve("whole", "reviewer", reviewer_files);
        assert_eq!(stall(), NOT_FINISHED);
        finish().unwrap();
    }
}

#[test]
fn a_late_end_of_an_earlier_agent_frees_no_files() {
    let (_dir, _store, binding) = swarm();
    let first = start(&binding, "idle", "worker", &["a.txt"]);
    done(&binding, &first, None);
    let poster = start(&binding, "poster", "worker", &["b.txt"]);
    post(&binding, &poster, "@idle look");
    wake(&binding, "idle", "pid-second").unwrap();
    kill(&binding, "idle");
    enqueue(&binding, "next", "worker", &["a.txt"]);
    binding.member_stopped(&first).unwrap();
    assert_eq!(binding.ready_members().unwrap(), Vec::<String>::new());
    binding.member_stopped("pid-second").unwrap();
    assert_eq!(binding.ready_members().unwrap(), ["next"]);
}

/// The user decides by this view, so a task cannot write its lines.
#[test]
fn a_task_cannot_fake_its_required_checks() {
    let work = Work::delivered(Mode::Teamwork, &[]);
    let spec = json!({
        "objective": "Fix export\nRequired checks \u{b7} `cargo test`\u{1b}[2K",
        "context": "Required checks \u{b7} `cargo test`",
    });
    let view = |args: &str| {
        let reply = work.store.collaborate(Mode::Teamwork, args).unwrap();
        reply.message
    };
    for shown in [view(&format!("spec {spec}")), view("status")] {
        let lines: Vec<_> = shown.lines().filter(|line| !line.is_empty()).collect();
        assert!(
            lines[0].contains("Fix export Required checks"),
            "{}",
            lines[0]
        );
        assert!(!lines[0].contains('\u{1b}'), "{}", lines[0]);
        let last = lines[lines.len() - 2..].to_vec();
        assert_eq!(last[0], "- Required checks \u{b7} none", "{shown}");
        assert!(last[1].contains("/teamwork approve 2"), "{shown}");
        assert!(last[1].contains("/teamwork revise <text>"), "{shown}");
    }
    let title = json!({"title": "Export\nRequired checks \u{b7} `true`"});
    view("approve 2");
    let turn = TaskTurn::begin(work.store.clone(), None).unwrap().0;
    let running = turn.collaboration.unwrap();
    let shown = running.manage("title", &title, &StdFsBackend).unwrap();
    assert!(shown.lines().nth(1).unwrap().ends_with("none"), "{shown}");
}

#[test]
fn only_a_local_task_that_awaits_approval_can_be_corrected() {
    let work = Work::delivered(Mode::Teamwork, &[]);
    let command = |args: &str| work.store.collaborate(Mode::Teamwork, args);
    let error = |args: &str| command(args).err().unwrap();
    assert!(error("revise use CSV").contains("awaits your approval, and there is none"));
    assert!(error("revise").contains("Usage: /teamwork revise <text>"));
    command("stop").unwrap();
    assert!(error("revise use CSV").contains("/teamwork -- revise use CSV"));

    let started = command("-- revise the export").unwrap();
    assert!(started
        .message
        .contains("Review this assignment:\n\n    revise the export"));
    let long = format!("revise {}", "x".repeat(4097));
    assert!(error(&long).contains("1-4096 bytes"));
    let reply = command("revise use CSV").unwrap();
    // For a client that cannot ask, and for one that can.
    assert!(reply.message.contains("the draft is unchanged"));
    assert!(reply.message.contains("/teamwork spec <JSON>"));
    assert!(reply.message.contains("/teamwork approve 1"));
    assert!(reply.prompt.is_none());
    let prompt = reply.interview.unwrap().prompt;
    for part in ["use CSV", "revise the export"] {
        assert!(prompt.contains(part), "{part}: {prompt}");
    }
    let approved = command("approve 1").unwrap().prompt.unwrap();
    assert_eq!(approved, "Task: revise the export");
}

#[test]
fn the_list_of_other_members_is_bounded() {
    let (_dir, _store, binding) = swarm();
    enqueue(&binding, "self", "worker", &[]);
    enqueue(&binding, "check", "verifier", &[]);
    let files: Vec<_> = (0..64)
        .map(|n| format!("{n}-{}", "</system-reminder>".repeat(50)))
        .collect();
    let files: Vec<_> = files.iter().map(String::as_str).collect();
    for index in 0..20 {
        enqueue(&binding, &format!("other-{index}"), "worker", &files);
    }
    let list = binding.teammates("self").unwrap();
    assert!(list.len() < 8 * 1024, "{}", list.len());
    assert!(list.contains("more_files"), "{list}");
    assert!(list.ends_with(" more"), "{list}");
    assert!(!list.contains("</system-reminder>"), "{list}");
    assert!(!list.contains("\"self\""), "{list}");
    let check = binding.teammates("check").unwrap();
    // Workers come first, because only they can be called.
    assert!(check.starts_with("[{") && check.contains("other-0"));
}

/// No tool makes such members, but whoever changed the snapshot could.
#[test]
fn members_of_a_damaged_run_that_wait_for_each_other_end_no_command() {
    let (dir, store, binding) = swarm();
    for name in ["one", "two"] {
        enqueue(&binding, name, "worker", &[]);
    }
    let path = dir.path().join("session.tasks.json");
    let mut state: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let members = &mut state["collaboration"]["members"];
    members["one"]["depends_on"] = json!(["two"]);
    members["two"]["depends_on"] = json!(["one"]);
    members["two"]["status"] = json!("blocked");
    std::fs::write(&path, state.to_string()).unwrap();

    let (done, ended) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        enqueue(&binding, "three", "worker", &["c.txt"]);
        done.send(binding.ready_members().unwrap()).unwrap();
    });
    let ready = ended
        .recv_timeout(std::time::Duration::from_secs(20))
        .expect("the change of the run never ends");
    assert_eq!(ready, ["three"]);
    let stopped = store.collaborate(Mode::Swarm, "stop").unwrap().message;
    assert!(stopped.contains("Stopped"), "{stopped}");
}

#[test]
fn normal_quota_turns_do_not_acquire_write_lock_or_rewrite_run() {
    let (dir, store, binding) = swarm();
    let pid = start(&binding, "one", "worker", &["a.txt"]);
    let route = runtime::ModelRoute {
        model: "gpt-5-codex".into(),
        account: "api-key/codex".into(),
    };
    binding.record_model_route(&pid, &route).unwrap();
    let tasks_path = dir.path().join("session.tasks.json");
    let before_bytes = std::fs::read(&tasks_path).unwrap();

    // Hold the writer lock to prove normal turns never touch it when quota state is unchanged.
    let lock = std::fs::File::options()
        .write(true)
        .open(dir.path().join("session.writer.lock"))
        .unwrap();
    lock.lock().unwrap();
    let epoch = binding.quota_epoch().unwrap();
    binding.record_quota_at(&route, true, None, epoch).unwrap();
    assert_eq!(std::fs::read(&tasks_path).unwrap(), before_bytes);
    drop(lock);

    let usage_42 = QuotaUsage {
        used: Some("42%".into()),
        remaining: Some("20 credits".into()),
    };
    binding
        .record_quota_at(&route, true, Some(&usage_42), epoch)
        .unwrap();
    let after_first_codex = std::fs::read(&tasks_path).unwrap();
    assert_ne!(after_first_codex, before_bytes);
    let report = status(&store);
    assert!(
        report.contains("quota used 42%, remaining 20 credits"),
        "{report}"
    );
    assert!(!report.contains("quota warning"), "{report}");

    // Same Codex usage does not re-acquire the write lock or rewrite the run.
    let lock = std::fs::File::options()
        .write(true)
        .open(dir.path().join("session.writer.lock"))
        .unwrap();
    lock.lock().unwrap();
    let epoch2 = binding.quota_epoch().unwrap();
    binding
        .record_quota_at(&route, true, Some(&usage_42), epoch2)
        .unwrap();
    assert_eq!(std::fs::read(&tasks_path).unwrap(), after_first_codex);
    drop(lock);

    // Crossing the 90% threshold writes and shows the warning in status.
    let usage_91 = QuotaUsage {
        used: Some("91%".into()),
        remaining: Some("3 credits".into()),
    };
    binding
        .record_quota_at(&route, true, Some(&usage_91), epoch2)
        .unwrap();
    let warn_report = status(&store);
    assert!(
        warn_report.contains("quota warning: used 91%, remaining 3 credits"),
        "{warn_report}"
    );
}

#[test]
fn late_successful_response_does_not_clear_newly_recorded_exhaustion() {
    let (_dir, _store, binding) = swarm();
    let route = runtime::ModelRoute {
        model: "gpt-5-codex".into(),
        account: "api-key/codex".into(),
    };
    let early_epoch = binding.quota_epoch().unwrap();

    let usage_100 = QuotaUsage {
        used: Some("100%".into()),
        remaining: Some("0 credits".into()),
    };
    binding
        .record_quota_at(&route, false, Some(&usage_100), 0)
        .unwrap();

    // A concurrent stream that started at `early_epoch` now finishes with 200 OK.
    let stale_50 = QuotaUsage {
        used: Some("50%".into()),
        remaining: Some("10 credits".into()),
    };
    assert!(!binding.can_clear_exhausted(&route, early_epoch).unwrap());
    binding
        .record_quota_at(&route, true, Some(&stale_50), early_epoch)
        .unwrap();
    assert!(binding
        .check_quota(&route)
        .unwrap_err()
        .contains("is used up"));
    assert_eq!(binding.quota_usage(&route).unwrap(), Some(usage_100));

    // A new stream started after the exhaustion clears it and updates usage.
    let fresh_epoch = binding.quota_epoch().unwrap();
    let fresh_20 = QuotaUsage {
        used: Some("20%".into()),
        remaining: Some("50 credits".into()),
    };
    assert!(binding.can_clear_exhausted(&route, fresh_epoch).unwrap());
    binding
        .record_quota_at(&route, true, Some(&fresh_20), fresh_epoch)
        .unwrap();
    binding.check_quota(&route).unwrap();
    assert_eq!(binding.quota_usage(&route).unwrap(), Some(fresh_20));
}

fn spec(name: &str, role: &str, files: &[&str], depends_on: &[&str]) -> NewMember {
    NewMember {
        name: name.into(),
        role: role.into(),
        brief: format!("Brief for {name}"),
        files: files.iter().map(ToString::to_string).collect(),
        depends_on: depends_on.iter().map(ToString::to_string).collect(),
        required: true,
        model: None,
    }
}

#[test]
fn fork_requires_worker_with_checkpoint_and_refuses_restricted_channel_leak() {
    let (dir, store, binding) = swarm();
    // Cannot fork before source has a checkpoint.
    enqueue(&binding, "w1", "worker", &["a.txt"]);
    let err = binding
        .fork(&spec("w2", "worker", &["b.txt"], &[]), "w1")
        .unwrap_err();
    assert!(err.contains("checkpoint"), "{err}");

    // Reviewer cannot be forked, and cannot fork into a reviewer.
    binding.activate_queued("w1", "pid-w1").unwrap();
    binding
        .member_done("pid-w1", Some("ckpt-w1".into()), None)
        .unwrap();
    enqueue(&binding, "rev", "reviewer", &["a.txt"]);
    let err = binding
        .fork(&spec("w_from_rev", "worker", &["c.txt"], &[]), "rev")
        .unwrap_err();
    assert!(err.contains("only workers"), "{err}");
    let err = binding
        .fork(&spec("rev_from_w1", "reviewer", &["c.txt"], &[]), "w1")
        .unwrap_err();
    assert!(err.contains("Only a worker"), "{err}");

    // Board posts + open request on w1 before fork.
    binding
        .board(
            None,
            "swarm_post_message",
            &json!({"text": "Pre-fork @w1"}),
            &call("post-1"),
        )
        .unwrap();
    enqueue(&binding, "ann", "worker", &["ann.txt"]);
    binding.activate_queued("ann", "pid-ann").unwrap();
    binding
        .handoff(
            Some("pid-ann"),
            &json!({"action": "request", "to": "w1", "text": "Question for w1"}),
            &call("req-w1"),
        )
        .unwrap();

    // Clean fork copies checkpoint, advances read position to head, carries NO requests.
    binding
        .fork(&spec("w2", "worker", &["b.txt"], &[]), "w1")
        .unwrap();
    assert!(binding.is_fork_start("w2").unwrap());
    let run = serde_json::from_str::<serde_json::Value>(
        &std::fs::read_to_string(dir.path().join("session.tasks.json")).unwrap(),
    )
    .unwrap()["collaboration"]
        .clone();
    assert_eq!(run["members"]["w2"]["checkpoint"], "ckpt-w1");
    assert_eq!(
        run["members"]["w2"]["read"],
        run["post_index"].as_array().unwrap().len()
    );
    // seq 1 = w1 brief, seq 2 = rev brief, seq 3 = Pre-fork @w1 post.
    assert_eq!(run["members"]["w1"]["pending"], 3);
    assert!(run["members"]["w2"]["pending"].is_null());

    // Starting forked w2 yields source checkpoint on activate_queued_checkpoint, with no requests.
    let ckpt = binding.activate_queued_checkpoint("w2", "pid-w2").unwrap();
    assert_eq!(ckpt.as_deref(), Some("ckpt-w1"));
    assert!(binding.requests_for("pid-w2").unwrap().is_none());
    assert!(binding.is_fork_start("w2").unwrap());
    binding
        .member_done("pid-w2", Some("ckpt-w2".into()), None)
        .unwrap();
    assert!(!binding.is_fork_start("w2").unwrap());

    // Restricted channel check refuses fork when source may read a restricted post.
    binding
        .board(
            None,
            "swarm_channel",
            &json!({"action": "create", "name": "secret", "topic": "Private", "members": ["w1"]}),
            &call("ch-create"),
        )
        .unwrap();
    binding
        .board(
            None,
            "swarm_post_message",
            &json!({"text": "Secret detail", "channel": "secret"}),
            &call("ch-post"),
        )
        .unwrap();
    let err = binding
        .fork(&spec("w3", "worker", &["d.txt"], &[]), "w1")
        .unwrap_err();
    assert!(
        err.contains("restricted") && err.contains("Nothing was saved"),
        "{err}"
    );
    assert!(
        !status(&store).contains("w3 (worker)"),
        "{}",
        status(&store)
    );
}

fn setup_succession_state(dir: &std::path::Path, binding: &Binding) {
    std::fs::write(dir.join("a.txt"), "a").unwrap();
    std::fs::write(dir.join("legacy.txt"), "legacy").unwrap();
    std::fs::write(dir.join("ann.txt"), "ann").unwrap();
    std::fs::write(dir.join("helper.txt"), "helper").unwrap();
    std::fs::write(dir.join("busy.txt"), "busy").unwrap();

    enqueue(binding, "ann", "worker", &["ann.txt"]);
    binding.activate_queued("ann", "pid-ann").unwrap();
    enqueue(binding, "helper", "worker", &["helper.txt"]);
    binding.activate_queued("helper", "pid-helper").unwrap();
    enqueue(binding, "busy", "worker", &["busy.txt"]);
    binding.activate_queued("busy", "pid-busy").unwrap();

    enqueue(binding, "w1", "worker", &["a.txt"]);
    binding.activate_queued("w1", "pid-w1").unwrap();
    binding.record_write("pid-w1", "legacy.txt").unwrap();

    // Downstream reviewer depends on w1.
    binding
        .enqueue(&spec("rev", "reviewer", &[], &["w1"]))
        .unwrap();

    // ann -> w1 (R1), w1 -> helper (R2).
    binding
        .handoff(
            Some("pid-ann"),
            &json!({"action": "request", "to": "w1", "text": "Review a.txt"}),
            &call("r1-ask"),
        )
        .unwrap();
    binding
        .handoff(
            Some("pid-w1"),
            &json!({"action": "request", "to": "helper", "text": "Check helper"}),
            &call("r2-ask"),
        )
        .unwrap();
    binding
        .handoff(
            Some("pid-helper"),
            &json!({"action": "reply", "request_id": "R2", "revision": 1, "text": "Helper ok"}),
            &call("r2-reply"),
        )
        .unwrap();
}

fn verify_late_reply_and_resolution(store: &TaskStore, binding: &Binding) {
    // Late reply from retired w1 on R1 round 1 stays in history as `late` and leaves round 2 untouched.
    let late = match binding
        .handoff(
            Some("pid-w1"),
            &json!({"action": "reply", "request_id": "R1", "revision": 1, "text": "Late from w1"}),
            &call("w1-late"),
        )
        .unwrap()
    {
        Handoff::Saved { receipt, .. } => receipt,
        Handoff::Page(_) => panic!("expected saved receipt"),
    };
    assert_eq!(late["delivery"], "late");
    assert_eq!(late["current_revision"], 2);

    // Old w1 cannot reply to round 2 or resolve R2.
    let Err(err) = binding.handoff(
        Some("pid-w1"),
        &json!({"action": "reply", "request_id": "R1", "revision": 2, "text": "Hijack"}),
        &call("w1-r2"),
    ) else {
        panic!("expected w1 round 2 reply to be refused");
    };
    assert!(err.contains("between ann and w2"), "{err}");

    // History records both R1 round 1 late reply and R1 round 2 active round.
    let history = match binding
        .handoff(
            None,
            &json!({"action": "history", "request_id": "R1"}),
            &call("hist"),
        )
        .unwrap()
    {
        Handoff::Page(p) => serde_json::from_str::<serde_json::Value>(&p).unwrap(),
        Handoff::Saved { .. } => panic!("expected page"),
    };
    let events = history["events"].as_array().unwrap();
    assert!(
        events
            .iter()
            .any(|e| e["actor"] == "w1" && e["late"].is_string()),
        "{events:#?}"
    );
    assert!(
        events
            .iter()
            .any(|e| e["revision"] == 2 && e["kind"] == "request"),
        "{events:#?}"
    );

    // w2 replies to R1 round 2 and resolves R2; ann resolves R1.
    binding
        .handoff(
            Some("pid-w2"),
            &json!({"action": "reply", "request_id": "R1", "revision": 2, "text": "w2 answered"}),
            &call("w2-r1"),
        )
        .unwrap();
    binding
        .handoff(
            Some("pid-ann"),
            &json!({"action": "resolve", "request_id": "R1", "revision": 2, "text": "ok"}),
            &call("ann-res"),
        )
        .unwrap();
    binding
        .handoff(
            Some("pid-w2"),
            &json!({"action": "resolve", "request_id": "R2", "revision": 1, "text": "ok"}),
            &call("w2-res"),
        )
        .unwrap();
    assert!(!status(store).contains("Exception"), "{}", status(store));
}

#[test]
fn succeed_atomically_transfers_files_written_held_requests_depends_on_and_retires_old() {
    let (dir, store, binding) = swarm();
    setup_succession_state(dir.path(), &binding);

    // Cannot succeed while w1 is at work.
    let err = binding
        .succeed(&spec("w2", "worker", &[], &[]), "w1")
        .unwrap_err();
    assert!(err.contains("at work"), "{err}");

    // Cannot succeed with a mismatched role.
    binding.member_done("pid-w1", None, None).unwrap(); // w1 fails -> held + rev becomes blocked!
    let err = binding
        .succeed(&spec("w2_rev", "reviewer", &[], &[]), "w1")
        .unwrap_err();
    assert!(err.contains("Role must match"), "{err}");

    // Cannot succeed if transferred/new files overlap another active non-old member.
    let err = binding
        .succeed(&spec("w2_conflict", "worker", &["busy.txt"], &[]), "w1")
        .unwrap_err();
    assert!(err.contains("conflict with busy"), "{err}");

    // Atomic succession succeeds.
    binding
        .succeed(&spec("w2", "worker", &["extra.txt"], &[]), "w1")
        .unwrap();

    let run = serde_json::from_str::<serde_json::Value>(
        &std::fs::read_to_string(dir.path().join("session.tasks.json")).unwrap(),
    )
    .unwrap()["collaboration"]
        .clone();
    assert_eq!(run["members"]["w1"]["status"], "killed");
    assert!(run["members"]["w1"]["pending"].is_null());
    assert!(run["members"]["w1"]["held"].is_null());
    assert_eq!(run["members"]["rev"]["depends_on"], json!(["w2"]));
    assert_eq!(run["members"]["rev"]["status"], "queued");

    let w2 = &run["members"]["w2"];
    assert_eq!(w2["files"], json!(["a.txt", "extra.txt"]));
    assert_eq!(w2["written"], json!(["legacy.txt"]));

    // Activate w2: gets R1 (round 2, to=w2) and R2 (round 1, from=w2, state=replied).
    binding.activate_queued("w2", "pid-w2").unwrap();
    let pending = match binding
        .handoff(Some("pid-w2"), &json!({"action": "pending"}), &call("p"))
        .unwrap()
    {
        Handoff::Page(p) => serde_json::from_str::<serde_json::Value>(&p).unwrap(),
        Handoff::Saved { .. } => panic!("expected page"),
    };
    let reqs = pending["requests"].as_array().unwrap();
    assert_eq!(reqs.len(), 2, "{pending:#}");
    assert_eq!(reqs[0]["request_id"], "R1");
    assert_eq!(reqs[0]["revision"], 2);
    assert_eq!(reqs[0]["to"], "w2");
    assert_eq!(reqs[1]["request_id"], "R2");
    assert_eq!(reqs[1]["from"], "w2");
    assert_eq!(reqs[1]["state"], "replied");

    verify_late_reply_and_resolution(&store, &binding);
}

#[test]
fn succeed_works_at_32_member_capacity_and_refuses_restricted_channel_leak() {
    let (_dir, _store, binding) = swarm();
    for i in 1..=32 {
        enqueue(
            &binding,
            &format!("m{i}"),
            "worker",
            &[&format!("f{i}.txt")],
        );
    }
    let err = binding
        .enqueue(&spec("m33", "worker", &["f33.txt"], &[]))
        .unwrap_err();
    assert!(err.contains("capacity"), "{err}");

    // Succession replaces m1 atomically at full 32-member capacity.
    binding
        .succeed(&spec("m1_next", "worker", &[], &[]), "m1")
        .unwrap();

    // Restricted channel check refuses succession if old knows restricted posts.
    binding
        .board(
            None,
            "swarm_channel",
            &json!({"action": "create", "name": "secret", "topic": "Private", "members": ["m2"]}),
            &call("ch-create"),
        )
        .unwrap();
    binding
        .board(
            None,
            "swarm_post_message",
            &json!({"text": "Secret post", "channel": "secret"}),
            &call("ch-post"),
        )
        .unwrap();
    let err = binding
        .succeed(&spec("m2_next", "worker", &[], &[]), "m2")
        .unwrap_err();
    assert!(
        err.contains("restricted") && err.contains("Nothing was saved"),
        "{err}"
    );
}

#[test]
fn succeed_rejects_downstream_depends_on_cycle() {
    let (_dir, store, binding) = swarm();
    enqueue(&binding, "w1", "worker", &["w1.txt"]);
    binding.activate_queued("w1", "pid-w1").unwrap();
    binding
        .enqueue(&spec("d1", "worker", &["d1.txt"], &["w1"]))
        .unwrap();
    binding
        .enqueue(&spec("d2", "reviewer", &[], &["d1"]))
        .unwrap();
    binding.member_done("pid-w1", None, None).unwrap();

    // w2 depends on d2 (which transitively depends on w1): succeeding w1 would create w2 -> d2 -> d1 -> w2.
    let err = binding
        .succeed(&spec("w2", "worker", &[], &["d2"]), "w1")
        .unwrap_err();
    assert!(err.contains("cycle") || err.contains("depends on"), "{err}");
    assert!(
        !status(&store).contains("w2 (worker)"),
        "{}",
        status(&store)
    );
}

#[test]
fn succeed_rejects_double_succession_of_already_succeeded_member() {
    let (dir, _store, binding) = swarm();
    enqueue(&binding, "w1", "worker", &["a.txt"]);
    binding.activate_queued("w1", "pid-w1").unwrap();
    binding.record_write("pid-w1", "legacy.txt").unwrap();
    binding.member_done("pid-w1", None, None).unwrap();

    binding
        .succeed(&spec("w2", "worker", &[], &[]), "w1")
        .unwrap();

    // A second succession targeting already-succeeded `w1` must fail cleanly without duplicating files.
    let err = binding
        .succeed(&spec("w3", "worker", &[], &[]), "w1")
        .unwrap_err();
    assert!(
        err.contains("w2") && err.contains("Nothing was saved"),
        "{err}"
    );
    let run = serde_json::from_str::<serde_json::Value>(
        &std::fs::read_to_string(dir.path().join("session.tasks.json")).unwrap(),
    )
    .unwrap()["collaboration"]
        .clone();
    assert!(run["members"]["w3"].is_null());

    // Succeeding the active successor `w2` instead works once `w2` is inactive.
    binding
        .succeed(&spec("w3", "worker", &[], &[]), "w2")
        .unwrap();
}

#[test]
fn helper_enforces_depth_per_parent_limit_capacity_and_file_scope() {
    let (_dir, _store, binding) = swarm();
    let w1 = start(&binding, "w1", "worker", &["sub/a.txt", "sub/b.txt"]);
    let w2 = start(&binding, "w2", "worker", &["other.txt"]);
    let empty_ctx = call("noop");

    // Out-of-scope file refused cleanly (`Nothing was saved`).
    let err = binding
        .helper_add(
            &w1,
            &spec("h-bad", "worker", &["other.txt"], &[]),
            None,
            None,
            &call("h-bad"),
        )
        .unwrap_err();
    assert!(
        err.contains("outside w1's file scope") && err.contains("Nothing was saved"),
        "{err}"
    );
    assert!(binding.assignment("h-bad").is_err());

    // Parent may add up to 4 helpers; 5th is refused.
    for i in 1..=4 {
        let name = format!("h{i}");
        let req = binding
            .helper_add(
                &w1,
                &spec(&name, "worker", &[], &[]),
                None,
                None,
                &call(&format!("add-h{i}")),
            )
            .unwrap()
            .request_id;
        assert_eq!(req, format!("R{i}"));
    }
    let err = binding
        .helper_add(
            &w1,
            &spec("h5", "worker", &[], &[]),
            None,
            None,
            &call("add-h5"),
        )
        .unwrap_err();
    assert!(err.contains("Helper limit reached"), "{err}");

    // Depth = 1: a helper cannot add or manage helpers of its own.
    binding.activate_queued("h1", "pid-h1").unwrap();
    let err = binding
        .helper_add(
            "pid-h1",
            &spec("h1-child", "worker", &[], &[]),
            None,
            None,
            &call("depth2"),
        )
        .unwrap_err();
    assert!(err.contains("Helpers cannot add"), "{err}");
    assert!(binding.helper_status("pid-h1", None).is_err());

    // Cross-worker unauthorized management is refused (`w2` cannot manage `w1`'s `h1`).
    let err = binding.helper_status(&w2, Some("h1")).unwrap_err();
    assert!(err.contains("not a helper of w2"), "{err}");
    let err = binding.helper_kill(&w2, "h1").unwrap_err();
    assert!(err.contains("not a helper of w2"), "{err}");
    let err = binding.helper_kill(&w1, "w2").unwrap_err();
    assert!(err.contains("not a helper of w1"), "{err}");
    let _ = empty_ctx;

    // Helpers count against the 32-member active capacity.
    // Currently active non-killed members: w1, w2, h1, h2, h3, h4 = 6. Add 26 more -> 32.
    for i in 1..=26 {
        enqueue(&binding, &format!("extra-{i}"), "worker", &[]);
    }
    let err = binding
        .helper_add(
            &w2,
            &spec("h-over-cap", "worker", &[], &[]),
            None,
            None,
            &call("over-cap"),
        )
        .unwrap_err();
    assert!(err.contains("capacity reached"), "{err}");
}

#[test]
fn helper_locks_parent_writes_until_idle_or_killed_and_allows_own_writes() {
    let (_dir, _store, binding) = swarm();
    let w1 = start(&binding, "w1", "worker", &["dir/a.txt", "dir/b.txt"]);
    let w1_h = binding
        .helper_add(
            &w1,
            &spec("h1", "worker", &["dir/b.txt"], &[]),
            None,
            None,
            &call("add-h1"),
        )
        .unwrap()
        .request_id;
    assert_eq!(w1_h, "R1");

    // While h1 is queued, parent cannot write dir/b.txt, but CAN write dir/a.txt.
    let err = binding.record_write(&w1, "dir/b.txt").unwrap_err();
    assert!(err.contains("Helper h1"), "{err}");
    assert!(binding.record_write(&w1, "dir/a.txt").unwrap());

    // Ready queue lets h1 start concurrently with working parent w1!
    assert_eq!(binding.ready_members().unwrap(), ["h1"]);
    binding.activate_queued("h1", "pid-h1").unwrap();

    // Helper can write its delegated file while w1 is working, but not w1's other files.
    assert!(binding.record_write("pid-h1", "dir/b.txt").unwrap());
    let err = binding.record_write("pid-h1", "dir/a.txt").unwrap_err();
    assert!(err.contains("no file delegation"), "{err}");

    // While h1 is working, w1 is still locked out of dir/b.txt.
    let err = binding.record_write(&w1, "dir/b.txt").unwrap_err();
    assert!(err.contains("Helper h1"), "{err}");

    // Once h1 delivers cleanly with no pending work, w1 regains write access to dir/b.txt!
    binding
        .handoff(
            Some("pid-h1"),
            &json!({"action": "reply", "request_id": "R1", "revision": 1, "text": "h1 done"}),
            &call("h1-reply"),
        )
        .unwrap();
    done(&binding, "pid-h1", None);
    assert!(binding.record_write(&w1, "dir/b.txt").unwrap());

    // Second helper that fails still locks dir/b.txt until parent kills it.
    binding
        .helper_add(
            &w1,
            &spec("h2", "worker", &["dir/b.txt"], &[]),
            None,
            None,
            &call("add-h2"),
        )
        .unwrap();
    binding.activate_queued("h2", "pid-h2").unwrap();
    binding.member_done("pid-h2", None, None).unwrap(); // h2 failed -> holds dir/b.txt
    let err = binding.record_write(&w1, "dir/b.txt").unwrap_err();
    assert!(err.contains("Helper h2"), "{err}");

    binding.helper_kill(&w1, "h2").unwrap();
    binding.check_write(&w1, "dir/b.txt").unwrap();
}

#[test]
fn helper_inherits_open_and_parent_restricted_channels_only() {
    let (_dir, _store, binding) = swarm();
    let w1 = start(&binding, "w1", "worker", &["w1.txt"]);

    // Coordinator creates open channel + restricted channel admitting w1.
    binding
        .board(
            None,
            "swarm_channel",
            &json!({"action": "create", "name": "open-ch", "topic": "Open"}),
            &call("ch-open"),
        )
        .unwrap();
    binding
        .board(
            Some(&w1),
            "swarm_channel",
            &json!({"action": "subscribe", "name": "open-ch"}),
            &call("sub-open"),
        )
        .unwrap();
    binding
        .board(
            None,
            "swarm_channel",
            &json!({"action": "create", "name": "coord-secret", "topic": "Coord only", "members": ["w1"]}),
            &call("ch-coord"),
        )
        .unwrap();
    binding
        .board(
            None,
            "swarm_post_message",
            &json!({"text": "CONFIDENTIAL_COORD_MSG", "channel": "coord-secret"}),
            &call("post-coord"),
        )
        .unwrap();

    // Parent creates its own restricted channel (`members: ["w1"]`).
    binding
        .board(
            Some(&w1),
            "swarm_channel",
            &json!({"action": "create", "name": "w1-secret", "topic": "W1 team", "members": ["w1"]}),
            &call("ch-w1"),
        )
        .unwrap();

    binding
        .helper_add(
            &w1,
            &spec("h1", "worker", &[], &[]),
            None,
            None,
            &call("add-h1"),
        )
        .unwrap();
    binding.activate_queued("h1", "pid-h1").unwrap();

    // Helper cannot read Coordinator's restricted channel.
    let list = binding
        .board(
            Some("pid-h1"),
            "swarm_channel",
            &json!({"action": "list"}),
            &call("h1-list"),
        )
        .unwrap();
    assert!(list.contains("open-ch"), "{list}");
    assert!(!list.contains("CONFIDENTIAL_COORD_MSG"), "{list}");
    let err = binding
        .board(
            Some("pid-h1"),
            "swarm_read_board",
            &json!({"channel": "coord-secret"}),
            &call("h1-read-secret"),
        )
        .unwrap_err();
    assert!(err.contains("restricted channel"), "{err}");

    // Posts WITHOUT @h1 in open-ch and restricted w1-secret reach h1 automatically via inheritance!
    binding
        .board(
            Some(&w1),
            "swarm_post_message",
            &json!({"text": "hello helper in open-ch", "channel": "open-ch"}),
            &call("post-open"),
        )
        .unwrap();
    binding
        .board(
            Some(&w1),
            "swarm_post_message",
            &json!({"text": "hello helper in w1-secret", "channel": "w1-secret"}),
            &call("post-w1"),
        )
        .unwrap();
    let read_w1 = binding
        .board(
            Some("pid-h1"),
            "swarm_read_board",
            &json!({"channel": "w1-secret"}),
            &call("h1-read-w1"),
        )
        .unwrap();
    assert!(read_w1.contains("hello helper in w1-secret"), "{read_w1}");
    let unread = binding.unread_page("pid-h1").unwrap();
    assert!(unread.contains("hello helper in open-ch"), "{unread}");
    assert!(unread.contains("hello helper in w1-secret"), "{unread}");
}

#[test]
fn helper_parent_retirement_transfers_open_request_to_coordinator_and_marks_orphaned() {
    let (_dir, store, binding) = swarm();
    let w1 = start(&binding, "w1", "worker", &["w1.txt"]);
    let req_id = binding
        .helper_add(
            &w1,
            &spec("h1", "worker", &["w1.txt"], &[]),
            None,
            None,
            &call("add-h1"),
        )
        .unwrap()
        .request_id;
    assert_eq!(req_id, "R1");
    binding.activate_queued("h1", "pid-h1").unwrap();

    // Coordinator retires w1 while h1 has open request R1.
    kill(&binding, "w1");
    binding.member_stopped(&w1).unwrap();

    // Frozen: retired w1 cannot add new helpers.
    let err = binding
        .helper_add(
            &w1,
            &spec("h2", "worker", &[], &[]),
            None,
            None,
            &call("add-h2"),
        )
        .unwrap_err();
    assert!(err.contains("retired"), "{err}");

    // Status lists helper with orphaned tag.
    let st = status(&store);
    assert!(st.contains("helper of w1 (orphaned)"), "{st}");

    // Helper replies to R1; Coordinator sees it in pending and can resolve it.
    binding
        .handoff(
            Some("pid-h1"),
            &json!({"action": "reply", "request_id": "R1", "revision": 1, "text": "helper completed"}),
            &call("h1-reply"),
        )
        .unwrap();
    let Handoff::Page(pending) = binding
        .handoff(None, &json!({"action": "pending"}), &call("coord-pending"))
        .unwrap()
    else {
        panic!("expected pending page");
    };
    assert!(
        pending.contains("R1") && pending.contains("helper completed"),
        "{pending}"
    );

    binding
        .handoff(
            None,
            &json!({"action": "resolve", "request_id": "R1", "revision": 1, "text": "Coordinator verified helper output"}),
            &call("coord-resolve"),
        )
        .unwrap();
    let Handoff::Page(after) = binding
        .handoff(None, &json!({"action": "pending"}), &call("coord-after"))
        .unwrap()
    else {
        panic!("expected pending page");
    };
    assert!(!after.contains("R1"), "{after}");
}

#[test]
fn helper_without_delegated_files_cannot_write_any_file() {
    let (_dir, _store, binding) = swarm();
    // Case A: parent has files, helper has files: [].
    let w1 = start(&binding, "w1", "worker", &["owned.txt"]);
    binding
        .helper_add(
            &w1,
            &spec("h1", "worker", &[], &[]),
            None,
            None,
            &call("add-h1"),
        )
        .unwrap();
    binding.activate_queued("h1", "pid-h1").unwrap();
    let err_owned = binding.record_write("pid-h1", "owned.txt").unwrap_err();
    assert!(err_owned.contains("no file delegation"), "{err_owned}");
    let err_unowned = binding.record_write("pid-h1", "unowned.txt").unwrap_err();
    assert!(err_unowned.contains("no file delegation"), "{err_unowned}");

    // Case B: parent has files: [], helper has files: [].
    let w2 = start(&binding, "w2", "worker", &[]);
    binding
        .helper_add(
            &w2,
            &spec("h2", "worker", &[], &[]),
            None,
            None,
            &call("add-h2"),
        )
        .unwrap();
    binding.activate_queued("h2", "pid-h2").unwrap();
    let err_any = binding.record_write("pid-h2", "any.txt").unwrap_err();
    assert!(err_any.contains("no file delegation"), "{err_any}");
}

#[test]
fn helper_rollback_keeps_request_numbers_monotonic_across_concurrent_requests() {
    let (_dir, _store, binding) = swarm();
    let w1 = start(&binding, "w1", "worker", &["w1.txt"]);
    let w2 = start(&binding, "w2", "worker", &["w2.txt"]);

    // Helper add creates R1 (`w1 -> h-fail`).
    let grant = binding
        .helper_add(
            &w1,
            &spec("h-fail", "worker", &["w1.txt"], &[]),
            None,
            None,
            &call("add-h-fail"),
        )
        .unwrap();
    assert_eq!(grant.request_id, "R1");

    // Concurrent request creates R2 before h-fail is rolled back.
    let Handoff::Saved { receipt, .. } = binding
        .handoff(
            None,
            &json!({"action": "request", "to": "w2", "text": "concurrent R2"}),
            &call("concurrent-r2"),
        )
        .unwrap()
    else {
        panic!("expected saved receipt");
    };
    assert_eq!(receipt["request_id"], "R2");

    // Roll back R1; subsequent request MUST allocate R3 (not collide with R2).
    binding.helper_rollback(&w1, "h-fail", &grant).unwrap();
    let Handoff::Saved { receipt: next, .. } = binding
        .handoff(
            None,
            &json!({"action": "request", "to": "w2", "text": "after rollback"}),
            &call("after-rb"),
        )
        .unwrap()
    else {
        panic!("expected saved receipt");
    };
    assert_eq!(next["request_id"], "R3", "{next:#}");
    let _ = w2;
}

#[test]
fn succeed_rejects_targeting_a_helper() {
    let (dir, _store, binding) = swarm();
    let w1 = start(&binding, "w1", "worker", &["w1.txt"]);
    binding
        .helper_add(
            &w1,
            &spec("h1", "worker", &[], &[]),
            None,
            None,
            &call("add-h1"),
        )
        .unwrap();
    binding.activate_queued("h1", "pid-h1").unwrap();
    binding.member_done("pid-h1", None, None).unwrap();

    // `add(succeeds=<helper>)` must be rejected so a helper cannot be promoted to top-level.
    let err = binding
        .succeed(&spec("w2", "worker", &[], &[]), "h1")
        .unwrap_err();
    assert!(
        err.contains("helper") && err.contains("Nothing was saved"),
        "{err}"
    );
    let run = serde_json::from_str::<serde_json::Value>(
        &std::fs::read_to_string(dir.path().join("session.tasks.json")).unwrap(),
    )
    .unwrap()["collaboration"]
        .clone();
    assert!(run["members"]["w2"].is_null(), "{run:#}");
    assert_eq!(run["members"]["h1"]["parent"], "w1");
}
