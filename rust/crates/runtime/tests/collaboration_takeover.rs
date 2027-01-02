//! The user takes control of the tools, and members stop for it without failing.
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use runtime::background_tasks::{
    BackgroundTask, BackgroundTaskKind, BackgroundTaskStatus, BackgroundTasks,
};
use runtime::collaboration::{Binding, Mode, NewMember, Pause};
use runtime::experiments::init_workspace_flags;
use runtime::fs_backend::StdFsBackend;
use runtime::session_tasks::{TaskStore, TaskTurn};
use runtime::workspace_root::WorkspaceRootScope;
use runtime::{HookAbortSignal, Session, ToolDispatchContext};
use serde_json::{json, Value};

#[path = "common/config_home.rs"]
mod config_home;

struct Place {
    dir: tempfile::TempDir,
    store: TaskStore,
    binding: Binding,
}

fn open(root: &Path, session: Session) -> TaskStore {
    let session = session
        .with_persistence_path(root.join("session.jsonl"))
        .with_workspace_root(root.to_path_buf());
    session.save_to_path(root.join("session.jsonl")).unwrap();
    session.task_store().unwrap()
}

fn bind(store: &TaskStore) -> Binding {
    let turn = TaskTurn::begin(store.clone(), None).unwrap().0;
    turn.collaboration.unwrap()
}

fn swarm() -> Place {
    place(Mode::Swarm, "split the work")
}

fn place(mode: Mode, task: &str) -> Place {
    let dir = tempfile::tempdir().unwrap();
    let flags = ["teamwork", "swarm"].map(|flag| (flag.to_owned(), true));
    config_home::use_own_config_home();
    init_workspace_flags(dir.path(), BTreeMap::from(flags));
    let store = open(dir.path(), Session::new());
    store.collaborate(mode, task).unwrap();
    let binding = bind(&store);
    Place {
        dir,
        store,
        binding,
    }
}

impl Place {
    fn write(&self, file: &str, text: &str) {
        std::fs::write(self.dir.path().join(file), text).unwrap();
    }

    fn start(&self, name: &str, role: &str, files: &[&str]) -> String {
        self.enqueue(name, role, files);
        let pid = format!("pid-{name}");
        self.binding.activate_queued(name, &pid).unwrap();
        pid
    }

    fn enqueue(&self, name: &str, role: &str, files: &[&str]) {
        let member = NewMember {
            name: name.into(),
            role: role.into(),
            brief: "Do it".into(),
            files: files.iter().map(ToString::to_string).collect(),
            depends_on: Vec::new(),
            required: true,
            model: None,
        };
        self.binding.enqueue(&member).unwrap();
    }

    fn done(&self, pid: &str, evidence: Option<&str>) {
        let evidence = evidence.map(str::to_owned);
        let done = self.binding.member_done(pid, Some(pid.into()), evidence);
        done.unwrap();
    }

    /// The agent ends, because the user took control.
    fn take(&self, pid: &str) -> String {
        let _root = WorkspaceRootScope::enter(self.dir.path());
        let pause = self.binding.take_over(pid, &StdFsBackend);
        self.binding.pause(pid, &pause).unwrap()
    }

    fn since(&self, pid: &str) -> Option<String> {
        let _root = WorkspaceRootScope::enter(self.dir.path());
        self.binding.since_take_over(pid, &StdFsBackend).unwrap()
    }

    /// What a worker that the coordinator returns learns.
    fn changed(&self, name: &str) -> String {
        let _root = WorkspaceRootScope::enter(self.dir.path());
        self.binding.changed_by_user(name, &StdFsBackend).unwrap()
    }

    fn member(&self, name: &str) -> Value {
        self.run()["members"][name].clone()
    }

    fn run(&self) -> Value {
        let text = std::fs::read_to_string(self.tasks()).unwrap();
        serde_json::from_str::<Value>(&text).unwrap()["collaboration"].clone()
    }

    fn tasks(&self) -> std::path::PathBuf {
        self.dir.path().join("session.tasks.json")
    }

    /// Record what a check judges.
    fn judge(&self, pid: &str) {
        let _root = WorkspaceRootScope::enter(self.dir.path());
        let artifacts = self.binding.artifacts(&StdFsBackend).unwrap();
        self.binding.record_artifacts(pid, artifacts).unwrap();
    }

    fn approve(&self, name: &str, role: &str) {
        let pid = self.start(name, role, &[]);
        self.judge(&pid);
        self.done(&pid, Some("ok"));
    }

    fn finish(&self) -> Result<String, String> {
        let _root = WorkspaceRootScope::enter(self.dir.path());
        self.binding.manage("finish", &json!({}), &StdFsBackend)
    }

    /// The process that ran the members ends, and another one loads the session.
    fn restart(&mut self) {
        let gone = swarm();
        self.store = gone.store;
        self.binding = gone.binding;
        let session = Session::load_from_path(self.dir.path().join("session.jsonl")).unwrap();
        self.store = open(self.dir.path(), session);
    }

    fn give_back(&self, name: &str, file: &str, pid: &str) -> Result<(), String> {
        let scope = [file.to_owned()];
        self.binding
            .prepare_return(name, "fix the title", &scope, pid)
    }

    /// The notice that the user sees between two turns.
    fn stalled(&self, tasks: &BackgroundTasks) -> Option<String> {
        let stalled = self.store.collaboration_stalled(tasks, &|_| false);
        stalled.unwrap().map(|stalled| stalled.notice())
    }

    fn ready(&self) -> Vec<String> {
        self.binding.ready_members().unwrap()
    }
}

fn task(tasks: &BackgroundTasks, id: &str) -> HookAbortSignal {
    let abort = HookAbortSignal::new();
    let task = BackgroundTask::new(id.into(), BackgroundTaskKind::Agent, id.into());
    tasks.register(task, abort.clone());
    abort
}

fn end(tasks: &BackgroundTasks, id: &str) {
    tasks.update(id, |task| task.status = BackgroundTaskStatus::Cancelled);
}

#[test]
fn only_what_the_user_interrupted_was_taken_over() {
    let tasks = BackgroundTasks::default();
    task(&tasks, "running");
    task(&tasks, "stopped");
    task(&tasks, "ended");
    tasks.stop("stopped").unwrap();
    end(&tasks, "ended");
    let epoch = tasks.begin_pause(|| ());
    // A launch that was claimed before the pause.
    assert!(task(&tasks, "late").is_aborted());
    let parent = tasks.for_agent("stopped");
    assert!(task(&parent, "orphan").is_aborted());
    for (id, taken) in [
        ("running", true),
        ("late", true),
        ("stopped", false),
        ("ended", false),
        ("orphan", false),
        ("unknown", false),
    ] {
        assert_eq!(tasks.taken_over(id), taken, "{id}");
    }
    for id in ["running", "stopped", "late", "orphan"] {
        end(&tasks, id);
    }
    tasks.resume_operations(epoch).unwrap();
    task(&tasks, "after");
    assert!(!tasks.taken_over("after"));
}

#[test]
fn the_return_runs_everything_once_and_only_for_its_own_pause() {
    let tasks = BackgroundTasks::default();
    let ran = Arc::new(AtomicUsize::new(0));
    let count = || {
        let ran = Arc::clone(&ran);
        move |_| {
            ran.fetch_add(1, Ordering::SeqCst);
        }
    };
    // Without a pause the caller has to act itself.
    assert!(!tasks.on_return(count()));
    let first = tasks.begin_pause(|| ());
    assert!(tasks.on_return(count()));
    assert!(tasks.on_return(count()));
    assert_eq!(tasks.begin_pause(|| ()), first);
    assert!(tasks.resume_operations(first + 1).is_err());
    task(&tasks, "busy");
    assert!(tasks.resume_operations(first).is_err());
    assert_eq!(ran.load(Ordering::SeqCst), 0);
    end(&tasks, "busy");
    // It runs without the lock and after admission reopened.
    let registry = tasks.clone();
    assert!(tasks.on_return(move |_| drop(registry.begin_operation().unwrap())));
    tasks.resume_operations(first).unwrap();
    assert_eq!(ran.load(Ordering::SeqCst), 2);

    let second = tasks.begin_pause(|| ());
    assert!(tasks.resume_operations(first).is_err());
    tasks.resume_operations(second).unwrap();
    assert_eq!(ran.load(Ordering::SeqCst), 2);

    // A closing session starts nothing.
    let last = tasks.begin_pause(|| ());
    assert!(tasks.on_return(count()));
    tasks.begin_shutdown();
    assert!(tasks.on_return(count()));
    assert!(tasks.resume_operations(last).is_err());
    assert_eq!(ran.load(Ordering::SeqCst), 2);
    assert_eq!(Arc::strong_count(&ran), 1);
}

/// Until everybody had the chance to start, nobody can say that work stands
/// still. After that the user has to know it, once and without a turn.
#[test]
fn the_stall_notice_waits_until_the_return_is_settled() {
    let place = swarm();
    let one = place.start("one", "worker", &["a.txt"]);
    let tasks = BackgroundTasks::default();
    let deciding = Arc::new(Mutex::new(None));
    let keep = || {
        let deciding = Arc::clone(&deciding);
        move |returning| *deciding.lock().unwrap() = Some(returning)
    };
    let epoch = tasks.begin_pause(|| ());
    place.take(&one);
    assert!(tasks.on_return(keep()));
    assert_eq!(place.stalled(&tasks), None);
    tasks.resume_operations(epoch).unwrap();
    assert!(!tasks.take_returned());
    assert_eq!(place.stalled(&tasks), None);
    // The user takes control again before anybody could start.
    let epoch = tasks.begin_pause(|| ());
    assert!(tasks.on_return(keep()));
    drop(deciding.lock().unwrap().take());
    assert!(!tasks.take_returned());
    assert_eq!(place.stalled(&tasks), None);
    tasks.resume_operations(epoch).unwrap();
    assert!(!tasks.take_returned());
    drop(deciding.lock().unwrap().take());
    assert!(tasks.take_returned());
    assert!(!tasks.take_returned());
    let notice = place.stalled(&tasks).unwrap();
    let expected = "The worker one stopped when the user took control and continues once the tools are returned, at the latest with the next turn. Use /swarm resume";
    assert!(notice.contains(expected), "{notice}");
    assert_eq!(place.stalled(&tasks), None);

    // Nobody waited for this return, but a turn may have ended before it.
    let epoch = tasks.begin_pause(|| ());
    tasks.resume_operations(epoch).unwrap();
    assert!(tasks.take_returned());
}

/// What a failed worker holds does not keep an interrupted one from its work,
/// but only one of them ever works on the file.
#[test]
fn a_continuing_worker_never_shares_a_file() {
    let place = swarm();
    let one = place.start("one", "worker", &["a.txt"]);
    place.done(&one, None);
    let two = place.start("two", "worker", &["a.txt", "b.txt"]);
    place.done(&two, None);
    // Both work, because the correction of `two` leaves out the shared file.
    place.give_back("two", "b.txt", "pid-two-2").unwrap();
    place.give_back("one", "a.txt", "pid-one-2").unwrap();
    let binding = &place.binding;
    // A failure holds everything that the worker ever had.
    binding.member_done("pid-two-2", None, None).unwrap();
    place.take("pid-one-2");
    assert_eq!(place.ready(), ["one"]);

    // The coordinator is faster.
    place.give_back("two", "a.txt", "pid-two-3").unwrap();
    assert_eq!(place.ready(), Vec::<String>::new());
    let early = binding.continue_member("one", "pid-early").unwrap_err();
    assert!(early.contains("Another active member"), "{early}");
    let shown = binding.describe("one").unwrap();
    let why = shown["reason"].as_str().unwrap();
    assert!(
        why.contains("Another active member owns this file"),
        "{why}"
    );
    let status = place.store.collaborate(Mode::Swarm, "status").unwrap();
    let line = |name: &str| {
        let mut lines = status.message.lines();
        lines.find(|line| line.contains(name)).unwrap().to_owned()
    };
    assert!(
        line("one").contains("Another active member"),
        "{}",
        status.message
    );
    binding.member_done("pid-two-3", None, None).unwrap();

    // The interrupted worker is faster.
    assert_eq!(place.ready(), ["one"]);
    binding.continue_member("one", "pid-one-3").unwrap();
    assert!(binding.record_write("pid-one-3", "a.txt").unwrap());
    let busy = place.give_back("two", "a.txt", "pid-two-4").unwrap_err();
    assert!(busy.contains("Another active member"), "{busy}");
    place.done("pid-one-3", None);
    place.give_back("two", "a.txt", "pid-two-4").unwrap();
}

#[test]
fn a_dependent_waits_for_the_interrupted_member() {
    let place = swarm();
    let one = place.start("one", "worker", &["a.txt"]);
    let next = NewMember {
        name: "next".into(),
        role: "worker".into(),
        brief: "Do it".into(),
        files: vec!["b.txt".into()],
        depends_on: vec!["one".into()],
        required: true,
        model: None,
    };
    place.binding.enqueue(&next).unwrap();
    place.take(&one);
    assert_eq!(place.ready(), ["one"]);
    let why = place.binding.describe("next").unwrap()["reason"].clone();
    assert_eq!(why, "It waits for one, which is paused.");
    place.binding.continue_member("one", "pid-one-2").unwrap();
    assert_eq!(place.ready(), Vec::<String>::new());
    place.done("pid-one-2", None);
    assert_eq!(place.ready(), ["next"]);
}

/// The user interrupts the second attempt of a check. The answer of the first
/// one stays open until an attempt approves the work.
#[test]
fn an_interrupted_check_still_owes_its_answer() {
    for role in ["reviewer", "verifier"] {
        let place = place(Mode::Teamwork, "[skip-interview] split the work");
        place.write("a.txt", "a");
        let one = place.start("one", "worker", &["a.txt"]);
        place.done(&one, None);
        let critic = place.start("critic", role, &["a.txt"]);
        place.judge(&critic);
        place.done(&critic, None);
        let binding = &place.binding;
        let repeat = |pid: &str, brief: &str| {
            let check = NewMember {
                name: "critic".into(),
                role: role.into(),
                brief: brief.into(),
                files: vec!["a.txt".into()],
                depends_on: Vec::new(),
                required: true,
                model: None,
            };
            binding.recheck(&check).unwrap();
            binding.activate_queued("critic", pid).unwrap();
        };
        repeat("pid-2", "Look again");
        place.approve("friend", "reviewer");
        place.take("pid-2");
        assert!(place.finish().unwrap_err().contains("is paused"));
        let kill = binding.manage("kill", &json!({"name": "critic"}), &StdFsBackend);
        assert!(kill.unwrap_err().contains("cannot be retired before"));

        // It starts over and is interrupted again, and then finds nothing out.
        binding.continue_member("critic", "pid-3").unwrap();
        assert!(place.finish().is_err());
        place.take("pid-3");
        binding.continue_member("critic", "pid-4").unwrap();
        place.done("pid-4", None);
        place.approve("verify", "verifier");
        assert!(place.finish().is_err(), "{role}");

        repeat("pid-5", "Once more");
        place.take("pid-5");
        binding.continue_member("critic", "pid-6").unwrap();
        place.judge("pid-6");
        place.done("pid-6", Some("ok"));
        place.finish().unwrap();
    }
}

#[test]
fn a_worker_continues_with_its_files_compared_and_its_posts_unread() {
    let place = swarm();
    for file in ["same.txt", "edited.txt", "removed.txt"] {
        place.write(file, "before");
    }
    std::fs::create_dir(place.dir.path().join("folder")).unwrap();
    let files = ["same.txt", "edited.txt", "removed.txt", "new.txt", "folder"];
    let pid = place.start("one", "worker", &files);
    place.enqueue("beside", "worker", &["same.txt"]);
    let call = ToolDispatchContext {
        tool_use_id: Some("call".into()),
        ..ToolDispatchContext::default()
    };
    let post = json!({"text": "@one look"});
    let binding = &place.binding;
    binding
        .board(None, "swarm_post_message", &post, &call)
        .unwrap();
    assert!(binding.unread_page(&pid).unwrap().contains("@one look"));
    let note = place.take(&pid);
    assert!(note.contains("the user took control"), "{note}");
    assert!(note.contains("continues by itself"), "{note}");
    assert!(!note.contains("return one"), "{note}");

    let member = place.member("one");
    assert_eq!(member["status"], "paused");
    assert_eq!(member["pause"]["cause"], "user");
    assert!(place.run().get("prior_checks").is_none());
    let refused = binding.manage("finish", &json!({}), &StdFsBackend);
    assert!(refused.is_err());
    // It comes back by itself, before anybody else gets its files.
    assert_eq!(place.ready(), ["one"]);
    assert_eq!(place.since(&pid), None);

    place.write("edited.txt", "after");
    place.write("new.txt", "after");
    std::fs::remove_file(place.dir.path().join("removed.txt")).unwrap();
    assert_eq!(binding.continue_member("one", "pid-2").unwrap(), None);
    assert!(binding.continue_member("one", "pid-3").is_err());
    let news = place.since("pid-2").unwrap();
    let changed = r#"changed meanwhile: ["edited.txt","removed.txt","new.txt"]"#;
    assert!(news.contains(changed), "{news}");
    assert!(news.contains(r#"compared: ["folder"]"#), "{news}");
    assert!(!news.contains("same.txt"), "{news}");
    assert!(binding.unread_page("pid-2").unwrap().contains("@one look"));

    let member = place.member("one");
    assert_eq!(member["generation"], 2);
    assert_eq!(
        (&member["failed_launches"], &member["lost_launches"]),
        (&json!(0), &json!(0))
    );
    place.done("pid-2", None);
    assert_eq!(place.member("one").get("pause"), None);
    assert_eq!(place.ready(), ["beside"]);
}

/// A worker that is interrupted again starts from the same saved session, which
/// shows none of the earlier changes.
#[test]
fn what_the_user_changed_is_named_until_the_worker_delivers() {
    let place = swarm();
    let files = ["user.txt", "own.txt", "later.txt", "large.txt"];
    for file in &files[..3] {
        place.write(file, "before");
    }
    let resize = |size: u64| {
        let large = std::fs::File::create(place.dir.path().join("large.txt")).unwrap();
        large.set_len(size).unwrap();
    };
    resize(65 * 1024 * 1024);
    let binding = &place.binding;
    let next = |pid: &str| {
        binding.continue_member("one", pid).unwrap();
        place.since(pid).unwrap()
    };
    let one = place.start("one", "worker", &files);
    place.take(&one);
    place.write("user.txt", "by the user");
    resize(1);
    let first = r#"changed meanwhile: ["user.txt"]"#;
    let unknown = r#"compared: ["large.txt"]"#;
    let news = next("pid-2");
    assert!(news.contains(first) && news.contains(unknown), "{news}");

    // What the worker writes between two pauses is its own.
    place.write("own.txt", "by the worker");
    place.take("pid-2");
    let news = next("pid-3");
    assert!(news.contains(first) && news.contains(unknown), "{news}");
    assert!(!news.contains("None of your files"), "{news}");

    // Also after it wrote to what the user had changed.
    place.write("user.txt", "by the worker");
    place.take("pid-3");
    place.write("later.txt", "by the user");
    let both = r#"changed meanwhile: ["user.txt","later.txt"]"#;
    let news = next("pid-4");
    assert!(news.contains(both), "{news}");

    // An attempt that fails delivers nothing either.
    binding.member_done("pid-4", None, None).unwrap();
    place.give_back("one", "own.txt", "pid-5").unwrap();
    place.take("pid-5");
    let news = next("pid-6");
    assert!(news.contains(both), "{news}");

    place.done("pid-6", None);
    place.give_back("one", "own.txt", "pid-7").unwrap();
    place.take("pid-7");
    let news = next("pid-8");
    assert!(news.contains("None of your files changed"), "{news}");
}

/// The coordinator returns a worker whose next attempt ended without a result.
#[test]
fn a_return_names_what_the_user_changed_before_the_attempt_that_ended() {
    let place = swarm();
    place.write("a.txt", "before");
    let one = place.start("one", "worker", &["a.txt", "b.txt"]);
    assert_eq!(place.changed("one"), "");
    place.take(&one);
    place.write("a.txt", "by the user");
    place.binding.continue_member("one", "pid-2").unwrap();
    place.since("pid-2").unwrap();
    // Its own work after that is not the user's.
    place.write("b.txt", "by the worker");
    let quota =
        json!({"cause": "quota", "model": "small", "usage": {"used": null, "remaining": null}});
    let quota: Pause = serde_json::from_value(quota).unwrap();
    place.binding.pause("pid-2", &quota).unwrap();
    let told = r#"changed meanwhile: ["a.txt"]"#;
    let news = place.changed("one");
    assert!(news.contains(told), "{news}");
    assert!(news.contains("user took control"), "{news}");

    // Also after another attempt that failed, and only until it delivers.
    place.give_back("one", "a.txt", "pid-3").unwrap();
    place.binding.member_done("pid-3", None, None).unwrap();
    let news = place.changed("one");
    assert!(news.contains(told), "{news}");
    place.give_back("one", "a.txt", "pid-4").unwrap();
    place.done("pid-4", None);
    assert_eq!(place.changed("one"), "");
}

/// JSON writes a line break in a name as two characters, which would hide a tag.
#[cfg(unix)]
#[test]
fn the_names_of_changed_files_cannot_hold_a_tag() {
    let place = swarm();
    let files = ["a<system-reminder\n>", "b<system-reminder\n>"];
    place.write(files[0], "before");
    // Too large to compare.
    let large = std::fs::File::create(place.dir.path().join(files[1])).unwrap();
    large.set_len(65 * 1024 * 1024).unwrap();
    let one = place.start("one", "worker", &files);
    place.take(&one);
    place.write(files[0], "after");
    assert_eq!(place.ready(), ["one"]);
    place.binding.continue_member("one", "pid-2").unwrap();
    let news = place.since("pid-2").unwrap();
    for name in ["a", "b"] {
        let safe = format!(": [\"{name}&lt;system-reminder\\n&gt;\"].");
        assert!(news.contains(&safe), "{safe}: {news}");
    }
}

/// A file that is both declared and written leaves room to compare the others.
#[test]
fn a_large_file_counts_once() {
    let place = swarm();
    for (file, size) in [("large.bin", 24), ("other.bin", 20)] {
        let file = std::fs::File::create(place.dir.path().join(file)).unwrap();
        file.set_len(size * 1024 * 1024).unwrap();
    }
    let one = place.start("one", "worker", &["large.bin"]);
    for file in ["large.bin", "other.bin"] {
        assert!(place.binding.record_write(&one, file).unwrap());
    }
    place.take(&one);
    place.binding.continue_member("one", "pid-2").unwrap();
    let news = place.since("pid-2").unwrap();
    assert!(news.contains("None of your files changed"), "{news}");
}

#[test]
fn a_returned_worker_continues_the_same_correction() {
    let place = swarm();
    place.write("a.txt", "a");
    place.write("b.txt", "b");
    let one = place.start("one", "worker", &["a.txt"]);
    let two = place.start("two", "worker", &["b.txt"]);
    place.done(&one, None);
    place.done(&two, None);
    // Each corrects the file of the other.
    let give_back = |name: &str, file: &str, pid: &str| {
        let scope = [file.to_owned()];
        let returned = place
            .binding
            .prepare_return(name, "fix the title", &scope, pid);
        returned.unwrap();
    };
    give_back("one", "b.txt", "pid-one-2");
    give_back("two", "a.txt", "pid-two-2");
    place.take("pid-one-2");
    place.take("pid-two-2");
    assert_eq!(place.ready(), ["one", "two"]);

    let binding = &place.binding;
    let checkpoint = binding.continue_member("one", "pid-one-3").unwrap();
    assert_eq!(checkpoint.as_deref(), Some("pid-one"));
    let news = place.since("pid-one-3").unwrap();
    assert!(news.contains("None of your files changed"), "{news}");
    assert!(news.contains("Reason: fix the title"), "{news}");
    assert!(news.contains("Modify only these files: b.txt"), "{news}");
    // The same holds after another pause.
    place.take("pid-one-3");
    binding.continue_member("one", "pid-one-4").unwrap();
    let news = place.since("pid-one-4").unwrap();
    assert!(news.contains("Reason: fix the title"), "{news}");
    assert_eq!(place.member("one")["return_scope"], json!(["b.txt"]));
}

#[test]
fn a_check_starts_over_after_the_work() {
    let place = swarm();
    let worker = place.start("worker", "worker", &["a.txt"]);
    place.done(&worker, None);
    let check = place.start("check", "verifier", &["a.txt"]);
    place.enqueue("later", "worker", &["b.txt"]);
    place.take(&check);
    let ready = place.ready();
    assert_eq!(ready, ["later"]);
    place.binding.activate_queued("later", "pid-later").unwrap();
    assert!(place.binding.continue_member("check", "pid-early").is_err());
    place.done("pid-later", None);
    assert_eq!(place.ready(), ["check"]);
    let checkpoint = place.binding.continue_member("check", "pid-check-2");
    assert_eq!(checkpoint.unwrap(), None);
    assert_eq!(place.since("pid-check-2"), None);
    let run = place.run();
    assert_eq!(run["members"]["check"]["revision"], run["revision"]);
    assert!(run.get("prior_checks").is_none(), "{run:#}");
}

/// A check from before the work cannot have seen it, although the worker only
/// continues after the user had control.
#[test]
fn continued_work_still_needs_a_check() {
    let place = swarm();
    place.write("a.txt", "a");
    let one = place.start("one", "worker", &["a.txt"]);
    place.done(&one, None);
    place.approve("check", "verifier");
    let two = place.start("two", "worker", &[]);
    place.take(&two);
    let continued = place.binding.continue_member("two", "pid-two-2");
    continued.unwrap();
    place.done("pid-two-2", None);
    let refused = place.finish().unwrap_err();
    let reason = "check no longer holds: work was assigned after the check";
    assert!(refused.contains(reason), "{refused}");
    place.approve("check-2", "verifier");
    place.finish().unwrap();
}

/// A worker that was only woken has the same files after a restart too.
#[test]
fn a_check_counts_after_a_wake_and_a_restart() {
    let mut place = swarm();
    place.write("a.txt", "a");
    let one = place.start("one", "worker", &["a.txt"]);
    place.done(&one, None);
    place.approve("check", "verifier");
    let call = ToolDispatchContext {
        tool_use_id: Some("call".into()),
        ..ToolDispatchContext::default()
    };
    let post = json!({"text": "@one look"});
    let posted = place
        .binding
        .board(None, "swarm_post_message", &post, &call);
    posted.unwrap();
    place.binding.reserve("one", "pid-one-2").unwrap();
    let refused = place.finish().unwrap_err();
    assert!(
        refused.contains("one (worker) is still working"),
        "{refused}"
    );
    place.binding.unread_page("pid-one-2").unwrap();
    place.done("pid-one-2", None);

    place.restart();
    place.store.collaborate(Mode::Swarm, "resume").unwrap();
    place.binding = bind(&place.store);
    let status = place.store.collaborate(Mode::Swarm, "status").unwrap();
    assert!(status.message.contains("evidence ok"), "{}", status.message);
    // So the same call twice does not repeat the check.
    let same = place.binding.assignment("check").unwrap();
    let refused = place.binding.recheck(&same).unwrap_err();
    assert_eq!(refused, "Member name already reserved");
    place.finish().unwrap();
}

#[test]
fn a_start_that_never_ran_leaves_the_member_paused() {
    let place = swarm();
    place.write("a.txt", "a");
    let one = place.start("one", "worker", &["a.txt"]);
    place.take(&one);
    let binding = &place.binding;
    for number in 0..5 {
        let pid = format!("pid-refused-{number}");
        binding.continue_member("one", &pid).unwrap();
        binding
            .postpone_launch(&pid, "the user has control")
            .unwrap();
        assert_eq!(place.member("one")["status"], "paused");
    }
    for number in 0..3 {
        assert_eq!(place.ready(), ["one"]);
        let pid = format!("pid-lost-{number}");
        binding.continue_member("one", &pid).unwrap();
        assert!(place.since(&pid).unwrap().contains("None of your files"));
        binding.release_launch(&pid, "no model").unwrap();
    }
    // Now the coordinator has to decide, and nobody else gets the files.
    assert_eq!(place.member("one")["status"], "failed");
    place.enqueue("same", "worker", &["a.txt"]);
    assert_eq!(place.ready(), Vec::<String>::new());
}

#[test]
fn the_last_generation_stays_paused_and_says_so() {
    let place = swarm();
    let mut pid = place.start("one", "worker", &["a.txt"]);
    let mut note = place.take(&pid);
    for number in 2..=64 {
        assert!(!note.contains("no attempts left"), "{number}: {note}");
        pid = format!("pid-{number}");
        place.binding.continue_member("one", &pid).unwrap();
        note = place.take(&pid);
    }
    assert!(note.contains("no attempts left"), "{note}");
    assert!(note.contains("return one"), "{note}");
    assert_eq!(place.ready(), Vec::<String>::new());
    assert!(place.binding.continue_member("one", "pid-65").is_err());
}

#[test]
fn an_unsaved_pause_continues_after_the_next_change() {
    let place = swarm();
    place.write("a.txt", "a");
    let one = place.start("one", "worker", &["a.txt"]);
    let (saved, aside) = (place.tasks(), place.dir.path().join("aside"));
    let pause = {
        let _root = WorkspaceRootScope::enter(place.dir.path());
        place.binding.take_over(&one, &StdFsBackend)
    };
    std::fs::rename(&saved, &aside).unwrap();
    std::fs::create_dir(&saved).unwrap();
    let note = place.binding.pause(&one, &pause).unwrap();
    assert!(note.contains("not saved yet"), "{note}");
    std::fs::remove_dir(&saved).unwrap();
    std::fs::rename(&aside, &saved).unwrap();
    assert_eq!(place.ready(), ["one"]);
    place.binding.continue_member("one", "pid-2").unwrap();
    let news = place.since("pid-2").unwrap();
    assert!(news.contains("None of your files"), "{news}");
}

#[test]
fn a_new_process_leaves_the_decision_to_the_coordinator() {
    let mut place = swarm();
    let one = place.start("one", "worker", &["a.txt"]);
    place.take(&one);
    place.restart();
    let store = place.store.clone();
    place.binding = bind(&store);
    assert!(place.binding.ready_members().is_err());
    let status = store.collaborate(Mode::Swarm, "status").unwrap().message;
    assert!(status.contains("active members ended"), "{status}");
    store.collaborate(Mode::Swarm, "resume").unwrap();
    let member = place.member("one");
    assert_eq!(member["status"], "failed");
    assert_eq!(member["reason"], "interrupted");
    assert_eq!(place.ready(), Vec::<String>::new());
    let scope = ["a.txt".to_owned()];
    let interrupted = place.binding.check_return("one", "go on", &scope);
    assert!(interrupted.unwrap());
}

/// Nobody compared the files before the process ended.
#[test]
fn a_return_names_what_the_user_changed_while_the_process_ended() {
    let mut place = swarm();
    for file in ["same.txt", "edited.txt", "scope.txt"] {
        place.write(file, "before");
    }
    let one = place.start("one", "worker", &["same.txt", "edited.txt"]);
    place.binding.member_done(&one, None, None).unwrap();
    place.give_back("one", "scope.txt", "pid-2").unwrap();
    place.take("pid-2");
    place.restart();
    for file in ["edited.txt", "scope.txt"] {
        place.write(file, "by the user");
    }
    place.store.collaborate(Mode::Swarm, "resume").unwrap();
    place.binding = bind(&place.store);

    let told = r#"changed meanwhile: ["edited.txt","scope.txt"]"#;
    let news = place.changed("one");
    assert!(news.contains(told), "{news}");
    assert!(!news.contains("same.txt"), "{news}");
    // The next attempt never runs, and what it wrote would be its own.
    place.give_back("one", "same.txt", "pid-3").unwrap();
    assert_eq!(place.member("one").get("pause"), None);
    place.write("same.txt", "by the worker");
    place.binding.fail_launch("pid-3", "no host").unwrap();
    let news = place.changed("one");
    assert!(news.contains(told), "{news}");
}

/// Only the approval can go on then, because resume needs an approved run.
#[test]
fn a_task_revised_after_a_pause_can_be_approved_by_a_new_process() {
    let mut place = place(Mode::Teamwork, "[skip-interview] write the page");
    let one = place.start("one", "worker", &["a.txt"]);
    place.take(&one);
    let run = |place: &Place, args: &str| place.store.collaborate(Mode::Teamwork, args);
    run(&place, r#"spec {"constraints": "keep it short"}"#).unwrap();
    place.restart();
    assert_eq!(place.member("one")["status"], "paused");
    let resume = run(&place, "resume").err().unwrap();
    assert!(resume.contains("Only an approved"), "{resume}");
    run(&place, "approve 2").unwrap();
    assert_eq!(place.run()["phase"], "Running");
    let member = place.member("one");
    assert_eq!(member["status"], "failed", "{member:#}");
    assert_eq!(member["reason"], "interrupted", "{member:#}");
    place.binding = bind(&place.store);
    assert_eq!(place.ready(), Vec::<String>::new());
    place.give_back("one", "a.txt", "pid-2").unwrap();
}

/// Their briefs were written for the earlier task, but what they found still counts.
#[test]
fn a_revised_task_does_not_continue_the_checks_that_the_user_stopped() {
    let place = place(Mode::Teamwork, "[skip-interview] write the page");
    let one = place.start("one", "worker", &["a.txt"]);
    place.done(&one, None);
    place.write("a.txt", "a");
    let again = place.start("again", "reviewer", &["a.txt"]);
    place.judge(&again);
    place.done(&again, None);
    let mut check = place.binding.assignment("again").unwrap();
    check.brief = "Look once more".into();
    place.binding.recheck(&check).unwrap();
    place
        .binding
        .activate_queued("again", "pid-again-2")
        .unwrap();
    let new = place.start("new", "verifier", &[]);
    for pid in ["pid-again-2", &new] {
        place.take(pid);
    }
    let checks = ["again", "new"];
    assert_eq!(place.ready(), checks);

    let run = |args: &str| place.store.collaborate(Mode::Teamwork, args).unwrap();
    let findings = place.member("again")["findings"].clone();
    run(r#"spec {"objective": "write another page"}"#);
    run("approve 2");
    let binding = bind(&place.store);
    assert_eq!(binding.ready_members().unwrap(), [""; 0]);
    for name in checks {
        let member = place.member(name);
        assert_eq!(member["status"], "failed", "{member:#}");
        let reason = member["reason"].as_str().unwrap();
        assert!(reason.contains("the task was revised"), "{member:#}");
        assert_eq!(member.get("pause"), None, "{member:#}");
        assert!(binding.continue_member(name, "pid-late").is_err());
        let mut check = binding.assignment(name).unwrap();
        check.brief = "Judge the other task".into();
        binding.recheck(&check).unwrap();
    }
    assert!(findings.is_object(), "{findings}");
    assert_eq!(place.member("again")["findings"], findings);
    assert_eq!(binding.ready_members().unwrap(), checks);
}

/// Nobody can resume a task that waits for its approval, and the approval lifts
/// the limit.
#[test]
fn a_task_revised_at_the_rework_limit_asks_for_no_resume() {
    let place = place(Mode::Teamwork, "[skip-interview] write the page");
    let one = place.start("one", "worker", &["a.txt"]);
    place.done(&one, None);
    for round in 1..=4 {
        let check = place.start(&format!("check-{round}"), "reviewer", &["a.txt"]);
        place.done(&check, None);
        let pid = format!("pid-again-{round}");
        place.give_back("one", "a.txt", &pid).unwrap();
        place.done(&pid, None);
    }
    let last = place.start("last", "reviewer", &["a.txt"]);
    let beside = place.start("beside", "verifier", &[]);
    place.take(&beside);
    place.done(&last, None);

    let run = |args: &str| place.store.collaborate(Mode::Teamwork, args).unwrap();
    let status = run("status").message;
    assert!(status.contains("with /teamwork resume"), "{status}");
    for refused in [
        place
            .binding
            .check_return("one", "again", &["a.txt".into()])
            .unwrap_err(),
        place.finish().unwrap_err(),
        place
            .binding
            .continue_member("beside", "pid-early")
            .unwrap_err(),
    ] {
        assert!(refused.contains("Rework limit reached"), "{refused}");
    }
    let status = run(r#"spec {"constraints": "keep it short"}"#).message;
    assert!(status.contains("beside (verifier)"), "{status}");
    assert!(!status.contains("/teamwork resume"), "{status}");
    run("approve 2");
    let status = run("status").message;
    assert!(!status.contains("Rework limit"), "{status}");
    let binding = bind(&place.store);
    assert_eq!(binding.rework_limit().unwrap(), None);
    let scope = ["a.txt".to_owned()];
    binding
        .prepare_return("one", "again", &scope, "pid-new")
        .unwrap();
}

/// The pause arrives while a member ends anyway, or right after the coordinator
/// stopped it. Neither becomes a pause that starts the member again.
#[test]
fn a_member_that_ended_before_the_pause_does_not_come_back() {
    let place = swarm();
    let pids = ["done", "killed"].map(|name| place.start(name, "worker", &[name]));
    let _root = WorkspaceRootScope::enter(place.dir.path());
    let binding = &place.binding;
    let pauses = pids
        .each_ref()
        .map(|pid| binding.take_over(pid, &StdFsBackend));
    place.done(&pids[0], None);
    let kill = json!({"name": "killed"});
    binding.manage("kill", &kill, &StdFsBackend).unwrap();
    for (pid, pause) in pids.iter().zip(&pauses) {
        binding.pause(pid, pause).unwrap_err();
    }
    // Its agent has not ended yet, so its file stays its own.
    place.enqueue("next", "worker", &["killed"]);
    assert_eq!(place.ready(), Vec::<String>::new());
    binding.member_stopped(&pids[1]).unwrap();
    assert_eq!(place.ready(), ["next"]);
    assert_eq!(place.member("done")["status"], "waiting");
    assert_eq!(place.member("killed")["status"], "killed");
}

#[test]
fn a_stop_or_a_kill_ends_a_paused_member() {
    let place = swarm();
    let one = place.start("one", "worker", &["a.txt"]);
    let two = place.start("two", "worker", &["b.txt"]);
    place.enqueue("same", "worker", &["a.txt"]);
    place.take(&one);
    let kill = place
        .binding
        .manage("kill", &json!({"name": "one"}), &StdFsBackend);
    kill.unwrap();
    assert!(place.binding.continue_member("one", "pid-late").is_err());
    assert_eq!(place.ready(), ["same"]);
    place.take(&two);
    place.store.collaborate(Mode::Swarm, "stop").unwrap();
    assert!(place.binding.ready_members().is_err());
    assert!(place.binding.continue_member("two", "pid-late").is_err());
    assert_eq!(place.member("two")["status"], "stopped");
}
