use std::sync::{Arc, Mutex};

use runtime::image_input::{ToolContextAction, ToolOutput};
use runtime::interview::{
    skips_rest, Outcome, TaskDraft, DRAFT, FINISH, NO_MORE_QUESTIONS, SKIP_REST,
};
use runtime::{
    PermissionMode, PermissionPolicy, QuestionField, QuestionKind, QuestionOption,
    QuestionPromptRequest, QuestionPrompter, ToolError, ToolExecutor, WorkspaceRootHandoff,
};
use serde::Deserialize;
use tools::GlobalToolRegistry;

use crate::config::AllowedToolSet;
use crate::mcp::RuntimeMcpState;

#[derive(Debug, Deserialize)]
pub(crate) struct ToolSearchRequest {
    pub(crate) query: String,
    pub(crate) max_results: Option<usize>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ListMcpResourcesRequest {
    pub(crate) server: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ReadMcpResourceRequest {
    pub(crate) server: String,
    pub(crate) uri: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ListMcpPromptsRequest {
    pub(crate) server: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct GetMcpPromptRequest {
    pub(crate) server: String,
    pub(crate) name: String,
    pub(crate) arguments: Option<serde_json::Value>,
}

pub struct CliToolExecutor {
    #[cfg(unix)]
    vault: Option<(std::path::PathBuf, String)>,
    pub(crate) host_services: Option<Arc<dyn engine_core::HostServices>>,
    pub(crate) managed_mcp: runtime::managed_tools::Slot,
    runtime_observation: Option<Arc<dyn runtime::runtime_status::RuntimeObservationHost>>,
    allowed_tools: Option<AllowedToolSet>,
    tool_registry: GlobalToolRegistry,
    mcp_state: Option<Arc<Mutex<RuntimeMcpState>>>,
    // Borrow the prompter only to create an owned reply future. The input
    // queue, not this mutex, owns the subsequent wait for an answer.
    question_prompter: Mutex<Option<Box<dyn QuestionPrompter>>>,
    abort_signal: Option<runtime::HookAbortSignal>,
    /// This session's peer mailbox — the one namespace `send` delivers through
    /// and `agent_list` enumerates. `None` for a session that never set one,
    /// which resolves to the workspace inbox inside
    /// [`runtime::mailbox::sending_mailbox`].
    ///
    /// Held here, per dispatcher, rather than in a process global: a daemon
    /// co-hosts several agents at once and each owns its identity and inbox.
    mailbox: Option<Arc<runtime::mailbox::Mailbox>>,
}

impl CliToolExecutor {
    fn check_external_tool_dispatch(
        &self,
        tool_name: &str,
        value: &serde_json::Value,
        ctx: &runtime::ToolDispatchContext,
    ) -> Result<(), ToolError> {
        if let Some(call) = &ctx.external_a2a {
            call.validate_dispatch(
                tool_name,
                value,
                self.external_a2a_binding().as_ref(),
                ctx.tool_use_id.as_deref(),
            )
            .map_err(ToolError::policy_denied)?;
            if self.tool_registry.has_runtime_tool(tool_name) {
                return Err(ToolError::policy_denied(
                    "external A2A cannot dispatch a shadowing MCP tool",
                ));
            }
        }
        Ok(())
    }

    fn check_allowed_tool(&self, name: &str) -> Result<(), ToolError> {
        if !runtime::managed_dispatch::tool_allowed(name) {
            return Err(ToolError::new("policy_denied"));
        }
        if self.allowed_tools.as_ref().is_some_and(|allowed| {
            !allowed.contains(name) && !allowed.contains(&tools::canonicalize_tool_name(name))
        }) {
            return Err(ToolError::policy_denied(format!(
                "tool `{name}` is not enabled by the current --allowedTools setting"
            )));
        }
        Ok(())
    }

    #[must_use]
    pub fn new(
        allowed_tools: Option<AllowedToolSet>,
        tool_registry: GlobalToolRegistry,
        mcp_state: Option<Arc<Mutex<RuntimeMcpState>>>,
    ) -> Self {
        Self {
            managed_mcp: runtime::managed_tools::Slot::default(),
            runtime_observation: None,
            allowed_tools,
            tool_registry,
            mcp_state,
            host_services: None,
            #[cfg(unix)]
            vault: None,
            question_prompter: Mutex::new(None),
            abort_signal: None,
            mailbox: None,
        }
    }

    /// Deliver `send` through `mailbox` — the session's peer namespace and its
    /// convention. Set at startup by whatever built the session's transport; a
    /// session that sets none delivers to the workspace inbox.
    pub fn set_mailbox(&mut self, mailbox: Arc<runtime::mailbox::Mailbox>) {
        self.mailbox = Some(mailbox);
    }

    pub fn set_runtime_observation(
        &mut self,
        host: Option<Arc<dyn runtime::runtime_status::RuntimeObservationHost>>,
    ) {
        self.runtime_observation = host;
    }

    pub fn set_question_prompter(&mut self, prompter: Box<dyn QuestionPrompter>) {
        *self
            .question_prompter
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(prompter);
    }

    fn execute_search_tool(&self, value: serde_json::Value) -> Result<String, ToolError> {
        let input: ToolSearchRequest = serde_json::from_value(value).map_err(|error| {
            ToolError::invalid_input(format!("invalid tool input JSON: {error}"))
        })?;
        let (pending_mcp_servers, mcp_degraded) =
            self.mcp_state.as_ref().map_or((None, None), |state| {
                let state = state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                (state.pending_servers(), state.degraded_report())
            });
        serde_json::to_string_pretty(&self.tool_registry.search(
            &input.query,
            input.max_results.unwrap_or(5),
            pending_mcp_servers,
            mcp_degraded,
        ))
        .map_err(|error| ToolError::new(error.to_string()))
    }
}

fn execute_runtime_tool_with_state(
    mcp_state: Option<&Arc<Mutex<RuntimeMcpState>>>,
    tool_name: &str,
    value: serde_json::Value,
    abort: Option<&runtime::HookAbortSignal>,
) -> Result<String, ToolError> {
    let Some(mcp_state) = mcp_state else {
        return Err(ToolError::environment(format!(
            "runtime tool `{tool_name}` is unavailable without configured MCP servers"
        )));
    };
    if !matches!(
        tool_name,
        "ListMcpResourcesTool" | "ReadMcpResourceTool" | "ListMcpPromptsTool" | "GetMcpPromptTool"
    ) {
        let prepared = mcp_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .prepare_shared_call(tool_name, Some(value.clone()))?;
        if let Some((handle, mut call)) = prepared {
            let result = handle.block_on(async {
                if let Some(abort) = abort {
                    tokio::select! { biased;
                        () = abort.cancelled() => None,
                        result = call.execute() => Some(result),
                    }
                } else {
                    Some(call.execute().await)
                }
            });
            let Some(result) = result else {
                return Err(ToolError::new("MCP tool cancelled"));
            };
            mcp_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .finish_shared_call(call, &result)?;
            return RuntimeMcpState::format_tool_response(
                tool_name,
                result.map_err(|error| crate::mcp::classify_mcp_error(&error))?,
            );
        }
    }
    let mut mcp_state = mcp_state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    match tool_name {
        "ListMcpResourcesTool" => {
            let input: ListMcpResourcesRequest =
                serde_json::from_value(value).map_err(|error| {
                    ToolError::invalid_input(format!("invalid tool input JSON: {error}"))
                })?;
            match input.server {
                Some(server_name) => mcp_state.list_resources_for_server(&server_name),
                None => mcp_state.list_resources_for_all_servers(),
            }
        }
        "ReadMcpResourceTool" => {
            let input: ReadMcpResourceRequest = serde_json::from_value(value).map_err(|error| {
                ToolError::invalid_input(format!("invalid tool input JSON: {error}"))
            })?;
            mcp_state.read_resource(&input.server, &input.uri)
        }
        "ListMcpPromptsTool" => {
            let input: ListMcpPromptsRequest = serde_json::from_value(value).map_err(|error| {
                ToolError::invalid_input(format!("invalid tool input JSON: {error}"))
            })?;
            match input.server {
                Some(server_name) => mcp_state.list_prompts_for_server(&server_name),
                None => mcp_state.list_prompts_for_all_servers(),
            }
        }
        "GetMcpPromptTool" => {
            let input: GetMcpPromptRequest = serde_json::from_value(value).map_err(|error| {
                ToolError::invalid_input(format!("invalid tool input JSON: {error}"))
            })?;
            mcp_state.get_prompt(&input.server, &input.name, input.arguments)
        }
        _ => mcp_state.call_tool(tool_name, Some(value)),
    }
}

/// Parse a model-supplied tool-call argument string into a JSON value.
///
/// A tool invoked with no arguments arrives as an empty string or the literal
/// `null`: the streaming openai-completions wire form for "no arguments"
/// accumulates an empty `partial_json`, and non-streaming providers can send
/// `null`. A plain `from_str` rejects both, which broke every no-argument tool
/// (`Sleep`, `ToolSearch`, …) with "invalid tool input JSON" before
/// the call ever reached dispatch. Normalize empty / `null` to an empty
/// argument object here — the single point where the CLI turns a tool-call
/// argument string into a value — so no-arg tools dispatch. Tools with required
/// fields still fail later with a clear "missing field"; genuinely malformed
/// JSON still errors here.
fn parse_tool_call_input(input: &str) -> Result<serde_json::Value, ToolError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Ok(serde_json::Value::Object(serde_json::Map::new()));
    }
    match serde_json::from_str::<serde_json::Value>(trimmed) {
        Ok(serde_json::Value::Null) => Ok(serde_json::Value::Object(serde_json::Map::new())),
        Ok(value) => Ok(value),
        Err(error) => Err(ToolError::invalid_input(format!(
            "invalid tool input JSON: {error}"
        ))),
    }
}

impl ToolExecutor for CliToolExecutor {
    fn is_tool_enabled(&self, name: &str) -> bool {
        self.check_allowed_tool(name).is_ok()
    }

    fn external_a2a_binding(&self) -> Option<runtime::external_a2a::MailboxBinding> {
        self.mailbox.as_ref().map(|mailbox| mailbox.binding())
    }

    fn managed_mcp(&self, name: &str, input: &str) -> Option<Arc<runtime::managed_tools::Turn>> {
        if runtime::managed_dispatch::enabled() {
            return None;
        }
        self.managed_mcp
            .active()
            .filter(|turn| turn.intercepts(name, input))
    }

    fn is_concurrency_safe(&self, name: &str, input: &str) -> bool {
        if runtime::managed_dispatch::enabled() {
            return false;
        }
        if let Some(turn) = self.managed_mcp(name, input) {
            return turn.parallel(name);
        }
        let name = tools::canonicalize_tool_name(name);
        if self.tool_registry.has_runtime_tool(&name) {
            // Discovery captured transport capability once. Classification
            // never waits on a reconnecting server's manager lock.
            return self.tool_registry.runtime_tool_is_concurrency_safe(&name);
        }
        runtime::tool_concurrency::builtin_is_concurrency_safe(&name, input)
    }

    fn check_call(
        &self,
        tool_name: &str,
        _input: &str,
        ctx: &runtime::ToolDispatchContext,
    ) -> Result<(), ToolError> {
        // The team's coordinator cannot use the interview's handoff tool.
        let team = ctx
            .task_turn
            .as_ref()
            .and_then(|turn| turn.collaboration.as_ref())
            .filter(|_| !(ctx.interview && tool_name == FINISH));
        team.map_or(Ok(()), |binding| {
            binding
                .authorize(&tools::canonicalize_tool_name(tool_name))
                .map_err(ToolError::policy_denied)
        })
    }

    async fn execute(&self, tool_name: &str, input: &str) -> Result<String, ToolError> {
        self.execute_with_context(tool_name, input, &runtime::ToolDispatchContext::default())
            .await
    }

    async fn execute_with_context(
        &self,
        tool_name: &str,
        input: &str,
        ctx: &runtime::ToolDispatchContext,
    ) -> Result<String, ToolError> {
        self.execute_with_attachments(tool_name, input, ctx)
            .await
            .map(|output| output.text)
    }

    async fn execute_with_attachments(
        &self,
        tool_name: &str,
        input: &str,
        ctx: &runtime::ToolDispatchContext,
    ) -> Result<ToolOutput, ToolError> {
        if runtime::managed_dispatch::enabled() {
            self.check_allowed_tool(tool_name)?;
            let denied = || ToolError::new("policy_denied");
            if ctx.parent_assistant_message.is_none()
                || ctx.task_turn.is_none()
                || ctx.external_a2a.is_some()
                || ctx.child_todos.is_some()
                || self.tool_registry.has_runtime_tool(tool_name)
                || self
                    .abort_signal
                    .as_ref()
                    .is_some_and(runtime::HookAbortSignal::is_aborted)
            {
                return Err(denied());
            }
            let id = ctx
                .tool_use_id
                .as_deref()
                .filter(|id| !id.is_empty())
                .ok_or_else(denied)?;
            let args = parse_tool_call_input(input).map_err(|_| denied())?;
            // Keep the native task writer on this turn's worker. A detached
            // blocking task could outlive a revoked or cancelled dispatch.
            return match tool_name {
                "get_goal" | "update_goal" | "TodoWrite" => self
                    .tool_registry
                    .execute_with_abort_and_context(
                        tool_name,
                        &args,
                        self.abort_signal.as_ref(),
                        Some(ctx),
                    )
                    .map_err(|error| error.to_string()),
                "read_file" | "write_file" => {
                    runtime::managed_dispatch::forward_file(tool_name, id, &args).await
                }
                _ => return Err(denied()),
            }
            .map(ToolOutput::text)
            .map_err(ToolError::new);
        }
        self.check_call(tool_name, input, ctx)?;
        let operation = ctx
            .background_tasks
            .as_ref()
            .map(runtime::background_tasks::BackgroundTasks::begin_operation)
            .transpose()
            .map_err(ToolError::new)?;
        if ctx.interview && tool_name == FINISH {
            self.check_allowed_tool("AskUserQuestion")?;
            return self.confirm_interview(input, ctx).await;
        }
        if let Some(draft) = ctx.task_draft.as_ref().filter(|_| tool_name == DRAFT) {
            return save_task_draft(draft, input);
        }
        if let Some(turn) = self.managed_mcp(tool_name, input) {
            let blocked = || ToolError::policy_denied("policy_denied");
            if ctx.external_a2a.is_some() || ctx.parent_assistant_message.is_none() {
                return Err(blocked());
            }
            let id = ctx.tool_use_id.as_deref().ok_or_else(blocked)?;
            let args = parse_tool_call_input(input).map_err(|_| blocked())?;
            return turn
                .execute(tool_name, id, args, self.abort_signal.as_ref())
                .await
                .map(ToolOutput::text)
                .map_err(|error| match error {
                    "policy_denied" | "disabled" => ToolError::policy_denied(error),
                    "unavailable" | "timeout" => ToolError::environment(error),
                    _ => ToolError::new(error),
                });
        }
        self.execute_registered(tool_name, input, ctx, operation)
            .await
    }

    fn set_abort_signal(&mut self, abort_signal: runtime::HookAbortSignal) {
        self.abort_signal = Some(abort_signal);
    }
}

impl CliToolExecutor {
    #[cfg(unix)]
    pub(crate) fn bind_vault(&mut self, session_id: &str) {
        self.vault = crate::vault::socket().map(|path| (path, session_id.to_owned()));
    }

    async fn execute_host_tool(
        &self,
        name: &str,
        input: &serde_json::Value,
        ctx: &runtime::ToolDispatchContext,
    ) -> Result<Option<ToolOutput>, ToolError> {
        let interactive_host = || {
            self.host_services
                .as_deref()
                .filter(|_| ctx.external_a2a.is_none() && ctx.parent_assistant_message.is_some())
                .ok_or_else(|| ToolError::new("This tool requires an interactive host"))
        };
        #[cfg(unix)]
        if let Some((path, session)) = self
            .vault
            .as_ref()
            .filter(|_| matches!(name, "vault_list" | "vault_use"))
        {
            let output = crate::vault::invoke(path, session, name, input, interactive_host()?)
                .await
                .ok_or_else(|| {
                    ToolError::new(
                        "Vault operation unavailable or denied. Check the target before retrying.",
                    )
                })?;
            return Ok(Some(ToolOutput::text(output)));
        }
        if name == "Skill" {
            if let Some(skill) = tools::host_skill_name(input) {
                let body = interactive_host()?
                    .load_skill(skill.to_owned())
                    .await
                    .map_err(ToolError::new)?;
                let output = tools::render_host_skill(input, body).map_err(ToolError::new)?;
                return Ok(Some(ToolOutput::text(output)));
            }
        }
        Ok(None)
    }

    async fn execute_registered(
        &self,
        tool_name: &str,
        input: &str,
        ctx: &runtime::ToolDispatchContext,
        operation: Option<runtime::background_tasks::ToolOperation>,
    ) -> Result<ToolOutput, ToolError> {
        // Accept the call under either spelling. A model names tools its own
        // way — `Bash`, `Edit`, `Grep` for `bash`, `edit_file`, `grep_search` —
        // and dispatch canonicalises before matching, so comparing only the raw
        // name rejected exactly the calls dispatch would have accepted: an
        // allow-listed run refused every tool call while, because the model then
        // explained itself politely, looking like it had simply chosen not to
        // act. Comparing only the canonical name is wrong too — the allow-list
        // parser stores the *spec* name, and not every spec has an alias. Either
        // spelling matching is what "this tool is allowed" means.
        self.check_allowed_tool(tool_name)?;
        let value = parse_tool_call_input(input)?;

        // Canonicalize ONCE; every intercept below matches the canonical name.
        // Matching the raw name is a recurring bug class here — a model
        // spelling `bash` as `Bash` silently lost its progress sink, and one
        // spelling `send` as `SendMessage` lost the nexus-A2A route and had its
        // cross-machine message written to a local file instead.
        let tool_name = tools::canonicalize_tool_name(tool_name);

        self.check_external_tool_dispatch(&tool_name, &value, ctx)?;

        if ctx.interview && tool_name == "AskUserQuestion" {
            return self.ask_in_interview(value, ctx).await;
        }
        if let Some(result) = self.execute_host_tool(&tool_name, &value, ctx).await? {
            return Ok(result);
        }
        if tool_name == "AskUserQuestion"
            && self
                .question_prompter
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_some()
        {
            return self
                .execute_ask_user_question(value, ctx)
                .await
                .map(ToolOutput::text);
        }
        // Intercept write_plan to ask the user (across the seam) how to
        // proceed. The confirmation crosses via `question_prompter` — the pump's
        // QuestionAdapter emits a QuestionRequest the renderer answers — so it
        // works on every renderer (REPL dialog, iocraft, ACP client) and on
        // Windows without raw stdin access. A renderer without interactive
        // input answers with no selection; that saves the draft without approval.
        if tool_name == "write_plan"
            && self
                .question_prompter
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_some()
        {
            return self.handle_write_plan(&value, ctx).await;
        }

        // Whatever the input says, only this answer of the user lets a request go.
        let waiver = self.ask_to_waive(&tool_name, &value, ctx).await?;

        let is_mcp_tool = self.tool_registry.has_runtime_tool(&tool_name);
        let output_name = tool_name.clone();
        let output = if tool_name == "ToolSearch" {
            self.execute_search_tool(value)
        } else {
            // Core filesystem tools and MCP clients perform blocking work. Keep
            // them off the turn's polling thread so Ctrl-C can win the runtime's
            // cancellation select while a slow search or remote server is active.
            let registry = self.tool_registry.clone();
            let mcp_state = self.mcp_state.clone();
            let mailbox = self.mailbox.clone();
            let abort_signal = self.abort_signal.clone();
            let mut ctx = ctx.clone();
            ctx.runtime_observation = self.runtime_observation.clone();
            ctx.waiver = waiver;
            let workspace = WorkspaceRootHandoff::capture();
            let work_operation = operation.clone();
            tokio::task::spawn_blocking(move || {
                let _operation = work_operation;
                let _workspace = workspace.enter();
                if abort_signal
                    .as_ref()
                    .is_some_and(runtime::HookAbortSignal::is_aborted)
                {
                    return Err(ToolError::new("tool cancelled before execution"));
                }
                // The session's mailbox rides along by value, so it lands on
                // whichever blocking thread took this call. A thread-local
                // captured on the turn's thread would not have: this closure
                // runs somewhere else, and `send` would quietly resolve to the
                // workspace inbox while the session was on nexus.
                let _mailbox = mailbox.map(runtime::mailbox::MailboxScope::enter);
                if tool_name == "bash" {
                    if let Some(sink) = ctx.progress_sink.clone() {
                        runtime::set_bash_progress_callback(bash_progress_forward(sink));
                    }
                }
                if is_mcp_tool {
                    if let Some(sink) = ctx.progress_sink.clone() {
                        runtime::set_mcp_progress_callback(mcp_progress_forward(sink));
                    }
                }

                // `send` has no arm here any more, and that is the fix.
                //
                // It used to branch on whether the host had wired an A2A sender
                // for the PROCESS — one destination when present, another when
                // absent — and the recipient was never consulted. Two decisions
                // that had to agree, with nothing making them: a session with
                // A2A on addressed a local sub-agent at
                // `/agents/<name>/chat-with-me`, a stream no ephemeral agent
                // has, while that sub-agent read `.sudocode-inbox/<name>.jsonl`
                // and heard nothing.
                //
                // The branch also picked between two different TOOLS. The A2A
                // arm was a two-field pipe; the registry's `send` validates the
                // recipient, broadcasts to `*`, carries a summary and the
                // structured kinds. Routing a local recipient through the
                // former silently dropped all of that.
                //
                // So `send` now goes where every other tool goes, and
                // `runtime::mailbox::sending_mailbox()` — the session's mailbox,
                // scoped onto this thread above — turns the recipient into a path. The
                // transport is a property of the session, the destination a
                // property of the name, and neither is a fork in the dispatcher.
                let result = if is_mcp_tool {
                    execute_runtime_tool_with_state(
                        mcp_state.as_ref(),
                        &tool_name,
                        value,
                        abort_signal.as_ref(),
                    )
                } else {
                    registry.execute_with_abort_and_context(
                        &tool_name,
                        &value,
                        abort_signal.as_ref(),
                        Some(&ctx),
                    )
                };
                runtime::clear_bash_progress_callback();
                runtime::clear_mcp_progress_callback();
                result
            })
            .await
            .map_err(|error| ToolError::new(format!("tool task join error: {error}")))?
        }?;
        let model = ctx
            .parent_assistant_message
            .as_ref()
            .and_then(|message| message.model.as_deref())
            .unwrap_or("");
        if is_mcp_tool {
            ToolOutput::from_mcp_result(output, model)
        } else {
            ToolOutput::from_dispatch(&output_name, output, model)
        }
    }

    fn submit_question(
        &self,
        request: &QuestionPromptRequest,
        ctx: &runtime::ToolDispatchContext,
    ) -> Result<Option<runtime::session_interactions::Interaction>, ToolError> {
        if ctx.interview {
            return Ok(None);
        }
        let Some(source) = question_source(ctx) else {
            return Ok(None);
        };
        let mut guard = self
            .question_prompter
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match guard.as_mut() {
            Some(prompter) => prompter
                .submit_question(&source, request)
                .map_err(ToolError::new),
            None => Ok(None),
        }
    }

    fn begin_question(
        &self,
        request: &QuestionPromptRequest,
        shown: Option<runtime::PromptShown>,
    ) -> Result<runtime::PromptReply<Result<Vec<runtime::QuestionPromptAnswer>, String>>, ToolError>
    {
        let mut guard = self
            .question_prompter
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let prompter = guard
            .as_mut()
            .ok_or_else(|| ToolError::new("question requires an interactive prompter"))?;
        Ok(prompter.begin_question(request, shown))
    }

    /// Ask the user to drop a request of the run, in every permission mode. The
    /// question blocks the call, because the answer is for the runtime and not
    /// for the model. `None` leaves it to the dispatch to refuse or repeat.
    async fn ask_to_waive(
        &self,
        tool_name: &str,
        input: &serde_json::Value,
        ctx: &runtime::ToolDispatchContext,
    ) -> Result<Option<Arc<runtime::collaboration::Waiver>>, ToolError> {
        let turn = ctx.task_turn.as_ref();
        let waives = tool_name == "handoff" && input["action"] == "waive";
        let turn = turn.filter(|_| waives);
        let Some(binding) = turn.and_then(|turn| turn.collaboration.as_ref()) else {
            return Ok(None);
        };
        let Some(question) = binding.waiver(input, ctx).map_err(ToolError::new)? else {
            return Ok(None);
        };
        let answers = match self.begin_question(question.request(), None) {
            Ok(reply) => reply.await,
            Err(error) => Err(error.to_string()),
        };
        let chosen = answers.as_ref().ok();
        chosen
            .and_then(|answers| question.answered(answers))
            .map(|waiver| Some(Arc::new(waiver)))
            .ok_or_else(|| ToolError::new(binding.not_waived(&question, &answers)))
    }

    async fn confirm_interview(
        &self,
        input: &str,
        ctx: &runtime::ToolDispatchContext,
    ) -> Result<ToolOutput, ToolError> {
        let args = parse_tool_call_input(input)?;
        let summary = args["summary"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ToolError::invalid_input("Present a consensus summary for confirmation")
            })?;
        let (action, label, decision) = match args["next"].as_str() {
            Some("plan")
                if ctx
                    .task_turn
                    .as_ref()
                    .is_some_and(|turn| turn.collaboration.is_some()) =>
            {
                return Err(ToolError::invalid_input(
                    "A running team has no plan review. Use next=implement to hand the agreed work to the team, or end with the summary.",
                ));
            }
            Some("plan") => ("plan", "Prepare a plan for review", Outcome::Plan),
            Some("implement") => (
                "implement",
                "Implement under session permissions",
                Outcome::Implement,
            ),
            _ => return Err(ToolError::invalid_input("Expected next=plan or implement")),
        };
        let request = QuestionPromptRequest {
            presentation: runtime::QuestionPresentation::Interview,
            title: Some("Interview summary".into()),
            description: Some(runtime::PromptText::Markdown(summary.into())),
            fields: vec![QuestionField {
                id: "handoff".into(),
                prompt: "How should we proceed?".into(),
                kind: QuestionKind::SingleSelect,
                required: false,
                allow_custom_input: false,
                custom_input_hint: None,
                options: vec![
                    QuestionOption {
                        label: "Stop with this summary".into(),
                        value: "stop".into(),
                        recommended: true,
                        description: Some("Keep the decisions in this conversation.".into()),
                    },
                    QuestionOption {
                        label: label.into(),
                        value: action.into(),
                        recommended: false,
                        description: None,
                    },
                ],
            }],
        };
        self.interview_question(&request, Some((action, decision, summary)), false)
            .await
    }

    async fn ask_in_interview(
        &self,
        value: serde_json::Value,
        ctx: &runtime::ToolDispatchContext,
    ) -> Result<ToolOutput, ToolError> {
        let invalid =
            |error: String| ToolError::invalid_input(runtime::interview::with_example(&error));
        let mut request = tools::parse_question_request(value).map_err(invalid)?;
        runtime::interview::prepare_question(&mut request).map_err(invalid)?;
        if let Some(draft) = &ctx.task_draft {
            if !draft.assignment.draftable() {
                return Ok(superseded_draft());
            }
            runtime::collaboration::check_question(&request.fields[0].prompt)
                .map_err(ToolError::invalid_input)?;
            request.fields[0].custom_input_hint = Some(format!(
                "type your own answer, or \"{SKIP_REST}\" to see the draft now"
            ));
        }
        let can_skip_rest = ctx.task_draft.is_some();
        self.interview_question(&request, None, can_skip_rest).await
    }

    async fn interview_question(
        &self,
        request: &QuestionPromptRequest,
        handoff: Option<(&str, Outcome, &str)>,
        can_skip_rest: bool,
    ) -> Result<ToolOutput, ToolError> {
        let (shown, on_shown) = tokio::sync::oneshot::channel();
        let wait = self.begin_question(request, Some(shown))?;
        let field = &request.fields[0];
        let identity = (field.id.trim().to_owned(), field.prompt.trim().to_owned());
        let (text, event) = match (
            runtime::interview::answer_in_time(wait, on_shown).await,
            handoff,
        ) {
            (None, _) => (
                serde_json::json!({"status":"timed_out"}).to_string(),
                Outcome::Stop(
                    "Interview timed out. Previous answers are in the conversation.".into(),
                ),
            ),
            (Some(Err(reason)), _) => (
                serde_json::json!({"status":"cancelled"}).to_string(),
                Outcome::Stop(format!("Interview cancelled. {reason}")),
            ),
            (Some(Ok(answers)), Some((action, decision, summary))) => {
                if matches!(answers.as_slice(), [answer] if answer.id == field.id && answer.value == action)
                {
                    (
                        format!("User confirmed the summary. Proceed with {action}."),
                        decision,
                    )
                } else {
                    (
                        "User stopped at the summary.".into(),
                        Outcome::Stop(summary.into()),
                    )
                }
            }
            (Some(Ok(answers)), None) if answers.is_empty() => (
                serde_json::json!({"status":"skipped","id":field.id,"answers":[]}).to_string(),
                Outcome::Skipped(identity),
            ),
            (Some(Ok(answers)), None)
                if can_skip_rest
                    && answers.iter().any(|answer| {
                        // An option with these words is an answer to this question.
                        let mut options = field.options.iter();
                        skips_rest(&answer.value) && options.all(|o| o.value != answer.value)
                    }) =>
            {
                (
                    serde_json::json!({"status":"skipped","id":field.id,"answers":[],"next":NO_MORE_QUESTIONS}).to_string(),
                    Outcome::SkippedRest(identity),
                )
            }
            (Some(Ok(answers)), None) => {
                if (field.kind == QuestionKind::SingleSelect && answers.len() != 1)
                    || answers
                        .iter()
                        .any(|answer| answer.id != field.id || answer.value.trim().is_empty())
                {
                    (
                        serde_json::json!({"status":"cancelled","error":"Invalid interview answer"})
                            .to_string(),
                        Outcome::Stop(
                            "Invalid interview answer. Previous answers are in the conversation."
                                .into(),
                        ),
                    )
                } else {
                    (
                        tools::question_result(request, &answers).map_err(ToolError::new)?,
                        Outcome::Answered(identity),
                    )
                }
            }
        };
        let mut output = ToolOutput::text(text);
        output.interview = Some(event);
        Ok(output)
    }

    async fn execute_ask_user_question(
        &self,
        value: serde_json::Value,
        ctx: &runtime::ToolDispatchContext,
    ) -> Result<String, ToolError> {
        let request = tools::parse_question_request(value).map_err(ToolError::invalid_input)?;
        if let Some(interaction) = self.submit_question(&request, ctx)? {
            return Ok(serde_json::json!({
                "status": "pending",
                "requestId": interaction.id,
                "revision": interaction.revision,
                "message": interaction.request.pending_message()
            })
            .to_string());
        }

        let answers = self
            .begin_question(&request, None)?
            .await
            .map_err(ToolError::new)?;
        tools::question_result(&request, &answers).map_err(ToolError::new)
    }

    /// Persist the complete document first, then approve the exact stored
    /// source. The renderer receives Markdown, never a separately composed plan.
    async fn handle_write_plan(
        &self,
        value: &serde_json::Value,
        ctx: &runtime::ToolDispatchContext,
    ) -> Result<ToolOutput, ToolError> {
        let saved = self.tool_registry.execute_with_abort_and_context(
            "write_plan",
            value,
            self.abort_signal.as_ref(),
            Some(ctx),
        )?;
        let plan = runtime::plan_store::read_plan(&self.tool_registry.fs_handle())
            .ok_or_else(|| ToolError::new("saved plan could not be read for approval"))?;
        let plan_file = runtime::plan_store::plan_file_path(&self.tool_registry.fs_handle())
            .map_err(ToolError::new)?
            .display()
            .to_string();

        // Ask the user how to proceed — ACROSS THE SEAM. The pump's
        // QuestionAdapter turns this into a QuestionRequest the renderer answers
        // (the REPL / iocraft / ACP each draw the dialog + read the choice their
        // own way), so it works on Windows too (no raw stdin read_line here).
        let draft: runtime::plan_store::PlanReviewResult =
            serde_json::from_str(&saved).map_err(|error| ToolError::new(error.to_string()))?;
        let task = match (&ctx.task_turn, draft.revision) {
            (Some(turn), Some(id)) => {
                Some(turn.store.plan_spec(&plan, id).map_err(ToolError::new)?)
            }
            _ => None,
        };
        let mut output = self
            .review_saved_plan(ctx, saved, plan, plan_file, draft.revision)
            .await?;
        if let Some(spec) = task {
            // Preserve inherited fields for replay after a later revision or clear.
            let mut result: serde_json::Value = serde_json::from_str(&output.text)
                .map_err(|error| ToolError::new(error.to_string()))?;
            result["taskSpec"] = serde_json::json!(spec);
            result["planRevision"] = serde_json::json!(draft.revision);
            output.text = result.to_string();
        }
        Ok(output)
    }

    async fn review_saved_plan(
        &self,
        ctx: &runtime::ToolDispatchContext,
        saved: String,
        plan: String,
        plan_file: String,
        revision: Option<runtime::goal::Revision>,
    ) -> Result<ToolOutput, ToolError> {
        let request = plan_review_request(&plan, &plan_file, revision, ctx.interview);
        if let Some(interaction) = self.submit_question(&request, ctx)? {
            return Ok(ToolOutput::text(
                serde_json::json!({
                    "ok": true,
                    "status": "draft_saved",
                    "planFile": plan_file,
                    "requestId": interaction.id,
                    "revision": interaction.revision,
                    "message": interaction.request.pending_message()
                })
                .to_string(),
            ));
        }

        let (shown, on_shown) = tokio::sync::oneshot::channel();
        let wait = self.begin_question(&request, Some(shown))?;
        let answers = if ctx.interview {
            match runtime::interview::answer_in_time(wait, on_shown).await {
                Some(Ok(answers)) if matches!(answers.as_slice(), [a] if a.id == "action" && !a.value.trim().is_empty()) => {
                    answers
                }
                response => {
                    let reason = match response {
                        None => "Plan review timed out.",
                        Some(Err(_)) => "Plan review cancelled.",
                        Some(Ok(_)) => "Invalid plan review answer.",
                    };
                    let mut output = ToolOutput::text(saved);
                    output.interview = Some(Outcome::Stop(format!("{reason} The draft is saved.")));
                    return Ok(output);
                }
            }
        } else {
            wait.await.map_err(ToolError::new)?
        };
        // No interactive answer is not approval. One-shot/pipe callers can
        // save a draft without inventing a human decision or blocking forever.
        let Some(answer) = answers.first() else {
            return Ok(ToolOutput::text(saved));
        };
        match answer.value.as_str() {
            "1" | "2" => {
                if runtime::plan_store::read_plan(&self.tool_registry.fs_handle()).as_deref()
                    != Some(plan.as_str())
                {
                    return Err(ToolError::new(
                        "The saved plan changed while approval was pending. Present the current plan with write_plan for review before executing.",
                    ));
                }
                if let (Some(turn), Some(revision)) = (&ctx.task_turn, revision) {
                    turn.approve(&plan, revision).map_err(ToolError::new)?;
                }
                if let Some(source) = question_source(ctx).filter(|_| ctx.interview) {
                    let mut guard = self
                        .question_prompter
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if let Some(prompter) = guard.as_mut() {
                        prompter
                            .record_plan_approval(&source, &request, &answers)
                            .map_err(ToolError::new)?;
                    }
                }
                // No echo of the plan: this result stays paired with its write_plan
                // call under both options (clearing context keeps the current
                // exchange), and that call's input already holds the plan, which
                // the check above proves is exactly what the user approved. A copy
                // here would only sit in context, twice, for the rest of the session.
                let mut output = plan_review_output(&runtime::plan_store::PlanReviewResult::new(
                    runtime::plan_store::PlanReviewStatus::Approved,
                    plan_file,
                    "The user APPROVED the plan in this write_plan call. Implement it now."
                        .to_string(),
                ))?;
                if answer.value == "1" {
                    output.context_action = Some(ToolContextAction::RestartFromCurrentExchange);
                }
                Ok(output)
            }
            "4" => plan_review_output(&runtime::plan_store::PlanReviewResult::new(
                runtime::plan_store::PlanReviewStatus::Cancelled,
                plan_file,
                "User chose to exit plan mode without executing. The plan is saved; wait for further instructions.".into(),
            )),
            // "3" (Keep planning) or any free-text answer is treated as a comment:
            // feed it back so the model revises the plan and calls write_plan again.
            other => {
                let feedback = if other == "3" || other.trim().is_empty() {
                    "User chose to keep planning. Ask what to change, then revise the plan and call write_plan again.".to_string()
                } else {
                    format!(
                        "User feedback on the plan: {other}\nRevise the plan accordingly and call write_plan again."
                    )
                };
                let mut result = runtime::plan_store::PlanReviewResult::new(
                    runtime::plan_store::PlanReviewStatus::RevisionRequested,
                    plan_file,
                    feedback,
                );
                if other != "3" && !other.trim().is_empty() {
                    result.feedback = Some(other.to_owned());
                }
                plan_review_output(&result)
            }
        }
    }
}

fn save_task_draft(draft: &TaskDraft, input: &str) -> Result<ToolOutput, ToolError> {
    let input = parse_tool_call_input(input)?;
    let saved = draft.assignment.draft(&input, &draft.open);
    let Some(view) = saved.map_err(ToolError::invalid_input)? else {
        return Ok(superseded_draft());
    };
    let mut output = ToolOutput::text(
        "The draft is saved and shown to the user, who decides whether it starts.".into(),
    );
    output.interview = Some(Outcome::Drafted(view));
    Ok(output)
}

/// End an interview whose assignment the user stopped or changed.
fn superseded_draft() -> ToolOutput {
    let mut output = ToolOutput::text(
        "Refused. The user stopped or changed this assignment after the interview began.".into(),
    );
    output.interview = Some(Outcome::Stop("Interview ended.".into()));
    output
}

/// Identifies the tool call that asked, for session-owned interactions.
fn question_source(ctx: &runtime::ToolDispatchContext) -> Option<String> {
    let call_id = ctx.tool_use_id.as_deref()?;
    let parent_id = ctx
        .parent_assistant_message
        .as_ref()
        .and_then(|message| message.history.as_ref())
        .map(|identity| identity.id.as_str());
    Some(runtime::session_history::tool_source_key(
        parent_id, call_id,
    ))
}

fn plan_review_request(
    plan: &str,
    plan_file: &str,
    revision: Option<runtime::goal::Revision>,
    interview: bool,
) -> QuestionPromptRequest {
    QuestionPromptRequest {
        presentation: runtime::QuestionPresentation::PlanReview {
            plan_file: plan_file.to_owned(),
            interview,
            revision,
        },
        title: Some("Choose an action".to_string()),
        description: Some(runtime::PromptText::Markdown(plan.into())),
        fields: vec![QuestionField {
            id: "action".to_string(),
            prompt: "Choose an action".to_string(),
            kind: QuestionKind::SingleSelect,
            required: true,
            allow_custom_input: true,
            custom_input_hint: Some("type a comment to revise the plan".to_string()),
            options: vec![
                QuestionOption {
                    label: "Clear context & execute plan".to_string(),
                    value: "1".to_string(),
                    description: None,
                    recommended: true,
                },
                QuestionOption {
                    label: "Keep context & execute".to_string(),
                    value: "2".to_string(),
                    description: None,
                    recommended: false,
                },
                QuestionOption {
                    label: "Keep planning (provide feedback)".to_string(),
                    value: "3".to_string(),
                    description: None,
                    recommended: false,
                },
                QuestionOption {
                    label: "Exit plan (don't execute)".to_string(),
                    value: "4".to_string(),
                    description: None,
                    recommended: false,
                },
            ],
        }],
    }
}

fn plan_review_output(
    result: &runtime::plan_store::PlanReviewResult,
) -> Result<ToolOutput, ToolError> {
    let mut output = ToolOutput::text(
        serde_json::to_string_pretty(result).map_err(|error| ToolError::new(error.to_string()))?,
    );
    output.interview = match result.status {
        runtime::plan_store::PlanReviewStatus::Approved => Some(Outcome::Implement),
        runtime::plan_store::PlanReviewStatus::Cancelled => Some(Outcome::Stop(
            "Plan review cancelled. The draft is saved.".into(),
        )),
        _ => None,
    };
    Ok(output)
}

/// Build a `bash` progress callback that forwards STRUCTURED progress to a seam
/// [`runtime::ProgressSink`] instead of drawing it — the renderer above the seam
/// formats and prints it. Preserves the empty-output filter of the legacy
/// terminal callback so live-progress output stays byte-identical.
fn bash_progress_forward(sink: runtime::ProgressSink) -> runtime::BashProgressCallback {
    Box::new(move |progress: runtime::BashProgress<'_>| {
        let trimmed = progress.output.trim_end();
        if trimmed.is_empty() {
            return;
        }
        let last_line = trimmed.lines().next_back().unwrap_or("").to_string();
        sink.emit(runtime::ToolProgressEvent::Bash {
            last_line,
            total_lines: progress.total_lines,
            total_bytes: progress.total_bytes,
        });
    })
}

/// Build an MCP progress callback that forwards STRUCTURED progress to a seam
/// [`runtime::ProgressSink`].
fn mcp_progress_forward(sink: runtime::ProgressSink) -> runtime::McpProgressCallback {
    Box::new(move |progress: runtime::McpProgressNotification| {
        sink.emit(runtime::ToolProgressEvent::Mcp {
            message: progress.message,
            progress: progress.progress,
            total: progress.total,
        });
    })
}

/// `memory` decides whether writes under the session's memory directory are
/// auto-allowed. A session with memory switched off does not get that
/// standing permission: memory-off means the session neither reads nor
/// writes memory, and leaving the allow-rules in would make "does not write"
/// depend on the model never trying.
pub fn permission_policy(
    mode: PermissionMode,
    feature_config: &runtime::RuntimeFeatureConfig,
    tool_registry: &GlobalToolRegistry,
    cwd: &std::path::Path,
    memory: runtime::memory::MemoryMode,
) -> Result<PermissionPolicy, String> {
    let base = PermissionPolicy::new(mode)
        .with_permission_rules(feature_config.permission_rules())
        .with_tool_requirement(FINISH, PermissionMode::ReadOnly)
        .with_tool_requirement(DRAFT, PermissionMode::ReadOnly);
    let base = if crate::vault_available() && tool_registry.has_runtime_tool("vault_use") {
        base.with_executor_review("vault_use")
    } else {
        base
    };
    let base = if memory.is_enabled() {
        let context = runtime::memory::MemoryContext::resolve(
            None,
            Some(cwd),
            None,
            runtime::memory::MemoryPromptVariant::Compact,
        );
        let base = base.with_memory_allow_rules(context.memory_dir());
        match context.global_memory_dir.as_deref() {
            Some(global) => base.with_memory_allow_rules(global),
            None => base,
        }
    } else {
        base
    };
    Ok(tool_registry.permission_specs(None)?.into_iter().fold(
        base,
        |policy, (name, required_permission)| {
            policy.with_tool_requirement(name, required_permission)
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::parse_tool_call_input;
    use serde_json::json;

    #[test]
    fn empty_or_null_arguments_normalize_to_empty_object() {
        // No-argument tool calls stream an empty arguments string (the
        // openai-completions wire form) or the literal `null`. Both must
        // dispatch as `{}` so no-arg tools (Sleep, ToolSearch, …)
        // deserialize into their empty input structs instead of being rejected
        // with "invalid tool input JSON" before dispatch.
        for raw in ["", "   ", "\n\t", "null", "  null  "] {
            assert_eq!(
                parse_tool_call_input(raw).expect("no-arg input must parse"),
                json!({}),
                "input {raw:?} should normalize to an empty object",
            );
        }
    }

    #[test]
    fn well_formed_arguments_pass_through_unchanged() {
        assert_eq!(
            parse_tool_call_input(r#"{"path":"a.txt","limit":5}"#).unwrap(),
            json!({ "path": "a.txt", "limit": 5 }),
        );
    }

    #[test]
    fn genuinely_malformed_json_still_errors() {
        assert!(parse_tool_call_input("{ not json").is_err());
        assert!(parse_tool_call_input("[1, 2").is_err());
    }
}
