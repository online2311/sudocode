//! A sub-agent can end between the admission of a prompt and the start of its turn.
use std::sync::{Arc, Mutex};
use std::time::Duration;

use engine_core::{EngineDelegate, EngineSession};
use engine_events::{
    ContentBlock, EngineCommand, EngineEvent, PermissionMode, PromptContext, TurnComplete,
};
use runtime::{
    HookAbortSignal, PermissionPrompter, QuestionPrompter, RuntimeError, RuntimeObserver,
    SubagentIdentity, SubagentLifecycle, SubagentPhase, SubagentScope, SubagentSink,
};

/// Starts an agent in its first turn. The agent ends when the engine passes the
/// trace of the second prompt, which is after admission and before `TurnStarted`.
struct Host {
    sink: Mutex<Option<SubagentSink>>,
    scope: SubagentScope,
    due: Mutex<Vec<bool>>,
}

impl Host {
    fn report(&self, sink: &SubagentSink, phase: SubagentPhase) {
        let lifecycle = SubagentLifecycle {
            tool_call_id: "spawn".into(),
            assistant_message_id: None,
            phase,
            seq: 0,
            agent: SubagentIdentity {
                agent_id: "agent".into(),
                name: "agent".into(),
                description: "agent".into(),
                subagent_type: None,
                model: None,
                color: None,
                background: true,
            },
            status: None,
            started_at: None,
            completed_at: None,
            raw_output: None,
            completion_notification: (phase == SubagentPhase::Finished).then(|| "result".into()),
            outside_turn: true,
        };
        sink.emit_lifecycle(&self.scope, lifecycle);
    }
}

impl EngineDelegate for Host {
    fn run_turn(
        &self,
        _blocks: Vec<ContentBlock>,
        observer: &mut dyn RuntimeObserver,
        _prompter: &mut dyn PermissionPrompter,
    ) -> Result<TurnComplete, RuntimeError> {
        self.due.lock().unwrap().push(observer.completion_due(None));
        let mut sink = self.sink.lock().unwrap();
        if sink.is_none() {
            *sink = observer.subagent_sink();
            self.report(sink.as_ref().unwrap(), SubagentPhase::Started);
        }
        Ok(TurnComplete {
            iterations: 0,
            turn_usage: runtime::TokenUsage::default(),
            session_usage: runtime::TokenUsage::default(),
            cancelled: false,
            response_model: None,
            auto_compaction: None,
        })
    }

    fn set_trace_id(&self, _trace_id: &str) {
        let sink = self.sink.lock().unwrap();
        self.report(sink.as_ref().unwrap(), SubagentPhase::Finished);
    }

    fn set_question_prompter(&self, _prompter: Box<dyn QuestionPrompter>) {}

    fn abort_signal(&self) -> HookAbortSignal {
        HookAbortSignal::default()
    }

    fn set_model(&self, model: &str) -> Result<(String, Vec<String>), String> {
        Ok((model.to_owned(), Vec::new()))
    }

    fn set_permission_mode(&self, _mode: PermissionMode) -> Result<(), String> {
        Ok(())
    }

    fn handle_slash_command(&self, line: &str) -> Result<String, String> {
        Ok(line.to_owned())
    }

    fn close(&self) {}
}

#[test]
fn a_result_before_the_start_of_an_admitted_turn_waits_for_its_end() {
    let host = Arc::new(Host {
        sink: Mutex::default(),
        scope: SubagentScope::new("agent", "spawn", None),
        due: Mutex::default(),
    });
    let handle = EngineSession::spawn(host.clone());
    let mut delivered = Vec::new();
    for trace in ["", "second"] {
        let prompt = EngineCommand::Prompt {
            blocks: vec![ContentBlock::Text {
                text: "turn".into(),
            }],
            context: Some(PromptContext {
                trace_id: trace.into(),
                ..PromptContext::default()
            }),
            shown: Vec::new(),
        };
        handle.commands.send(prompt).unwrap();
        let mut started = false;
        loop {
            match handle.events.recv_timeout(Duration::from_secs(5)).unwrap() {
                EngineEvent::TurnStarted { .. } => started = true,
                EngineEvent::SubagentCompletionReady(_) => delivered.push((trace, started)),
                EngineEvent::TurnComplete(_) => break,
                _ => {}
            }
        }
    }
    assert_eq!(*host.due.lock().unwrap(), [false, true]);
    assert_eq!(delivered, [("second", true)]);
    handle.commands.send(EngineCommand::Close).unwrap();
    assert!(handle.shutdown(Duration::from_secs(5)));
}
