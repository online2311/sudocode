//! Drive one provider response and its tool lifetimes together.
use super::{
    build_assistant_message, notify_tool_result, runtime_observer_mut, tool_execution, ApiClient,
    AssistantEvent, AssistantEventStream, BuiltAssistantMessage, ContentBlock, ConversationMessage,
    ConversationRuntime, PermissionPrompter, RuntimeError, RuntimeObserver, ToolDispatchContext,
    ToolExecutor, INTERRUPT_MESSAGE,
};
use crate::collaboration::PageSlot;
use futures::StreamExt;
use std::sync::Arc;

/// What happens to a tool that the response calls.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ToolUse {
    Run,
    /// The turn ends after this response, so no step would see the result.
    Refuse,
    /// The request offered no tools.
    Fail,
}

impl<C: ApiClient, T: ToolExecutor> ConversationRuntime<C, T> {
    pub(super) fn dispatch_context(
        &self,
        observer: &Option<&mut dyn RuntimeObserver>,
        prompter: &Option<&mut dyn PermissionPrompter>,
    ) -> ToolDispatchContext {
        ToolDispatchContext {
            interview: false,
            task_draft: None,
            task_turn: self.task_turn.clone(),
            own_todos: self.session.own_todos(),
            goal_turn: None,
            child_todos: self.session.child_todos().cloned(),
            runtime_observation: None,
            parent_assistant_message: None,
            parent_session_messages: self.session.messages.clone(),
            tool_results_dir: self.session.tool_results_dir(),
            progress_sink: observer
                .as_deref()
                .and_then(RuntimeObserver::tool_progress_sink),
            parent_reasoning_effort: self.api_client.reasoning_effort().map(str::to_string),
            parent_thinking_enabled: self.api_client.thinking_enabled(),
            parent_routing_session_id: self.api_client.routing_session_id().map(str::to_string),
            parent_requires_model_mount: self.api_client.requires_model_mount(),
            subagent_sink: observer.as_deref().and_then(RuntimeObserver::subagent_sink),
            background_tasks: observer
                .as_deref()
                .and_then(RuntimeObserver::background_tasks),
            tool_use_id: None,
            external_a2a: None,
            file_views: Some(self.file_views.clone()),
            parent_permission_mode: Some(self.permission_policy.active_mode()),
            parent_permission_rules: Arc::new(self.permission_policy.agent_rules()),
            permission_sink: prompter
                .as_deref()
                .and_then(PermissionPrompter::delegation_sink),
            page: PageSlot::default(),
            withheld: Vec::new(),
            waiver: None,
        }
    }

    // Member completions enter the normal inbox. Start queued members and resume
    // pending recipients under the newly admitted turn's permissions, model and
    // completion journal.
    // `&mut self` serializes turn execution on a single task while `ToolScheduler`
    // borrows `&T` from the `MutexGuard`.
    #[allow(clippy::await_holding_lock)]
    pub(super) async fn dispatch_ready_members(
        &mut self,
        observer: &mut Option<&mut dyn RuntimeObserver>,
        prompter: &mut Option<&mut dyn PermissionPrompter>,
    ) -> Result<(), RuntimeError> {
        if self.hook_abort_signal.is_aborted() {
            return Ok(());
        }
        let Some(binding) = self
            .task_turn
            .as_ref()
            .and_then(|turn| turn.collaboration.as_ref())
        else {
            return Ok(());
        };
        let Ok(mut ready) = binding.ready_members() else {
            return Ok(());
        };
        if ready.is_empty() {
            if let Ok(Some(cooldown_member)) = binding.pending_cooldown_member() {
                ready.push(cooldown_member);
            }
        }
        let tool = binding.mode.tool();
        if ready.is_empty() {
            return Ok(());
        }
        let abort = self.hook_abort_signal.for_current_turn();
        let executor = Arc::clone(&self.tool_executor);
        let mut executor = executor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        executor.set_abort_signal(abort.clone());
        let mut scheduler = self.new_response_scheduler(&*executor, abort.clone());
        scheduler.initialize_context(self.dispatch_context(observer, prompter));
        for name in ready {
            if abort.is_aborted() {
                return Ok(());
            }
            let mut parent = ConversationMessage::assistant(Vec::new());
            parent.model = Some(self.running_model().to_owned());
            scheduler.enqueue(
                format!("{tool}-wake-{}", uuid::Uuid::new_v4()),
                tool.into(),
                serde_json::json!({"action":"wake", "name":name}).to_string(),
                Some(parent),
            )?;
            loop {
                let update = tokio::select! {
                    biased;
                    () = abort.cancelled() => {
                        scheduler.cancel();
                        while let Some(update) = scheduler.take_update() {
                            self.observe_tool_update(update, &mut scheduler, 0, observer);
                        }
                        return Ok(());
                    }
                    update = scheduler.next(prompter) => update,
                };
                let done = matches!(update, tool_execution::ToolUpdate::Completed { .. });
                self.observe_tool_update(update, &mut scheduler, 0, observer);
                if done {
                    break;
                }
            }
        }
        Ok(())
    }

    pub(super) fn observe_tool_update(
        &mut self,
        update: tool_execution::ToolUpdate,
        scheduler: &mut tool_execution::ToolScheduler<'_, T>,
        iteration: usize,
        observer: &mut Option<&mut dyn RuntimeObserver>,
    ) {
        match update {
            tool_execution::ToolUpdate::Started { id, name, input } => {
                self.record_tool_started(iteration, &name);
                if let Some(observer) = observer.as_deref_mut() {
                    observer.on_tool_started(&id, &name, &input);
                }
            }
            tool_execution::ToolUpdate::Completed {
                index,
                mut message,
                denial,
                input,
                context_action,
            } => {
                for block in &mut message.blocks {
                    if let ContentBlock::ToolResult {
                        tool_use_id,
                        tool_name,
                        output,
                        ..
                    } = block
                    {
                        if let (Some(reason), Some(observer)) =
                            (denial.as_ref(), observer.as_deref_mut())
                        {
                            observer.on_permission_denied(tool_use_id, tool_name, &input, reason);
                        }
                        // A restart's tool result is the continuation itself;
                        // offloading it would discard the approved document.
                        if context_action.is_none() && !scheduler.is_managed_mcp(tool_name, &input)
                        {
                            *output = self.maybe_offload_tool_output(
                                tool_use_id,
                                tool_name,
                                std::mem::take(output),
                            );
                        }
                        if scheduler.page(index).settle(output) {
                            output.push_str("\n\n");
                            output.push_str(crate::collaboration::CUT_PAGE);
                        }
                    }
                }
                notify_tool_result(runtime_observer_mut(observer), &message);
                scheduler.store_result(index, message);
            }
        }
    }

    fn checkpoint_assistant(
        &mut self,
        index: &mut Option<usize>,
        message: ConversationMessage,
    ) -> Result<(), RuntimeError> {
        if let Some(index) = *index {
            self.session.update_assistant_message(index, message)
        } else {
            let next = self.session.messages.len();
            self.session.push_message(message).map(|()| {
                *index = Some(next);
            })
        }
        .map_err(|error| RuntimeError::new(error.to_string()))
    }

    fn persist_ready_results(
        &mut self,
        scheduler: &tool_execution::ToolScheduler<'_, T>,
        next: &mut usize,
    ) -> Result<(), RuntimeError> {
        while let Some(message) = scheduler.result(*next) {
            self.session
                .push_message(message.clone())
                .map_err(|error| RuntimeError::new(error.to_string()))?;
            scheduler.page(*next).confirm();
            *next += 1;
        }
        Ok(())
    }

    pub(super) fn new_response_scheduler<'a>(
        &self,
        executor: &'a T,
        abort: crate::HookAbortSignal,
    ) -> tool_execution::ToolScheduler<'a, T> {
        tool_execution::ToolScheduler::new(
            executor,
            self.session.session_id.clone(),
            self.hook_runner.clone(),
            self.permission_policy.clone(),
            abort,
            self.hook_progress_reporter.clone(),
        )
    }

    /// Persist the complete tool block before the scheduler can execute it.
    fn checkpoint_tool_parent(
        &mut self,
        events: &[AssistantEvent],
        event: AssistantEvent,
        assistant_index: &mut Option<usize>,
        observer: &Option<&mut dyn RuntimeObserver>,
    ) -> Result<ConversationMessage, RuntimeError> {
        let mut prefix = events.to_vec();
        prefix.push(event);
        prefix.push(AssistantEvent::MessageStop);
        let BuiltAssistantMessage {
            message: mut parent,
            ..
        } = build_assistant_message(prefix).expect("complete tool block supplies content");
        if let Some(observer) = observer.as_deref() {
            observer.redact_assistant_history(&mut parent.blocks);
        }
        parent.model = Some(self.running_model().to_string());
        self.checkpoint_assistant(assistant_index, parent.clone())?;
        parent.history.clone_from(
            &self.session.messages[assistant_index.expect("checkpointed assistant")].history,
        );
        Ok(parent)
    }

    fn checkpoint_stopped_assistant(
        &mut self,
        events: &[AssistantEvent],
        assistant_index: &mut Option<usize>,
        observer: &Option<&mut dyn RuntimeObserver>,
    ) -> Result<(), RuntimeError> {
        if assistant_index.is_some() {
            if let Ok(BuiltAssistantMessage { mut message, .. }) =
                build_assistant_message(events.to_vec())
            {
                if let Some(observer) = observer.as_deref() {
                    observer.redact_assistant_history(&mut message.blocks);
                }
                message.model = Some(self.running_model().to_string());
                self.checkpoint_assistant(assistant_index, message)?;
            }
        }
        Ok(())
    }

    /// Poll the provider and the same tool lifecycle together. A provider error
    /// after dispatch is never retried as an empty response: retain completed
    /// outputs and close every remaining tool id before returning the error.
    #[allow(clippy::await_holding_lock)]
    pub(super) async fn execute_response(
        &mut self,
        stream: AssistantEventStream,
        iteration: usize,
        tools: ToolUse,
        interview: Option<&crate::interview::Interview>,
        observer: &mut Option<&mut dyn RuntimeObserver>,
        prompter: &mut Option<&mut dyn PermissionPrompter>,
    ) -> ExecutedResponse {
        let abort = self.hook_abort_signal.for_current_turn();
        self.tool_executor_mut().set_abort_signal(abort.clone());
        let executor = Arc::clone(&self.tool_executor);
        let executor = executor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut scheduler = self.new_response_scheduler(&*executor, abort.clone());
        let mut events = Vec::new();
        let mut stream = Some(stream);
        let mut ended = false;
        let mut yielded = false;
        let mut at_boundary = true;
        let inbox = self.turn_inputs.clone();
        // Subscribe once for this response, rather than locking/re-registering
        // on every token while an ordinary text block streams.
        let input_ready = inbox.ready();
        tokio::pin!(input_ready);
        let mut error = None;
        let mut cancelled = false;
        let mut assistant_index = None;
        let mut persisted_results = 0;
        loop {
            if ended && scheduler.is_finished() {
                break;
            }
            tokio::select! {
                biased;
                () = abort.cancelled() => { cancelled = true; break; }
                () = &mut input_ready, if !ended && at_boundary && interview.is_none() => {
                    // Stop sampling only. Already-admitted tools still settle and
                    // retain their real results; no interruption marker is added.
                    drop(stream.take());
                    ended = true;
                    yielded = true;
                    observe_assistant_event(observer, &AssistantEvent::MessageStop);
                    events.push(AssistantEvent::MessageStop);
                }
                // An interview needs the complete batch before showing any question.
                update = scheduler.next(prompter), if !scheduler.is_finished() && (interview.is_none() || ended) => {
                    self.observe_tool_update(update, &mut scheduler, iteration, observer);
                    if let Err(failure) = self.persist_ready_results(&scheduler, &mut persisted_results) { error = Some(failure); break; }
                }
                next = async { stream.as_mut().expect("active provider stream").next().await }, if !ended => match next {
                    Some(Ok(ref notice @ AssistantEvent::StatusNotice(_))) => observe_assistant_event(observer, notice),
                    Some(Ok(event)) => {
                        // Preserve the entire consecutive thinking sequence. A
                        // non-thinking start can yield before tool admission;
                        // unfinished tool JSON has caused no external effects.
                        at_boundary = next_response_boundary(&event, at_boundary);
                        if let AssistantEvent::ToolUse { id, name, input, .. } = &event {
                            if tools == ToolUse::Fail {
                                error = Some(RuntimeError::new("model requested tools after the computation step limit was reached"));
                                break;
                            }
                            if assistant_index.is_none() {
                                let mut context = self.dispatch_context(observer, prompter);
                                context.interview = interview.is_some();
                                context.task_draft = interview.and_then(crate::interview::Interview::task_draft);
                                scheduler.initialize_context(context);
                            }
                            let dispatched = self.checkpoint_tool_parent(&events, event.clone(), &mut assistant_index, observer)
                                .and_then(|parent| scheduler.enqueue(id.clone(), name.clone(), input.clone(), Some(parent)));
                            if let Err(failure) = dispatched { error = Some(failure); break; }
                            if tools == ToolUse::Refuse {
                                scheduler.refuse_latest("Not run: this turn ends with your answer to the user. Make this call in your next turn if it is still needed.");
                            }
                        }
                        observe_assistant_event(observer, &event);
                        let stopped = matches!(event, AssistantEvent::MessageStop);
                        events.push(event);
                        if stopped {
                            if let Err(failure) = self.checkpoint_stopped_assistant(&events, &mut assistant_index, observer) { error = Some(failure); break; }
                        }
                    }
                    Some(Err(failure)) => { error = Some(failure); break; }
                    None => {
                        ended = true;
                        if !events.iter().any(|event| matches!(event, AssistantEvent::MessageStop)) {
                            error = Some(RuntimeError::new("assistant stream ended without a message stop event"));
                            break;
                        }
                        if let Some(policy) = interview { scheduler.check_interview(policy); }
                    }
                }
            }
        }
        drop(stream);
        if cancelled || error.is_some() {
            abort.abort();
            self.cancel_response(&mut scheduler, iteration, observer, &mut events, cancelled);
        }
        if let Err(failure) = self.persist_ready_results(&scheduler, &mut persisted_results) {
            error = Some(failure);
        }
        ExecutedResponse {
            events,
            interview: scheduler.interview.take(),
            context_action: scheduler.context_action(),
            results: scheduler.into_results(),
            assistant_index,
            persisted_results,
            error,
            cancelled,
            yielded,
        }
    }

    fn cancel_response(
        &mut self,
        scheduler: &mut tool_execution::ToolScheduler<'_, T>,
        iteration: usize,
        observer: &mut Option<&mut dyn RuntimeObserver>,
        events: &mut Vec<AssistantEvent>,
        cancelled: bool,
    ) {
        scheduler.cancel();
        while let Some(update) = scheduler.take_update() {
            self.observe_tool_update(update, scheduler, iteration, observer);
        }
        if cancelled {
            events.push(AssistantEvent::TextDelta(format!(
                "\n\n[{INTERRUPT_MESSAGE}]"
            )));
        }
        events.push(AssistantEvent::MessageStop);
    }

    /// Run one tool by name outside any model turn, through the gates a
    /// model's call passes: pre-hook, the permission policy (prompting through
    /// `prompter`), this session's own executor, post-hook.
    ///
    /// The call is admitted through the session's `background_tasks`, the
    /// fence a turn's tools take: a paused session refuses it, and a pause
    /// waits for its worker to finish. It runs under a fresh `external-a2a-` command id and
    /// with no assistant message, because no model asked for it; nothing is
    /// written to the session. Returns the tool's output and whether it
    /// failed. A call cancelled after it was admitted is an error even when a
    /// partial result exists: the tool may have run, so no result is reported
    /// as if it were final.
    #[allow(clippy::await_holding_lock)]
    pub async fn run_tool_call(
        &mut self,
        name: &str,
        input: &str,
        mut prompter: Option<&mut dyn PermissionPrompter>,
        tasks: crate::background_tasks::BackgroundTasks,
    ) -> Result<crate::external_a2a::ExternalToolResult, RuntimeError> {
        const CANCELLED: &str = "the call was cancelled after it was admitted and may have run";
        // This outer operation covers hooks and approval waits. The executor
        // also clones a lease into its actual blocking worker, so cancellation
        // cannot make pause acknowledge while that worker is still running.
        let _operation = tasks.begin_operation().map_err(RuntimeError::new)?;
        let abort = self.hook_abort_signal.for_current_turn();
        self.tool_executor_mut().set_abort_signal(abort.clone());
        let no_observer: Option<&mut dyn RuntimeObserver> = None;
        let mut context = self.dispatch_context(&no_observer, &prompter);
        let executor = Arc::clone(&self.tool_executor);
        let executor = executor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let binding = executor
            .external_a2a_binding()
            .ok_or_else(|| RuntimeError::new("the actual executor has no bound A2A mailbox"))?;
        let call = crate::external_a2a::ExternalA2aCall::new(
            &self.session.session_id,
            binding,
            name,
            input,
        )
        .map_err(RuntimeError::new)?;
        context.background_tasks = Some(tasks);
        context.external_a2a = Some(Arc::new(call.clone()));
        let mut scheduler = tool_execution::ToolScheduler::new(
            &*executor,
            self.session.session_id.clone(),
            self.hook_runner.clone(),
            self.permission_policy.clone(),
            abort.clone(),
            self.hook_progress_reporter.clone(),
        );
        scheduler.initialize_context(context);
        scheduler.enqueue(
            call.identity.command_id.clone(),
            name.into(),
            input.into(),
            None,
        )?;
        let completed = loop {
            tokio::select! {
                biased;
                () = abort.cancelled() => {
                    scheduler.cancel();
                    return Err(RuntimeError::new(CANCELLED));
                }
                update = scheduler.next(&mut prompter) => {
                    if let tool_execution::ToolUpdate::Completed { message, .. } = update {
                        break message;
                    }
                }
            }
        };
        if abort.is_aborted() {
            return Err(RuntimeError::new(CANCELLED));
        }
        let pending = scheduler
            .pending_interaction()
            .map(|pending| -> Result<_, RuntimeError> {
                Ok(crate::turn_input::InteractionReceipt {
                    id: pending
                        .id
                        .parse()
                        .map_err(|_| RuntimeError::new("invalid interaction identity"))?,
                    revision: pending.revision,
                })
            })
            .transpose()?;
        completed
            .blocks
            .into_iter()
            .find_map(|block| match block {
                ContentBlock::ToolResult {
                    output, is_error, ..
                } => Some((output, is_error)),
                _ => None,
            })
            .map(|(output, is_error)| {
                let mut result = call.report(output, is_error);
                result.pending = pending;
                result
            })
            .ok_or_else(|| RuntimeError::new("the tool call produced no result"))
    }
}

pub(super) struct ExecutedResponse {
    pub(super) interview: Option<crate::interview::Outcome>,
    pub(super) assistant_index: Option<usize>,
    pub(super) persisted_results: usize,
    pub(super) events: Vec<AssistantEvent>,
    pub(super) results: Vec<(ConversationMessage, PageSlot)>,
    pub(super) error: Option<RuntimeError>,
    pub(super) cancelled: bool,
    pub(super) yielded: bool,
    pub(super) context_action: Option<crate::image_input::ToolContextAction>,
}

fn observe_assistant_event(
    observer: &mut Option<&mut dyn RuntimeObserver>,
    event: &AssistantEvent,
) {
    if let Some(obs) = observer.as_deref_mut() {
        match &event {
            AssistantEvent::StatusNotice(text) => obs.on_notice(text),
            AssistantEvent::ThinkingStart => obs.on_response_block_start(true),
            AssistantEvent::ResponseBlockStart => obs.on_response_block_start(false),
            AssistantEvent::Thinking { thinking, .. } => {
                // A signature-only event carries
                // no text; forwarding it would
                // make renderers open a thinking
                // section with nothing in it.
                if !thinking.is_empty() {
                    obs.on_thinking_delta(thinking);
                }
            }
            // Ciphertext: there is no delta a
            // renderer could show. Printing
            // nothing, though, is
            // indistinguishable from a turn that
            // never thought — so say it once per
            // block, through the same channel the
            // thinking text uses so it lands in
            // the same dim style, and with the
            // wording the export already uses.
            // Display only: the block itself is
            // replayed from the message, not from
            // anything the observer saw.
            AssistantEvent::RedactedThinking { .. } => {
                obs.on_thinking_delta("[thinking: redacted by the provider]\n");
            }
            AssistantEvent::TextDelta(delta) => {
                obs.on_text_delta(delta);
            }
            AssistantEvent::ToolUse {
                id, name, input, ..
            } => {
                obs.on_tool_use(id, name, input);
            }
            AssistantEvent::Model(model) => {
                obs.on_model(model);
            }
            AssistantEvent::Usage(usage) => {
                obs.on_usage(usage);
            }
            AssistantEvent::PromptCache(cache_event) => {
                obs.on_prompt_cache(cache_event);
            }
            AssistantEvent::MessageStop => {
                obs.on_message_stop();
            }
        }
    }
}

/// Metadata preserves the previous boundary; a consecutive thinking block does not.
fn next_response_boundary(event: &AssistantEvent, previous: bool) -> bool {
    match event {
        AssistantEvent::ThinkingStart
        | AssistantEvent::Thinking { .. }
        | AssistantEvent::RedactedThinking { .. } => false,
        AssistantEvent::ResponseBlockStart
        | AssistantEvent::TextDelta(_)
        | AssistantEvent::ToolUse { .. }
        | AssistantEvent::MessageStop => true,
        _ => previous,
    }
}
