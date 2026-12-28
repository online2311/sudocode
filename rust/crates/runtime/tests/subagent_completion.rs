//! Completion delivery and filesystem persistence contract.
use runtime::subagent_completion::{CompletionJournal, Completions};
use runtime::{Session, SubagentIdentity, SubagentLifecycle, SubagentPhase};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

fn lifecycle(phase: SubagentPhase) -> SubagentLifecycle {
    SubagentLifecycle {
        tool_call_id: "spawn-1".into(),
        assistant_message_id: None,
        phase,
        seq: 0,
        agent: SubagentIdentity {
            agent_id: "agent-1".into(),
            name: "worker".into(),
            description: "test".into(),
            subagent_type: None,
            model: None,
            color: None,
            background: false,
        },
        status: (phase == SubagentPhase::Finished).then(|| "completed".into()),
        started_at: None,
        completed_at: None,
        raw_output: None,
        completion_notification: (phase == SubagentPhase::Finished)
            .then(|| "<task-notification>done</task-notification>".into()),
        outside_turn: false,
    }
}

/// A headless session goes on for as long as a result is due.
#[test]
fn a_request_that_starts_two_members_waits_for_both() {
    let of = |phase, call: &str, pid: &str| {
        let mut event = lifecycle(phase);
        event.tool_call_id = call.into();
        event.agent.agent_id = pid.into();
        event
    };
    let mut completions = Completions::default();
    completions.begin();
    let members = [("ask", "agent-1"), ("ask:second", "agent-2")];
    for (call, pid) in members {
        completions.lifecycle(&of(SubagentPhase::Started, call, pid));
    }
    let receipt = r#"{"request_id":"R1","status":"running","wakes":[
        {"name":"first","pid":"agent-1","status":"running"},
        {"name":"second","pid":"agent-2","status":"running"}]}"#;
    completions.tool_result(None, "ask", "handoff", receipt);
    completions.close();
    for (call, pid) in members {
        assert!(completions.due(Some(pid)), "{pid}");
        assert!(completions.drain().is_empty(), "{pid}");
        completions.lifecycle(&of(SubagentPhase::Finished, call, pid));
        let ready = completions.drain();
        assert_eq!(ready.len(), 1, "{pid}");
        assert_eq!(ready[0].agent.agent_id, pid);
    }
    assert!(!completions.due(Some("agent-2")));
}

#[test]
fn handoff_terminal_and_closed_are_all_required_in_every_order() {
    for order in [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ] {
        for status in ["running", "backgrounded", "completed"] {
            let store = Store::new();
            let journal = store.open(true);
            journal.begin("run:1", None).unwrap();
            journal
                .register(lifecycle(SubagentPhase::Started), "child.json".into())
                .unwrap();
            for (step, event) in order.iter().enumerate() {
                match event {
                    0 => journal
                        .lifecycle(&lifecycle(SubagentPhase::Finished))
                        .unwrap(),
                    1 => journal
                        .tool_result(
                            None,
                            "spawn-1",
                            "agent_spawn",
                            &format!("{{\"status\":\"{status}\"}}"),
                        )
                        .unwrap(),
                    _ => {
                        journal.commit("run:1").unwrap();
                    }
                }
                if step < 2 {
                    assert!(journal.pending().is_empty(), "{order:?}, {status}");
                }
            }
            let expected = usize::from(status != "completed");
            assert_eq!(journal.pending().len(), expected);
            drop(journal);
            assert_eq!(store.open(false).pending().len(), expected);
        }
    }
}

#[test]
fn explicit_collection_before_publication_suppresses_even_before_finished_event() {
    for terminal_first in [true, false] {
        for output in [
            r#"{"status":"completed","agentId":"agent-1"}"#,
            "<task-notification>done</task-notification>",
        ] {
            let store = Store::new();
            let journal = store.open(true);
            Store::seed_source(&journal);
            if terminal_first {
                journal
                    .lifecycle(&lifecycle(SubagentPhase::Finished))
                    .unwrap();
            }
            journal
                .tool_result(None, "read-1", "pid_output", output)
                .unwrap();
            if !terminal_first {
                journal
                    .lifecycle(&lifecycle(SubagentPhase::Finished))
                    .unwrap();
            }
            journal.commit("run:1").unwrap();
            assert_eq!(
                journal.pending(),
                [] as [runtime::subagent_completion::Completion; 0]
            );
            drop(journal);
            assert_eq!(
                store.open(false).pending(),
                [] as [runtime::subagent_completion::Completion; 0]
            );
        }
    }
}

#[test]
fn unrelated_tool_output_cannot_consume_completion() {
    let store = Store::new();
    let journal = store.open(true);
    Store::seed_source(&journal);
    journal
        .tool_result(
            None,
            "read-1",
            "read_file",
            r#"{"status":"completed","agentId":"agent-1"}"#,
        )
        .unwrap();
    journal
        .lifecycle(&lifecycle(SubagentPhase::Finished))
        .unwrap();
    journal.commit("run:1").unwrap();
    let before = journal.pending();
    assert_eq!(before.len(), 1);
    drop(journal);
    assert_eq!(store.open(false).pending(), before);
}

struct Store {
    dir: PathBuf,
    session: Session,
}
impl Store {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "scode-completion-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let session = Session::new().with_persistence_path(dir.join("session.jsonl"));
        session
            .save_to_path(session.persistence_path().unwrap())
            .unwrap();
        Self { dir, session }
    }
    fn open(&self, create: bool) -> Arc<CompletionJournal> {
        CompletionJournal::open(&self.session, &self.dir, create).unwrap()
    }
    fn seed_source(journal: &CompletionJournal) {
        journal.begin("run:1", None).unwrap();
        journal
            .register(lifecycle(SubagentPhase::Started), "child.json".into())
            .unwrap();
        journal
            .tool_result(None, "spawn-1", "agent_spawn", r#"{"status":"running"}"#)
            .unwrap();
    }
}
impl Drop for Store {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn frozen_delivery_replays_identically_until_ack_is_committed() {
    let store = Store::new();
    let journal = store.open(true);
    Store::seed_source(&journal);
    journal
        .lifecycle(&lifecycle(SubagentPhase::Finished))
        .unwrap();
    assert_eq!(
        journal.pending(),
        [] as [runtime::subagent_completion::Completion; 0]
    );
    journal.commit("run:1").unwrap();
    let payload = journal.pending();
    assert_eq!(payload.len(), 1);
    drop(journal); // crash before receiving/storing the controller ACK
    let journal = store.open(false);
    assert_eq!(journal.pending(), payload);
    journal
        .tool_result(
            None,
            "read-1",
            "pid_output",
            r#"{"status":"completed","agentId":"agent-1"}"#,
        )
        .unwrap();
    assert_eq!(journal.pending(), payload); // publication is the cutoff
    journal
        .acknowledge(&payload[0].completion_id, "stored")
        .unwrap();
    drop(journal);
    let journal = store.open(false);
    assert_eq!(
        journal.pending(),
        [] as [runtime::subagent_completion::Completion; 0]
    );
    assert_eq!(journal.status().settled, 1);
}

#[test]
fn late_earlier_spawn_cannot_overtake_unacknowledged_completion() {
    let store = Store::new();
    let journal = store.open(true);
    Store::seed_source(&journal);
    let mut second = lifecycle(SubagentPhase::Started);
    second.tool_call_id = "spawn-2".into();
    second.agent.agent_id = "agent-2".into();
    journal
        .register(second.clone(), "child-2.json".into())
        .unwrap();
    journal
        .tool_result(None, "spawn-2", "agent_spawn", r#"{"status":"running"}"#)
        .unwrap();
    journal.commit("run:1").unwrap();
    second.phase = SubagentPhase::Finished;
    second.status = Some("completed".into());
    second.completion_notification = Some("second child finished first".into());
    journal.lifecycle(&second).unwrap();
    let first_delivery = journal.pending()[0].clone();
    assert_eq!(first_delivery.agent_id, "agent-2");
    journal
        .lifecycle(&lifecycle(SubagentPhase::Finished))
        .unwrap();
    assert_eq!(journal.pending()[0], first_delivery);
    drop(journal);
    let journal = store.open(false);
    assert_eq!(journal.pending()[0], first_delivery);
    journal
        .acknowledge(&first_delivery.completion_id, "stored")
        .unwrap();
    assert_eq!(journal.pending().len(), 1);
    assert_eq!(journal.pending()[0].agent_id, "agent-1");
}

/// A client receives the results of one turn one after the other.
#[test]
fn a_published_result_is_due_until_it_is_acknowledged() {
    for settle in ["acknowledge", "quarantine"] {
        let store = Store::new();
        let journal = store.open(true);
        Store::seed_source(&journal);
        let mut second = lifecycle(SubagentPhase::Started);
        second.tool_call_id = "spawn-2".into();
        second.agent.agent_id = "agent-2".into();
        journal
            .register(second.clone(), "child-2.json".into())
            .unwrap();
        journal
            .tool_result(None, "spawn-2", "agent_spawn", r#"{"status":"running"}"#)
            .unwrap();
        assert!(!journal.due(None, true), "both still work");
        second.phase = SubagentPhase::Finished;
        second.status = Some("completed".into());
        second.completion_notification = Some("second".into());
        journal
            .lifecycle(&lifecycle(SubagentPhase::Finished))
            .unwrap();
        journal.lifecycle(&second).unwrap();
        journal.commit("run:1").unwrap();
        let results = journal.pending();
        assert_eq!(results.len(), 2);

        // The client prompts with the first one.
        journal
            .acknowledge(&results[0].completion_id, "stored")
            .unwrap();
        journal.begin("run:2", None).unwrap();
        assert!(journal.due(None, true), "the second is on its way");
        assert!(!journal.due(None, false), "nobody receives it");
        journal.commit("run:2").unwrap();
        let last = &results[1].completion_id;
        if settle == "acknowledge" {
            journal.acknowledge(last, "stored").unwrap();
        } else {
            journal.quarantine(last, "invalid_ack").unwrap();
        }
        journal.begin("run:3", None).unwrap();
        assert!(!journal.due(None, true), "{settle}");
    }
}

/// The terminal manifest could not be written, so no result will follow by itself.
#[test]
fn an_agent_without_a_saved_result_is_not_due_but_stays_recoverable() {
    let store = Store::new();
    let journal = store.open(true);
    Store::seed_source(&journal);
    assert!(journal.due(Some("agent-1"), true));
    let mut lost = lifecycle(SubagentPhase::Finished);
    lost.completion_notification = None;
    journal.lifecycle(&lost).unwrap();
    assert!(!journal.due(Some("agent-1"), true));
    journal.commit("run:1").unwrap();
    assert!(!journal.due(Some("agent-1"), true));
    let status = journal
        .reconcile(|_, _| Ok(Some(lifecycle(SubagentPhase::Finished))))
        .unwrap();
    assert_eq!(status.pending, 1);
    assert!(journal.due(None, true));
}

/// Without a journal nothing recovers it, so no turn follows either.
#[test]
fn an_agent_without_a_saved_result_is_not_due_without_a_journal() {
    for saved in [true, false] {
        let mut completions = runtime::subagent_completion::Completions::default();
        completions.begin();
        let mut started = lifecycle(SubagentPhase::Started);
        started.outside_turn = true;
        completions.lifecycle(&started);
        assert!(completions.due(Some("agent-1")));
        let mut finished = lifecycle(SubagentPhase::Finished);
        if !saved {
            finished.completion_notification = None;
        }
        completions.lifecycle(&finished);
        assert_eq!(completions.due(None), saved);
        assert_eq!(completions.due(Some("agent-1")), saved);
        completions.close();
        assert_eq!(completions.drain().len(), 1);
    }
}

#[test]
fn terminal_manifest_recovers_a_lost_finished_event_without_an_engine() {
    let store = Store::new();
    let journal = store.open(true);
    Store::seed_source(&journal);
    let context = journal.commit("run:1").unwrap();
    drop(journal);
    let journal = store.open(false);
    let status = journal
        .reconcile(|path, source| {
            assert_eq!(path, "child.json");
            assert_eq!(source.agent.agent_id, "agent-1");
            Ok(Some(lifecycle(SubagentPhase::Finished)))
        })
        .unwrap();
    assert_eq!(status.pending, 1);
    assert_eq!(journal.context().unwrap(), Some(context));
}

#[test]
fn crash_before_parent_commit_is_blocked_even_with_terminal_manifest() {
    let store = Store::new();
    let journal = store.open(true);
    Store::seed_source(&journal);
    drop(journal);
    let journal = store.open(false);
    let status = journal
        .reconcile(|_, _| panic!("unconfirmed parent must not publish child result"))
        .unwrap();
    assert_eq!(status.blocked, vec!["source_context_unconfirmed"]);
    assert_eq!(status.pending, 0);
    assert_eq!(journal.context().unwrap(), None);
    journal.begin("human:2", None).unwrap();
    journal.commit("human:2").unwrap();
    assert_eq!(
        journal.pending(),
        [] as [runtime::subagent_completion::Completion; 0]
    );
}

#[test]
fn missing_terminal_is_unknown_and_does_not_restart_work() {
    let store = Store::new();
    let journal = store.open(true);
    Store::seed_source(&journal);
    journal.commit("run:1").unwrap();
    let status = journal.reconcile(|_, _| Ok(None)).unwrap();
    assert_eq!(status.blocked, vec!["execution_unconfirmed"]);
    assert_eq!(
        journal.pending(),
        [] as [runtime::subagent_completion::Completion; 0]
    );
    journal
        .lifecycle(&lifecycle(SubagentPhase::Finished))
        .unwrap();
    assert_eq!(journal.pending().len(), 1); // new actual evidence may unblock
}

#[test]
fn expected_context_is_checked_before_next_input_and_survives_reopen() {
    let store = Store::new();
    let journal = store.open(true);
    journal.begin("run:1", None).unwrap();
    let context = journal.commit("run:1").unwrap();
    drop(journal);
    let journal = store.open(false);
    let mut wrong = context.clone();
    wrong.revision += 1;
    assert!(journal.begin("run:2", Some(&wrong)).is_err());
    assert_eq!(journal.context().unwrap(), Some(context.clone()));
    journal.begin("run:2", Some(&context)).unwrap();
    let next = journal.commit("run:2").unwrap();
    assert_eq!(next.revision, context.revision + 1);
    assert_eq!(next.last_trace_id, "run:2");
    assert!(journal.begin("run:3", Some(&context)).is_err());
}

#[test]
fn transcript_change_and_wrong_journal_identity_are_rejected() {
    let store = Store::new();
    assert!(CompletionJournal::open(&store.session, &store.dir, false).is_err());
    let journal = store.open(true);
    journal.begin("run:1", None).unwrap();
    let context = journal.commit("run:1").unwrap();
    assert!(CompletionJournal::open(&store.session, &store.dir.join("different"), false).is_err());
    let path = store.session.persistence_path().unwrap();
    let bytes = std::fs::read_to_string(path).unwrap();
    let mut records: Vec<serde_json::Value> = bytes
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    for record in &mut records {
        if record["type"] == "history_checkpoint" {
            record["meta"]["model"] = "externally-changed".into();
        } else if record["type"] == "session_meta" {
            record["model"] = "externally-changed".into();
        }
    }
    let changed = records
        .iter()
        .map(|record| serde_json::to_string(record).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    assert_ne!(changed.trim(), bytes.trim());
    std::fs::write(path, changed + "\n").unwrap();
    assert!(journal.context().is_err());
    assert!(journal.begin("run:2", Some(&context)).is_err());
}

#[test]
fn failed_ack_write_does_not_remove_pending_delivery() {
    let store = Store::new();
    let journal = store.open(true);
    Store::seed_source(&journal);
    journal
        .lifecycle(&lifecycle(SubagentPhase::Finished))
        .unwrap();
    journal.commit("run:1").unwrap();
    let before = journal.pending();
    let path = store
        .session
        .persistence_path()
        .unwrap()
        .with_extension("completions.json");
    let backup = path.with_extension("saved");
    std::fs::rename(&path, &backup).unwrap();
    std::fs::create_dir(&path).unwrap(); // atomic replacement fails
    assert!(journal
        .acknowledge(&before[0].completion_id, "stored")
        .is_err());
    assert_eq!(journal.pending(), before);
    std::fs::remove_dir(&path).unwrap();
    std::fs::rename(backup, &path).unwrap();
    drop(journal);
    assert_eq!(store.open(false).pending(), before);
}

fn outside(phase: SubagentPhase) -> SubagentLifecycle {
    let mut event = lifecycle(phase);
    event.outside_turn = true;
    event
}

#[test]
fn an_agent_that_starts_outside_a_turn_belongs_to_the_last_committed_one() {
    let store = Store::new();
    let journal = store.open(true);
    let register = |journal: &CompletionJournal| {
        journal.register(outside(SubagentPhase::Started), "child.json".into())
    };
    // Without a committed turn no client could place the result.
    assert!(register(&journal).is_err());
    assert!(journal.check_outside_turn().is_err());
    journal.begin("run:1", None).unwrap();
    assert!(register(&journal).is_err());
    journal.commit("run:1").unwrap();
    assert_eq!(journal.check_outside_turn(), Ok(()));
    register(&journal).unwrap();
    assert_eq!(journal.status().settled, 0);
    journal
        .lifecycle(&outside(SubagentPhase::Finished))
        .unwrap();
    let payload = journal.pending();
    assert_eq!(payload.len(), 1);
    assert_eq!(payload[0].origin_trace_id, "run:1");
    // It stays until the client has it, also in a new process, and comes once.
    drop(journal);
    let journal = store.open(false);
    assert_eq!(journal.pending(), payload);
    journal
        .acknowledge(&payload[0].completion_id, "stored")
        .unwrap();
    journal
        .lifecycle(&outside(SubagentPhase::Finished))
        .unwrap();
    drop(journal);
    assert_eq!(store.open(false).pending().len(), 0);
}

/// The turn that runs meanwhile neither takes the result nor loses it.
#[test]
fn a_failed_turn_keeps_the_result_of_an_agent_that_it_did_not_start() {
    for crash in [false, true] {
        let store = Store::new();
        let mut journal = store.open(true);
        journal.begin("run:1", None).unwrap();
        journal.commit("run:1").unwrap();
        journal.begin("run:2", None).unwrap();
        journal
            .register(outside(SubagentPhase::Started), "child.json".into())
            .unwrap();
        journal
            .lifecycle(&outside(SubagentPhase::Finished))
            .unwrap();
        assert_eq!(journal.pending().len(), 0);
        if crash {
            drop(journal);
            journal = store.open(false);
        } else {
            journal.fail_turn("run:2").unwrap();
        }
        assert_eq!(journal.pending().len(), 1, "crash: {crash}");
        let status = journal
            .reconcile(|_, _| panic!("the result is already saved"))
            .unwrap();
        assert_eq!((status.pending, status.blocked.len()), (1, 0));
        // The next agent waits for a turn that is committed.
        assert!(journal.check_outside_turn().is_err());
    }
}

/// The process ends after the registration, before or after the agent does.
#[test]
fn an_agent_outside_a_turn_is_recovered_from_its_manifest() {
    let store = Store::new();
    let journal = store.open(true);
    journal.begin("run:1", None).unwrap();
    journal.commit("run:1").unwrap();
    journal
        .register(outside(SubagentPhase::Started), "child.json".into())
        .unwrap();
    drop(journal);
    let journal = store.open(false);
    let status = journal.reconcile(|_, _| Ok(None)).unwrap();
    assert_eq!(status.blocked, ["execution_unconfirmed"]);
    assert_eq!(status.pending, 0);
    let status = journal
        .reconcile(|_, _| Ok(Some(outside(SubagentPhase::Finished))))
        .unwrap();
    assert_eq!((status.pending, status.blocked.len()), (1, 0));
}
