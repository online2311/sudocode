//! A single incremental scheduler for streamed and already-collected calls.
//! Hooks prepare independently. Admission stays ordered so a hook that changes
//! a read into a write fences every later call, including already-prepared ones.

use std::collections::VecDeque;
use std::sync::Arc;

use futures::{future::LocalBoxFuture, stream::FuturesUnordered, FutureExt, StreamExt};

use super::{
    format_hook_message, interrupted_tool_output, max_tool_use_concurrency, merge_hook_feedback,
    ConversationMessage, HookAbortSignal, HookProgressSink, HookRunResult, HookRunner,
    PermissionContext, PermissionOutcome, PermissionPolicy, PermissionPrompter, RuntimeError,
    SinkHookReporter, ToolDispatchContext, ToolError, ToolExecutor, ToolFailureKind,
};
use crate::{
    collaboration::PageSlot,
    hooks::HookEvent,
    image_input::{ToolContextAction, ToolOutput},
    permissions::{ToolApproval, ToolAuthorization},
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Queued,
    Preparing,
    Prepared,
    Authorizing,
    Authorized,
    Running,
    Finishing,
    Complete,
}

struct Invocation {
    id: String,
    origin: Option<String>,
    name: String,
    input: String,
    parent: Option<ConversationMessage>,
    parallel: bool,
    phase: Phase,
    pre_hook: HookRunResult,
    output: Option<ToolOutput>,
    is_error: bool,
    result: Option<ConversationMessage>,
    page: PageSlot,
}

enum Stage {
    Prepared(HookRunResult),
    Authorized(ToolAuthorization),
    Executed(Result<ToolOutput, ToolError>),
    Finished(HookRunResult),
}

pub(super) enum ToolUpdate {
    Started {
        id: String,
        name: String,
        input: String,
    },
    Completed {
        index: usize,
        message: ConversationMessage,
        denial: Option<String>,
        input: String,
        context_action: Option<ToolContextAction>,
    },
}

/// Owns one assistant response's tool lifetimes. The runtime remains the only
/// owner of transcript mutation; completion is observable before durable commit.
pub(super) struct ToolScheduler<'a, T> {
    executor: &'a T,
    sid: String,
    calls: Vec<Invocation>,
    pub(super) interview: Option<crate::interview::Outcome>,
    active: FuturesUnordered<LocalBoxFuture<'a, (usize, Stage)>>,
    updates: VecDeque<ToolUpdate>,
    hooks: Arc<HookRunner>,
    policy: PermissionPolicy,
    abort: HookAbortSignal,
    progress: Option<HookProgressSink>,
    limit: usize,
    context: Option<ToolDispatchContext>,
    context_action: Option<ToolContextAction>,
    approval: Option<Box<ApprovedInvocation>>,
    pending: Option<Box<crate::session_interactions::Interaction>>,
}

fn denied(reason: String) -> ToolOutput {
    ToolOutput::text(reason).with_failure_kind(Some(ToolFailureKind::PolicyDenied))
}

fn hook_failure_kind(hook: &HookRunResult) -> Option<ToolFailureKind> {
    if hook.is_cancelled() {
        None
    } else if hook.is_denied() {
        Some(ToolFailureKind::PolicyDenied)
    } else if hook.is_failed() {
        Some(ToolFailureKind::Environment)
    } else {
        None
    }
}

pub(super) struct ApprovedInvocation {
    pub receipt: crate::turn_input::InteractionReceipt,
    pub request: crate::PermissionRequest,
    pub journal: Arc<crate::session_interactions::InteractionJournal>,
}

impl<'a, T: ToolExecutor> ToolScheduler<'a, T> {
    pub(super) fn new(
        executor: &'a T,
        sid: String,
        hooks: HookRunner,
        policy: PermissionPolicy,
        abort: HookAbortSignal,
        progress: Option<HookProgressSink>,
    ) -> Self {
        Self {
            executor,
            sid,
            calls: Vec::new(),
            interview: None,
            active: FuturesUnordered::new(),
            updates: VecDeque::new(),
            hooks: Arc::new(hooks),
            policy,
            abort,
            progress,
            limit: max_tool_use_concurrency(),
            context: None,
            context_action: None,
            approval: None,
            pending: None,
        }
    }

    pub(super) fn with_approval(mut self, approval: ApprovedInvocation) -> Self {
        self.approval = Some(Box::new(approval));
        self
    }

    pub(super) fn pending_interaction(&self) -> Option<&crate::session_interactions::Interaction> {
        self.pending.as_deref()
    }

    /// Pure text responses never need a cloned tool history. Capture it once,
    /// immediately before checkpointing the first streamed call.
    pub(super) fn initialize_context(&mut self, context: ToolDispatchContext) {
        debug_assert!(self.context.is_none());
        self.context = Some(context);
    }

    pub(super) fn enqueue(
        &mut self,
        id: String,
        name: String,
        input: String,
        parent: Option<ConversationMessage>,
    ) -> Result<(), RuntimeError> {
        if self.calls.iter().any(|call| call.id == id) {
            return Err(RuntimeError::new(format!(
                "duplicate tool_use id in assistant response: {id}"
            )));
        }
        self.calls.push(Invocation {
            parallel: self.executor.is_concurrency_safe(&name, &input),
            origin: parent
                .as_ref()
                .and_then(|message| message.history.as_ref())
                .map(|identity| identity.id.clone()),
            id,
            name,
            input,
            parent,
            phase: Phase::Queued,
            pre_hook: HookRunResult::allow(Vec::new()),
            output: None,
            is_error: false,
            result: None,
            page: PageSlot::default(),
        });
        Ok(())
    }

    /// No model step follows that could see what the latest call did.
    pub(super) fn refuse_latest(&mut self, reason: &str) {
        self.complete(self.calls.len() - 1, denied(reason.into()), true, None);
    }

    /// Called once, after the provider closes the stream and before admission.
    pub(super) fn check_interview(&mut self, policy: &crate::interview::Interview) {
        use crate::interview::Outcome;
        // Only one permission prompt may own input. Keep later reads queued
        // until the current read, including its permission decision, settles.
        self.limit = 1;
        let count = self.calls.len();
        for index in 0..count {
            let call = &self.calls[index];
            let canonical = crate::tool_names::canonicalize_tool_name(&call.name);
            let (reason, outcome) = if !policy.phase.allows(&call.name) {
                let reason = format!("Interview is read-only, so `{}` is not available. Explore with read_file, glob_search or grep_search and ask one decision at a time.", call.name);
                (reason, Outcome::RefusedTool)
            } else if count > 1
                && matches!(
                    canonical.as_str(),
                    "AskUserQuestion"
                        | crate::interview::FINISH
                        | crate::interview::DRAFT
                        | "write_plan"
                )
            {
                (
                    "Submit a single question, draft or handoff in its own response.".into(),
                    Outcome::Rejected,
                )
            } else if canonical == "AskUserQuestion" && !policy.can_ask() {
                (
                    crate::interview::NO_MORE_QUESTIONS.into(),
                    Outcome::Rejected,
                )
            } else if matches!(canonical.as_str(), crate::interview::FINISH | "write_plan")
                && !policy.can_finish()
            {
                (
                    "Summarize the skipped decisions and stop, or ask them again with the same id and question text before handoff.".into(),
                    Outcome::Rejected,
                )
            } else {
                continue;
            };
            // A response counts once, as malformed if any of its calls is.
            let outcome = match self.interview {
                Some(Outcome::Rejected) => Outcome::Rejected,
                _ => outcome,
            };
            self.complete(index, denied(reason), true, None);
            self.interview = Some(outcome);
        }
    }

    pub(super) fn is_managed_mcp(&self, name: &str, input: &str) -> bool {
        self.executor.managed_mcp(name, input).is_some()
    }

    pub(super) fn is_finished(&self) -> bool {
        self.calls.iter().all(|call| call.phase == Phase::Complete) && self.updates.is_empty()
    }

    /// Taking this future out of a select does not lose work: all stage futures
    /// and state transitions live in the scheduler, never in the polling frame.
    pub(super) async fn next(
        &mut self,
        prompter: &mut Option<&mut dyn PermissionPrompter>,
    ) -> ToolUpdate {
        loop {
            if !self.abort.is_aborted() {
                self.admit(prompter);
            }
            if let Some(update) = self.updates.pop_front() {
                return update;
            }
            if self.active.is_empty() {
                std::future::pending::<()>().await;
            }
            if let Some((index, stage)) = self.active.next().await {
                self.advance(index, stage);
            }
        }
    }

    // Managed arguments and results must not enter plugin hooks or durable
    // approval prompts. The executor still requires the live host grant.
    fn managed_authorization(&self, index: usize) -> Option<bool> {
        let call = &self.calls[index];
        if crate::managed_dispatch::enabled() {
            return Some(
                crate::managed_dispatch::tool_allowed(&call.name)
                    && self.executor.is_tool_enabled(&call.name)
                    && self.policy.authorize(&call.name, &call.input, None)
                        == PermissionOutcome::Allow,
            );
        }
        self.executor
            .managed_mcp(&call.name, &call.input)
            .map(|turn| !turn.blocked_by(&self.policy, &call.name, &call.input))
    }

    fn admit(&mut self, prompter: &mut Option<&mut dyn PermissionPrompter>) {
        let mut inflight = self
            .calls
            .iter()
            .filter(|call| !matches!(call.phase, Phase::Queued | Phase::Complete))
            .count();
        let mut earlier_pending = false;
        let mut earlier_unclassified = false;
        for index in 0..self.calls.len() {
            let call = &mut self.calls[index];
            if call.phase == Phase::Complete {
                continue;
            }
            if !call.parallel && earlier_pending {
                break;
            }
            if call.phase == Phase::Queued {
                if inflight >= self.limit {
                    break;
                }
                call.phase = Phase::Preparing;
                inflight += 1;
                // Managed arguments and results must not enter plugin hooks or
                // durable permission prompts. The executor still requires a live
                // foreground model call and a host grant for these exact bytes.
                if let Some(allowed) = self.managed_authorization(index) {
                    if !allowed {
                        self.complete(index, denied("policy_denied".to_owned()), true, None);
                        continue;
                    }
                    self.calls[index].phase = Phase::Authorized;
                } else {
                    let call = &self.calls[index];
                    let hook = run_hook(
                        self.hooks.clone(),
                        HookEvent::PreToolUse,
                        call.name.clone(),
                        call.input.clone(),
                        None,
                        self.abort.clone(),
                        self.progress.clone(),
                    );
                    self.active
                        .push(async move { (index, Stage::Prepared(hook.await)) }.boxed_local());
                }
            }
            let call = &self.calls[index];
            if matches!(call.phase, Phase::Queued | Phase::Preparing) {
                earlier_unclassified = true;
            } else if !earlier_unclassified {
                if matches!(call.phase, Phase::Prepared | Phase::Authorized) {
                    if self.approval.as_ref().is_some_and(|approval| {
                        approval.request.tool_name != call.name
                            || approval.request.input != call.input
                    }) {
                        let reason =
                            "Tool input changed after approval; the operation was not executed."
                                .to_owned();
                        self.deny(index, reason);
                        continue;
                    }
                    if let Some(prompter) = prompter.as_deref() {
                        if let Err(reason) = prompter.check_session_gate(
                            &call.name,
                            self.policy.required_mode_for(&call.name),
                        ) {
                            self.deny(index, reason);
                            continue;
                        }
                    }
                }
                if call.phase == Phase::Prepared {
                    let context = self.context.as_ref().expect("context before first call");
                    if let Err(error) = self.executor.check_call(&call.name, &call.input, context) {
                        let text =
                            merge_hook_feedback(call.pre_hook.messages(), error.to_string(), false);
                        let output = ToolOutput::text(text).with_failure_kind(Some(error.kind()));
                        self.complete(index, output, true, None);
                        continue;
                    }
                    self.authorize(index, prompter);
                } else if call.phase == Phase::Authorized {
                    if let Some(approval) = &self.approval {
                        if let Err(reason) = approval.journal.claim_permission(approval.receipt) {
                            self.deny(index, reason);
                            continue;
                        }
                    }
                    self.execute(index);
                }
            }
            earlier_pending = true;
            if !self.calls[index].parallel {
                break;
            }
        }
    }

    fn authorize(&mut self, index: usize, prompter: &mut Option<&mut dyn PermissionPrompter>) {
        let call = &mut self.calls[index];
        let context = PermissionContext::new(
            call.pre_hook.permission_override(),
            call.pre_hook.permission_reason().map(ToOwned::to_owned),
        );
        let source = call
            .origin
            .as_ref()
            .map(|origin| format!("permission:{origin}:{}", call.id))
            .or_else(|| {
                self.context
                    .as_ref()?
                    .external_a2a
                    .as_ref()
                    .map(|external| format!("permission:{}", external.identity.command_id))
            });
        let origin = self
            .context
            .as_ref()
            .and_then(|context| context.external_a2a.as_ref())
            .map_or(
                crate::session_interactions::InteractionOrigin::Conversation,
                |external| crate::session_interactions::InteractionOrigin::Direct {
                    identity: external.identity.clone(),
                },
            );
        // Durable permission continuations run outside this turn's interview policy.
        let interview = self.context.as_ref().is_some_and(|ctx| ctx.interview);
        let (shown, on_shown) = tokio::sync::oneshot::channel();
        let reply = self.policy.begin_authorization(
            &call.name,
            &call.input,
            &context,
            ToolApproval {
                source: source.as_deref().filter(|_| !interview),
                granted: self.approval.as_ref().map(|approval| &approval.request),
                origin,
                shown: Some(shown),
            },
            prompter
                .as_mut()
                .map(|p| &mut **p as &mut dyn PermissionPrompter),
        );
        call.phase = Phase::Authorizing;
        self.active.push(
            async move {
                let decision = if interview {
                    crate::interview::answer_in_time(reply, on_shown)
                        .await
                        .unwrap_or_else(|| {
                            ToolAuthorization::Refused("Interview permission timed out.".into())
                        })
                } else {
                    reply.await
                };
                (index, Stage::Authorized(decision))
            }
            .boxed_local(),
        );
    }

    fn execute(&mut self, index: usize) {
        let call = &mut self.calls[index];
        call.phase = Phase::Running;
        let executor = self.executor;
        let name = call.name.clone();
        let input = call.input.clone();
        // Only executing calls clone session history; queued calls
        // retain their assistant prefix, not another full session.
        let mut context = self
            .context
            .as_ref()
            .expect("context before first call")
            .clone();
        context.tool_use_id = Some(call.id.clone());
        context.page = call.page.clone();
        // A call the host made directly has no assistant message:
        // its tool sees the session as it is, not a model turn.
        if let Some(parent) = call.parent.take() {
            context.parent_session_messages.push(parent.clone());
            context.parent_assistant_message = Some(parent);
        }
        self.updates.push_back(ToolUpdate::Started {
            id: call.id.clone(),
            name: name.clone(),
            input: input.clone(),
        });
        self.active.push(
            async move {
                (
                    index,
                    Stage::Executed(
                        executor
                            .execute_with_attachments(&name, &input, &context)
                            .await,
                    ),
                )
            }
            .boxed_local(),
        );
    }

    fn finish_pre_hook(&mut self, index: usize, hook: HookRunResult) {
        let call = &mut self.calls[index];
        if let Some(input) = hook.updated_input() {
            call.input = input.into();
        }
        call.parallel = self.executor.is_concurrency_safe(&call.name, &call.input);
        call.phase = Phase::Prepared;
        if !(hook.is_cancelled() || hook.is_failed() || hook.is_denied()) {
            call.pre_hook = hook;
            return;
        }
        let action = if hook.is_cancelled() {
            "cancelled"
        } else if hook.is_failed() {
            "failed for"
        } else {
            "denied"
        };
        let reason = format_hook_message(
            &hook,
            &format!("PreToolUse hook {action} tool `{}`", call.name),
        );
        let is_denied = hook.is_denied();
        let kind = hook_failure_kind(&hook);
        call.pre_hook = hook;
        if is_denied {
            self.deny(index, reason);
        } else {
            let text = merge_hook_feedback(self.calls[index].pre_hook.messages(), reason, true);
            let output = ToolOutput::text(text).with_failure_kind(kind);
            self.complete(index, output, true, None);
        }
    }

    fn advance(&mut self, index: usize, stage: Stage) {
        if let Stage::Prepared(hook) = stage {
            self.finish_pre_hook(index, hook);
            return;
        }
        let call = &mut self.calls[index];
        match stage {
            Stage::Prepared(_) => unreachable!(),
            Stage::Authorized(ToolAuthorization::Decision(PermissionOutcome::Allow)) => {
                call.phase = Phase::Authorized;
            }
            Stage::Authorized(ToolAuthorization::Decision(PermissionOutcome::Deny { reason })) => {
                self.deny(index, reason);
            }
            Stage::Authorized(ToolAuthorization::Refused(reason)) => {
                self.refuse(index, reason);
            }
            Stage::Authorized(ToolAuthorization::Pending(interaction)) => {
                let output = ToolOutput::text(
                    serde_json::json!({
                        "status": "pending_approval",
                        "request_id": interaction.id,
                        "revision": interaction.revision,
                        "message": interaction.request.pending_message()
                    })
                    .to_string(),
                );
                self.pending = Some(interaction);
                self.complete(index, output, false, None);
            }
            Stage::Executed(result) => {
                let (mut output, is_error) = match result {
                    Ok(output) => (output, false),
                    // A call that the user cancelled did not fail by itself.
                    Err(error) => (
                        ToolOutput::text(error.to_string())
                            .with_failure_kind((!self.abort.is_aborted()).then(|| error.kind())),
                        true,
                    ),
                };
                if crate::managed_dispatch::enabled()
                    || self.executor.managed_mcp(&call.name, &call.input).is_some()
                {
                    self.complete(index, output, is_error, None);
                    return;
                }
                output.text = merge_hook_feedback(call.pre_hook.messages(), output.text, false);
                call.is_error = is_error || self.abort.is_aborted();
                let event = if is_error {
                    HookEvent::PostToolUseFailure
                } else {
                    HookEvent::PostToolUse
                };
                let hook = run_hook(
                    self.hooks.clone(),
                    event,
                    call.name.clone(),
                    call.input.clone(),
                    self.hooks
                        .has_tool_hooks(event)
                        .then(|| output.text.clone()),
                    self.abort.clone(),
                    self.progress.clone(),
                );
                call.output = Some(output);
                call.phase = Phase::Finishing;
                self.active
                    .push(async move { (index, Stage::Finished(hook.await)) }.boxed_local());
            }
            Stage::Finished(hook) => {
                let mut output = call.output.take().expect("executed output");
                let failed = hook.is_denied() || hook.is_failed() || hook.is_cancelled();
                output.text = merge_hook_feedback(hook.messages(), output.text, failed);
                let is_error = call.is_error || failed;
                if output.failure_kind.is_none() {
                    output.failure_kind = hook_failure_kind(&hook);
                }
                self.complete(index, output, is_error, None);
            }
        }
    }

    /// A person's "no" also ends an interview, which a rule's denial does not.
    fn refuse(&mut self, index: usize, reason: String) {
        let stop = format!("Interview stopped. {reason}");
        self.deny(index, reason);
        if self.context.as_ref().is_some_and(|ctx| ctx.interview) {
            self.cancel();
            self.interview = Some(crate::interview::Outcome::Stop(stop));
        }
    }

    fn deny(&mut self, index: usize, reason: String) {
        self.complete(index, denied(reason.clone()), true, Some(reason));
    }

    fn complete(
        &mut self,
        index: usize,
        mut output: ToolOutput,
        is_error: bool,
        denial: Option<String>,
    ) {
        let failure_kind = output.failure_kind;
        let call = &mut self.calls[index];
        output.text = if denial.is_some() {
            merge_hook_feedback(call.pre_hook.messages(), output.text, true)
        } else {
            output.text
        };
        if self.context.as_ref().is_some_and(|ctx| ctx.interview)
            && matches!(
                crate::tool_names::canonicalize_tool_name(&call.name).as_str(),
                "AskUserQuestion"
                    | crate::interview::FINISH
                    | crate::interview::DRAFT
                    | "write_plan"
            )
        {
            use crate::interview::Outcome;
            self.interview = match output.interview.take() {
                Some(
                    event @ (Outcome::Stop(_) | Outcome::Skipped(_) | Outcome::SkippedRest(_)),
                ) => Some(event),
                _ if is_error => Some(Outcome::Rejected),
                other => other,
            };
        }
        let context_action = if is_error {
            None
        } else {
            output.context_action.take()
        };
        if context_action.is_some() {
            self.context_action = context_action;
        }
        if let Some(kind) = failure_kind {
            let exit_code = output
                .text
                .trim_start()
                .starts_with('{')
                .then(|| {
                    serde_json::Deserializer::from_str(&output.text)
                        .into_iter::<serde_json::Value>()
                        .next()
                        .and_then(Result::ok)
                })
                .flatten()
                .and_then(|value| value.get("exit_code").and_then(serde_json::Value::as_i64))
                .and_then(|code| i32::try_from(code).ok());
            crate::run_ledger::record_tool_failure(&self.sid, &call.name, kind, exit_code);
        }
        let mut message = output.into_message(call.id.clone(), call.name.clone(), is_error);
        if call.origin.is_some() || failure_kind.is_some() {
            let mut identity = crate::session_history::MessageIdentity::new(None);
            if let Some(origin) = &call.origin {
                identity
                    .tool_origins
                    .insert(call.id.clone(), origin.clone());
            }
            if let Some(kind) = failure_kind {
                identity.tool_failure_kinds.insert(call.id.clone(), kind);
            }
            message.history = Some(std::sync::Arc::new(identity));
        }
        call.phase = Phase::Complete;
        call.parent = None;
        self.updates.push_back(ToolUpdate::Completed {
            index,
            message,
            denial,
            input: call.input.clone(),
            context_action,
        });
    }

    pub(super) fn result(&self, index: usize) -> Option<&ConversationMessage> {
        self.calls.get(index).and_then(|call| call.result.as_ref())
    }

    /// The board page that a call returned, if any.
    pub(super) fn page(&self, index: usize) -> &PageSlot {
        &self.calls[index].page
    }

    pub(super) fn store_result(&mut self, index: usize, message: ConversationMessage) {
        self.calls[index].result = Some(message);
    }

    /// Preserve completed outputs, and answer each unfinished id exactly once.
    /// Dropping stage futures releases network and interaction waits; latched
    /// cancellation also stops blocking hook/tool workers after stream failure.
    pub(super) fn cancel(&mut self) {
        self.active.clear();
        for index in 0..self.calls.len() {
            let call = &mut self.calls[index];
            if call.phase != Phase::Complete {
                // The command may have finished while its post hook was still
                // pending. Retain its output when cancelling that hook.
                let output = call
                    .output
                    .take()
                    .unwrap_or_else(|| ToolOutput::text(interrupted_tool_output(&call.name)));
                self.complete(index, output, true, None);
            }
        }
    }

    pub(super) fn take_update(&mut self) -> Option<ToolUpdate> {
        self.updates.pop_front()
    }
    pub(super) fn context_action(&self) -> Option<ToolContextAction> {
        self.context_action
    }
    pub(super) fn into_results(mut self) -> Vec<(ConversationMessage, PageSlot)> {
        std::mem::take(&mut self.calls)
            .into_iter()
            .map(|call| (call.result.expect("every tool id has a result"), call.page))
            .collect()
    }
}

impl<T> Drop for ToolScheduler<'_, T> {
    fn drop(&mut self) {
        if self.calls.iter().any(|call| call.phase != Phase::Complete) {
            self.abort.abort();
        }
    }
}

async fn run_hook(
    hooks: Arc<HookRunner>,
    event: HookEvent,
    name: String,
    input: String,
    output: Option<String>,
    abort: HookAbortSignal,
    progress: Option<HookProgressSink>,
) -> HookRunResult {
    if !hooks.has_tool_hooks(event) {
        return HookRunResult::allow(Vec::new());
    }
    let workspace = crate::WorkspaceRootHandoff::capture();
    tokio::task::spawn_blocking(move || {
        let _workspace = workspace.enter();
        let mut reporter = progress.map(SinkHookReporter);
        let reporter = reporter
            .as_mut()
            .map(|r| r as &mut dyn super::HookProgressReporter);
        match event {
            HookEvent::PreToolUse => {
                hooks.run_pre_tool_use_with_context(&name, &input, Some(&abort), reporter)
            }
            HookEvent::PostToolUse => hooks.run_post_tool_use_with_context(
                &name,
                &input,
                output.as_deref().unwrap_or_default(),
                false,
                Some(&abort),
                reporter,
            ),
            HookEvent::PostToolUseFailure => hooks.run_post_tool_use_failure_with_context(
                &name,
                &input,
                output.as_deref().unwrap_or_default(),
                Some(&abort),
                reporter,
            ),
        }
    })
    .await
    .unwrap_or_else(|error| HookRunResult::failed(format!("hook worker failed: {error}")))
}
