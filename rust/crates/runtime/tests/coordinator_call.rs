//! Calls of the coordinator between the run that keeps them and the session that
//! gives them a turn.
use runtime::background_tasks::{
    BackgroundTask, BackgroundTaskKind, BackgroundTaskStatus, BackgroundTasks,
};
use runtime::collaboration::{Binding, Called, Handoff, Mode, NewMember, ResultWaits};
use runtime::experiments::init_workspace_flags;
use runtime::fs_backend::StdFsBackend;
use runtime::session_tasks::{TaskStore, TaskTurn};
use runtime::turn_input::Brings;
use runtime::{HookAbortSignal, Session, ToolDispatchContext};
use serde_json::{json, Value};
use std::collections::BTreeMap;

#[path = "common/config_home.rs"]
mod config_home;

const NOW: &str = "The coordinator gets it in its current turn, or in the next one. That starts by itself, unless the user paused the inputs.";

/// A swarm whose workers have the names of their agents.
struct Place {
    dir: tempfile::TempDir,
    store: TaskStore,
    binding: Binding,
    tasks: BackgroundTasks,
    session: String,
}

fn bind(store: &TaskStore) -> (Binding, String) {
    let (turn, reminder) = TaskTurn::begin(store.clone(), None).unwrap();
    (turn.collaboration.unwrap(), reminder.unwrap())
}

impl Place {
    /// In a host that starts turns by itself.
    fn new(workers: &[&str]) -> Self {
        let place = Self::without_turns(workers);
        place.tasks.set_sink(|_| {});
        place
    }

    fn without_turns(workers: &[&str]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        config_home::use_own_config_home();
        init_workspace_flags(dir.path(), BTreeMap::from([("swarm".to_owned(), true)]));
        let path = dir.path().join("session.jsonl");
        let session = Session::new()
            .with_persistence_path(&path)
            .with_workspace_root(dir.path().to_path_buf());
        session.save_to_path(&path).unwrap();
        let store = session.task_store().unwrap();
        store.collaborate(Mode::Swarm, "split the work").unwrap();
        let binding = bind(&store).0;
        let place = Self {
            dir,
            store,
            binding,
            tasks: BackgroundTasks::default(),
            session: session.session_id.clone(),
        };
        for name in workers {
            place.start(name, "worker", &format!("{name}.rs"));
        }
        place
    }

    fn start(&self, name: &str, role: &str, file: &str) {
        let member = NewMember {
            name: name.into(),
            role: role.into(),
            brief: "Do it".into(),
            files: vec![file.into()],
            depends_on: Vec::new(),
            required: true,
            model: None,
        };
        self.binding.enqueue(&member).unwrap();
        self.binding.activate_queued(name, name).unwrap();
    }

    fn done(&self, pid: &str) {
        let done = self.binding.member_done(pid, Some(pid.into()), None);
        done.unwrap();
    }

    fn context(&self, id: &str) -> ToolDispatchContext {
        ToolDispatchContext {
            tool_use_id: Some(id.into()),
            background_tasks: Some(self.tasks.clone()),
            ..ToolDispatchContext::default()
        }
    }

    /// Post `text` as an agent, or as the coordinator without a name. The text
    /// also tells this call from others.
    fn post(&self, pid: &str, text: &str) -> Value {
        let pid = (!pid.is_empty()).then_some(pid);
        let input = json!({ "text": text });
        let context = self.context(text);
        let receipt = self
            .binding
            .board(pid, "swarm_post_message", &input, &context);
        serde_json::from_str(&receipt.unwrap()).unwrap()
    }

    /// Use a request, and call the coordinator like the tool does it.
    fn handoff(&self, pid: &str, input: &Value) -> Option<&'static str> {
        let pid = (!pid.is_empty()).then_some(pid);
        let context = self.context(&input.to_string());
        match self.binding.handoff(pid, input, &context).unwrap() {
            Handoff::Saved { event, .. } => {
                let tasks = Some(&self.tasks);
                pid.and_then(|_| self.binding.call_for_request(event, tasks))
            }
            Handoff::Page(page) => panic!("{page}"),
        }
    }

    /// Whether the coordinator hears of the end of `pid`.
    fn reports(&self, pid: &str) -> bool {
        let waits = self.tasks.result_waits();
        !self.binding.merge_result(pid, waits, Some(&self.tasks))
    }

    fn take(&self) -> Called {
        assert!(self.tasks.has_call());
        self.tasks.take_call().unwrap()
    }

    fn status(&self) -> String {
        self.store
            .collaborate(Mode::Swarm, "status")
            .unwrap()
            .message
    }

    fn stalled(&self) -> Option<String> {
        let stalled = self.store.collaboration_stalled(&self.tasks, &|_| false);
        stalled.unwrap().map(|stalled| stalled.notice())
    }
}

fn ask(to: &str) -> Value {
    json!({"action": "request", "to": to, "text": "Which one?"})
}

fn answer(request: &str) -> Value {
    json!({"action": "reply", "request_id": request, "revision": 1, "text": "The first"})
}

#[test]
fn calls_before_a_turn_become_one_input_and_a_replay_none() {
    let place = Place::new(&["one", "two"]);
    let receipt = place.post("one", "@coordinator which one?");
    assert_eq!(
        receipt,
        json!({"seq": 1, "wakes": [{"name": "coordinator", "status": "queued", "reason": NOW}]})
    );
    place.post("two", "No call");
    place.post("two", "@all use tabs");
    let called = place.take();
    assert_eq!(called.posts, [1, 3]);
    assert_eq!(called.requests, Vec::<String>::new());
    assert!(called.starts_turn);
    assert_eq!(
        called.display,
        "Call for the coordinator: #1 from @one, #3 from @two"
    );
    assert_eq!(
        called.prompt,
        "Board posts that call you: #1 from @one, #3 from @two. Read the board with swarm_read_board. Then decide. If you have already dealt with this, end your turn."
    );

    // Neither the same call again nor an own post is a call.
    assert_eq!(
        place.post("one", "@coordinator which one?"),
        json!({"seq": 1})
    );
    place.post("", "@coordinator @all a note");
    assert!(!place.tasks.has_call());
    assert!(place
        .status()
        .contains("\ncoordinator read #0 · unread calls #1, #3"));
}

/// The coordinator waits first, and the calls come later.
#[test]
fn a_waiting_coordinator_is_called_by_its_name_and_by_all() {
    let place = Place::new(&["one", "two"]);
    let board = |tool: &str, input: &Value| {
        let answer = place.binding.board(None, tool, input, &place.context(tool));
        answer.map(|text| serde_json::from_str::<Value>(&text).unwrap())
    };
    // Nobody can skip what it has not read.
    let refused = board("swarm_wait", &json!({"since": 1})).unwrap_err();
    assert!(refused.contains("read up to #0"), "{refused}");
    let parked = json!({"parked": true, "since": 0});
    assert_eq!(board("swarm_wait", &json!({})).unwrap(), parked);
    place.post("one", "Half of it works.");
    assert!(!place.tasks.has_call());
    for (seq, text) in [(2, "@coordinator which one?"), (3, "@all use tabs")] {
        place.post("two", text);
        let called = place.take();
        assert_eq!(called.posts.last(), Some(&seq));
        assert!(called.starts_turn);
        place.tasks.taken(&Brings::Calls(called.id));
        assert!(!place.tasks.has_call());
    }
    let page = board("swarm_read_board", &json!({})).unwrap();
    assert_eq!(page["messages"].as_array().unwrap().len(), 3);
}

/// While the coordinator waits for any post, one without a mention is a call like
/// others.
#[test]
fn any_post_calls_a_coordinator_that_waits_for_it() {
    let place = Place::new(&["one", "two"]);
    let wait = |input: Value| {
        let context = place.context("wait");
        let page = place.binding.board(None, "swarm_wait", &input, &context);
        assert_eq!(page.unwrap(), r#"{"parked":true,"since":0}"#);
    };
    wait(json!({"mentions_only": false}));
    place.post("", "a note of its own");
    assert!(!place.tasks.has_call());
    let receipt = place.post("one", "It works.");
    assert_eq!(receipt["wakes"][0]["reason"], NOW);
    assert_eq!(place.take().posts, [2]);
    assert_eq!(place.post("one", "It works."), json!({"seq": 2}));
    assert!(!place.tasks.has_call());
    assert!(place.status().contains("read #0 · unread calls #2"));
    // Its sender ends, which is no other news.
    place.done("one");
    assert!(!place.reports("one"));
}

/// One call can then bring a post that calls it and one that does not.
#[test]
fn a_call_names_the_posts_that_call_apart_from_the_others() {
    let place = Place::new(&["one", "two"]);
    let any = json!({"mentions_only": false});
    let parked = place
        .binding
        .board(None, "swarm_wait", &any, &place.context("wait"));
    assert_eq!(parked.unwrap(), r#"{"parked":true,"since":0}"#);
    place.post("one", "It works.");
    place.post("two", "@coordinator which one?");
    let called = place.take();
    assert_eq!(called.posts, [1, 2]);
    assert_eq!(
        called.display,
        "Call for the coordinator: #1 from @one, #2 from @two"
    );
    assert_eq!(
        called.prompt,
        "Board posts that call you: #2 from @two. New board posts: #1 from @one. Read the board with swarm_read_board. Then decide. If you have already dealt with this, end your turn."
    );
}

#[test]
fn a_request_calls_the_coordinator_until_it_is_settled() {
    let place = Place::new(&["one", "two"]);
    assert_eq!(place.handoff("one", &ask("coordinator")), Some(NOW));
    let called = place.take();
    assert_eq!(called.requests, ["R1"]);
    assert_eq!(
        called.prompt,
        "Requests that wait for you: R1. Read them with handoff(action=pending). Then decide. If you have already dealt with this, end your turn."
    );
    // This one goes from member to member.
    assert_eq!(place.handoff("one", &ask("two")), None);

    // The answer comes before the turn for the question.
    assert_eq!(place.handoff("two", &ask("coordinator")), Some(NOW));
    place.handoff("", &answer("R3"));
    assert!(place.tasks.has_call());
    assert_eq!(place.tasks.take_call(), None);

    // An answer to the coordinator calls it too.
    place.handoff("", &ask("two"));
    assert_eq!(place.handoff("two", &answer("R4")), Some(NOW));
    assert_eq!(place.take().requests, ["R4"]);
}

/// The result of a caller needs a turn of its own only if no other result
/// follows.
#[test]
fn a_call_brings_the_result_of_its_sender_along() {
    let place = Place::new(&["one", "two", "three"]);
    place.post("one", "@coordinator [done] It works.");
    place.done("one");
    assert!(place.reports("two"), "it called nobody");
    assert!(!place.reports("one"));
    place.done("two");
    place.post("three", "@coordinator [done] It works too.");
    place.done("three");
    assert!(place.reports("three"), "nobody is at work any more");

    // The present turn gets the call, and the results follow it at once.
    place.tasks.set_turn_running(true);
    assert!(!place.reports("three"));
    place.binding.call_for_results(Some(&place.tasks));
    let called = place.take();
    assert_eq!(called.posts, [1, 2]);
    let results = "Results that you have not read: one (pid one), three (pid three). Read";
    assert!(called.prompt.contains(results), "{}", called.prompt);

    // This turn has the call already.
    let place = Place::new(&["one"]);
    place.tasks.set_turn_running(true);
    place.post("one", "@coordinator [done] It works.");
    let called = place.take();
    place.tasks.taken(&Brings::Calls(called.id));
    place.done("one");
    assert!(place.reports("one"));

    // A failure is news.
    let place = Place::new(&["one", "two"]);
    place.post("one", "@coordinator nearly done");
    place.binding.member_done("one", None, None).unwrap();
    assert!(place.reports("one"));

    // So is a request that the end of the caller leaves to the coordinator.
    let place = Place::new(&["one", "two", "three"]);
    place.handoff("two", &ask("one"));
    let kill = json!({"name": "two"});
    let killed = place.binding.manage("kill", &kill, &StdFsBackend);
    killed.unwrap();
    place.binding.requests_for("one").unwrap();
    place.post("one", "@coordinator [done] It works.");
    place.done("one");
    // It is reminded first, and that needs nobody else.
    assert!(!place.reports("one"));
    place.binding.reserve("one", "one-2").unwrap();
    place.binding.requests_for("one-2").unwrap();
    place.done("one-2");
    assert!(place.status().contains("responsible: coordinator"));
    assert!(place.reports("one-2"));

    // A host that starts no turn for the call has nothing to merge.
    let place = Place::without_turns(&["one", "two"]);
    place.post("one", "@coordinator [done] It works.");
    place.done("one");
    assert!(place.reports("one"));
}

/// A result belongs to a call only until the coordinator has dealt with that call.
#[test]
fn a_result_after_a_settled_call_is_another_matter() {
    let place = Place::new(&["one", "two", "three"]);
    place.handoff("one", &ask("coordinator"));
    let called = place.take();
    place.tasks.taken(&Brings::Calls(called.id.clone()));
    place.handoff("two", &ask("coordinator"));
    place.handoff("", &answer("R1"));
    place.done("one");
    place.done("two");
    assert!(place.reports("one"), "its request has an answer");
    assert!(!place.reports("two"), "its request still waits");

    // A turn had this post, but the coordinator has not read it.
    let place = Place::new(&["one", "two", "three"]);
    place.post("one", "@all use tabs");
    let called = place.take();
    place.tasks.taken(&Brings::Calls(called.id.clone()));
    place.done("one");
    assert!(!place.reports("one"));
    place.done("two");
    assert!(place.reports("two"));
    let (_, reminder) = bind(&place.store);
    let unread =
        "you have not read their results: one (pid one). Read each one with pid_output(pid).";
    assert!(reminder.contains(unread), "{reminder}");
}

/// A mention starts a member again before the coordinator has read its result.
#[test]
fn every_unread_result_of_a_member_is_named() {
    let place = Place::new(&["one", "two"]);
    let again = |pid| {
        place.post("two", &format!("@one now {pid}"));
        let started = place.binding.reserve("one", pid);
        started.unwrap();
    };
    place.post("one", "@coordinator [done] It works.");
    place.done("one");
    assert!(!place.reports("one"));
    again("one-2");
    place.post("one-2", "@coordinator [done] It works again.");
    place.done("one-2");
    assert!(!place.reports("one-2"));
    // No turn comes for this one, and it starts again before anybody read it.
    again("one-3");
    let kept = place.binding.with_result(Some(ResultWaits::InRun));
    kept.member_done("one-3", Some("one-3".into()), None)
        .unwrap();
    again("one-4");
    let named = |text: &str| {
        let (_, reminder) = bind(&place.store);
        assert!(reminder.contains(text), "{reminder}");
    };
    named("results: one (pid one), one (pid one-2), one (pid one-3). Read");
    place.binding.result_read("one-2").unwrap();
    named("results: one (pid one), one (pid one-3). Read");
}

/// The coordinator reads the last result by itself, so no turn follows for it.
#[test]
fn unread_results_call_once_after_the_last_result() {
    let place = Place::new(&["one", "two"]);
    place.post("one", "@coordinator [done] It works.");
    place.done("one");
    assert!(!place.reports("one"));
    let called = place.take();
    place.tasks.taken(&Brings::Calls(called.id.clone()));
    let tasks = Some(&place.tasks);
    place.binding.call_for_results(tasks);
    assert!(!place.tasks.has_call(), "the result of two follows");
    place.done("two");
    assert!(place.reports("two"));
    place.binding.call_for_results(tasks);
    assert_eq!(place.stalled(), None);
    let called = place.take();
    assert_eq!(
        called.display,
        "Call for the coordinator: result of one (pid one)"
    );
    place.binding.call_for_results(tasks);
    assert!(!place.tasks.has_call());

    // It has read this one before a turn could tell of it.
    let place = Place::new(&["one", "two"]);
    place.post("one", "@coordinator [done] It works.");
    place.done("one");
    assert!(!place.reports("one"));
    place.done("two");
    let _ = place.take();
    place.binding.call_for_results(Some(&place.tasks));
    place.binding.result_read("one").unwrap();
    assert_eq!(place.tasks.take_call(), None);
}

/// A result is saved before it is written, for example because its summary takes
/// long. The coordinator is told once, when it can read all of them.
#[test]
fn unread_results_call_once_all_of_them_are_written() {
    let place = Place::new(&["one", "two"]);
    for pid in ["one", "two"] {
        let task = BackgroundTask::new(pid.into(), BackgroundTaskKind::Agent, pid.into());
        place.tasks.register(task, HookAbortSignal::new());
        place.post(pid, "@coordinator [done] It works.");
    }
    place.tasks.set_turn_running(true);
    place.done("one");
    assert!(!place.reports("one"));
    place.done("two");
    assert!(!place.reports("two"));
    let written = |pid: &str| {
        let done = |task: &mut BackgroundTask| task.status = BackgroundTaskStatus::Completed;
        place.tasks.update(pid, done);
        place.binding.call_for_results(Some(&place.tasks));
    };
    assert_eq!(place.take().posts, [1, 2]);
    written("two");
    assert!(!place.tasks.has_call(), "one still writes");
    written("one");
    let display = "Call for the coordinator: result of one (pid one), result of two (pid two)";
    assert_eq!(place.take().display, display);
    assert!(!place.tasks.has_call());
}

/// Reviewers and verifiers end like workers.
#[test]
fn a_check_can_call_with_its_final_post() {
    let place = Place::new(&["one"]);
    place.done("one");
    place.start("check", "reviewer", "one.rs");
    place.start("beside", "verifier", "one.rs");
    place.post("check", "@coordinator [done] No findings.");
    place.done("check");
    assert!(!place.reports("check"));
}

#[test]
fn a_stopped_or_limited_run_calls_nobody() {
    let place = Place::new(&["one"]);
    place.post("one", "@coordinator which one?");
    place.store.collaborate(Mode::Swarm, "stop").unwrap();
    assert_eq!(place.tasks.take_call(), None);
    assert!(!place.tasks.has_call());

    let place = Place::new(&["one"]);
    place.done("one");
    for round in 0..4 {
        let check = format!("check-{round}");
        place.start(&check, "reviewer", "one.rs");
        place.done(&check);
        let pid = format!("one-{round}");
        let scope = ["one.rs".to_owned()];
        let returned = place.binding.prepare_return("one", "again", &scope, &pid);
        returned.unwrap();
        place.done(&pid);
    }
    place.start("last", "reviewer", "one.rs");
    place.start("beside", "verifier", "one.rs");
    place.post("beside", "@coordinator which one?");
    place.done("last");
    assert!(place.status().contains("Rework limit reached"));
    assert_eq!(place.tasks.take_call(), None);
    let receipt = place.post("beside", "@coordinator and now?");
    assert_eq!(
        receipt["wakes"][0]["reason"],
        "The rework limit stopped the run. The coordinator sees it in its next turn."
    );
    assert!(!place.tasks.has_call());
}

#[test]
fn a_call_waits_while_the_user_has_control() {
    let place = Place::new(&["one"]);
    let epoch = place.tasks.begin_pause(|| ());
    let receipt = place.post("one", "@coordinator which one?");
    assert_eq!(
        receipt["wakes"][0]["reason"],
        "The user controls the tools. The coordinator gets it after they are returned."
    );
    assert!(!place.tasks.has_call());
    place.tasks.resume_operations(epoch).unwrap();
    assert_eq!(place.take().posts, [1]);
}

/// Either the coordinator gets a turn, or the user learns that nobody works.
#[test]
fn a_call_on_its_way_withholds_the_stall_notice() {
    let place = Place::new(&["one"]);
    place.post("one", "@coordinator which one?");
    place.done("one");
    assert_eq!(place.stalled(), None);
    let called = place.take();
    assert_eq!(place.stalled(), None);
    place.tasks.taken(&Brings::Calls("something else".into()));
    assert_eq!(place.stalled(), None);
    place.tasks.taken(&Brings::Calls(called.id.clone()));
    assert!(place.stalled().is_some());
}

/// Two inputs can look the same to a person.
#[test]
fn every_input_for_calls_is_on_its_way_by_itself() {
    let place = Place::new(&["one"]);
    place.handoff("one", &ask("coordinator"));
    let first = place.take();
    place.handoff("", &answer("R1"));
    let again = json!({"action": "request", "request_id": "R1", "revision": 1, "text": "And now?"});
    place.handoff("one", &again);
    let second = place.take();
    assert_eq!(first.display, second.display);
    place.done("one");
    place.tasks.taken(&Brings::Calls(first.id.clone()));
    assert_eq!(place.stalled(), None);
    place.tasks.taken(&Brings::Calls(second.id.clone()));
    assert!(place.stalled().is_some());
}

#[test]
fn a_call_stays_until_the_run_can_be_read() {
    let place = Place::new(&["one"]);
    place.post("one", "@coordinator which one?");
    let path = place.dir.path().join("session.tasks.json");
    let saved = std::fs::read(&path).unwrap();
    std::fs::write(&path, "damaged").unwrap();
    assert_eq!(place.tasks.take_call(), None);
    std::fs::write(&path, saved).unwrap();
    assert_eq!(place.take().posts, [1]);
}

/// The call would keep the session open for writing.
#[test]
fn a_closing_session_drops_its_calls() {
    let place = Place::new(&["one"]);
    place.post("one", "@coordinator which one?");
    place.tasks.begin_shutdown();
    assert!(!place.tasks.has_call());
    place.post("one", "@coordinator and now?");
    assert!(!place.tasks.has_call());
}

/// An agent can end long after the user went on elsewhere.
#[test]
fn an_input_never_reaches_a_later_session() {
    let place = Place::new(&["one", "two", "three"]);
    let tasks = &place.tasks;
    place.post("three", "@coordinator which one?");
    let call = Brings::Calls(place.take().id);
    let result = |pid: &str| Brings::Result(pid.to_owned());
    tasks.result_queued(&place.binding, "one");
    for brings in [&call, &result("one")] {
        assert!(!tasks.has_left(brings));
    }
    tasks.enter_session("second");
    tasks.result_queued(&place.binding, "two");
    let all = [call, result("one"), result("two")];
    assert!(all.iter().all(|brings| tasks.has_left(brings)));
    tasks.enter_session("third");
    assert!(all.iter().all(|brings| tasks.has_left(brings)));
    // The run names the results as unread then, but not the calls.
    tasks.enter_session(&place.session);
    assert_eq!(
        all.each_ref().map(|brings| tasks.has_left(brings)),
        [false, true, true]
    );
    tasks.enter_session("fourth");
    assert!(all.iter().all(|brings| tasks.has_left(brings)));
    tasks.enter_session(&place.session);
    tasks.taken(&all[0]);
    tasks.enter_session("fifth");
    assert!(!tasks.has_left(&all[0]));
}

/// The run names what waited as unread, so its input must not come as well.
#[test]
fn a_session_that_is_loaded_again_gets_each_result_once() {
    let place = Place::new(&["one", "two"]);
    let tasks = &place.tasks;
    let has_left = |pid: &str| tasks.has_left(&Brings::Result(pid.to_owned()));
    tasks.result_queued(&place.binding, "one");
    tasks.enter_session(&place.session);
    assert!(has_left("one"));
    // The coordinator can read it by itself before its input comes.
    tasks.taken(&Brings::Result("one".into()));
    assert!(has_left("one"));
    // An agent that ends from now on is another one.
    tasks.result_queued(&place.binding, "two");
    assert!(!has_left("two"));
}

/// The result is saved for a client without a queue, which begins to use one then.
#[test]
fn a_result_that_waits_in_the_run_is_not_noted_twice() {
    let place = Place::without_turns(&["one", "two"]);
    place.post("one", "@coordinator which one?");
    let waits = place.tasks.result_waits();
    let kept = place.binding.with_result(waits);
    kept.member_done("one", Some("one".into()), None).unwrap();
    place.tasks.set_sink(|_| {});
    assert!(!place.binding.merge_result("one", waits, Some(&place.tasks)));
    let (_, reminder) = bind(&place.store);
    let unread = "you have not read their results: one (pid one). Read";
    assert!(reminder.contains(unread), "{reminder}");
}

#[test]
fn a_host_that_starts_no_turn_says_so_and_keeps_the_results() {
    let place = Place::without_turns(&["one", "two"]);
    let receipt = place.post("one", "@coordinator which one?");
    assert_eq!(
        receipt["wakes"][0]["reason"],
        "This client starts no coordinator turn for it. The coordinator sees it in its next turn."
    );
    assert!(!place.take().starts_turn);
    // Nothing is on its way, so the user learns that nobody works.
    let waits = place.tasks.result_waits();
    assert_eq!(waits, Some(ResultWaits::InRun));
    let kept = place.binding.with_result(waits);
    kept.member_done("one", Some("one".into()), None).unwrap();
    place.done("two");
    assert!(place.stalled().is_some());
    // Both hints are saved.
    let path = place.dir.path().join("session.jsonl");
    let session = Session::load_from_path(&path).unwrap();
    let session = session.with_workspace_root(place.dir.path().to_path_buf());
    let session = session.with_persistence_path(&path);
    drop((place.store, place.binding, kept));
    let store = session.task_store().unwrap();
    store.collaborate(Mode::Swarm, "resume").unwrap();
    let unread =
        "you have not read their results: one (pid one). Read each one with pid_output(pid).";
    let (binding, reminder) = bind(&store);
    assert!(reminder.contains(unread), "{reminder}");
    assert!(
        reminder.contains("coordinator read #0 · unread calls #1"),
        "{reminder}"
    );
    binding.result_read("one").unwrap();
    let (_, reminder) = bind(&store);
    assert!(
        !reminder.contains("you have not read their results"),
        "{reminder}"
    );
}
