//! Depth-1 local helper management for top-level workers (`add`, `status`, `kill`).
use super::launch::{start_ready, Starter};
use super::{
    await_member_end, has_active_child_tasks, model, optional, parse_rel_paths,
    request_stop_for_pids, Assignment, FsBackend, NewMember, PermissionMode, ToolDispatchContext,
    ToolSpec, KILL_WAIT,
};
use runtime::collaboration::field;
use serde_json::{json, Value};
use std::sync::Arc;

const HELPER_ROLE_MODE: PermissionMode = PermissionMode::DangerFullAccess;

pub(super) fn spec() -> ToolSpec {
    ToolSpec {
        name: "helper",
        description: "Add, inspect, or kill a depth-1 local helper worker on your delegated files (max 4 active helpers per worker). `add` creates the helper and sends it an automatic handoff request (`parent -> helper`). You regain write access to its files after it finishes or is killed.",
        input_schema: json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["add", "status", "kill"]
                },
                "name": {
                    "type": "string",
                    "description": "Helper name (`add`, `kill`, or optional filter for `status`)."
                },
                "brief": {
                    "type": "string",
                    "description": "Self-contained subtask instructions for `add`."
                },
                "files": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Workspace-relative subset of your delegated files owned exclusively by this helper while active."
                },
                "model": {
                    "type": "string",
                    "description": "Optional model name (`inherit` uses the coordinator model)."
                }
            },
            "required": ["action"],
            "additionalProperties": false
        }),
        required_permission: PermissionMode::ReadOnly,
    }
}

pub(super) fn run(
    assignment: &Assignment,
    input: &Value,
    ctx: &ToolDispatchContext,
    fs: &Arc<dyn FsBackend>,
) -> Result<String, String> {
    match field(input, "action")? {
        "add" => add(assignment, input, ctx, fs),
        "status" => {
            let target = optional::<Option<String>>(input, "name")?
                .flatten()
                .map(|raw| raw.trim().trim_start_matches('@').to_owned())
                .filter(|name| !name.is_empty());
            assignment
                .binding
                .helper_status(&assignment.pid, target.as_deref())
        }
        "kill" => kill(assignment, input, ctx),
        _ => Err("Expected action add, status or kill".into()),
    }
}

fn effective_helper_permission(parent_mode: Option<PermissionMode>) -> PermissionMode {
    let base = parent_mode.unwrap_or(PermissionMode::WorkspaceWrite);
    if base == PermissionMode::Prompt {
        base
    } else {
        base.lower(HELPER_ROLE_MODE)
            .unwrap_or(PermissionMode::ReadOnly)
    }
}

fn add(
    assignment: &Assignment,
    input: &Value,
    ctx: &ToolDispatchContext,
    fs: &Arc<dyn FsBackend>,
) -> Result<String, String> {
    let name = field(input, "name")?.to_owned();
    let brief = field(input, "brief")?.to_owned();
    let files = parse_rel_paths(input, "files")?;
    let binding = &assignment.binding;
    let chosen_model = model::asked(binding, input)?;
    let route_ctx = if ctx.parent_assistant_message.is_some() {
        ctx
    } else {
        &assignment.route.settings
    };
    let route = if let Some(asked) = chosen_model.as_deref() {
        Some(model::check(binding, asked, route_ctx, fs)?)
    } else {
        let inherited = model::effective_route(None, route_ctx, fs)?;
        binding.check_quota(&inherited)?;
        None
    };
    let spec = NewMember {
        name: name.clone(),
        role: "worker".into(),
        brief,
        files,
        depends_on: Vec::new(),
        required: true,
        model: chosen_model,
    };
    let helper_perm = effective_helper_permission(ctx.parent_permission_mode);
    assignment
        .route
        .outside_turn(Some(helper_perm))
        .map_err(str::to_owned)?;
    let grant = binding.helper_add(
        &assignment.pid,
        &spec,
        route.as_ref(),
        Some(helper_perm),
        ctx,
    )?;
    let starter = Starter::Member(assignment, Some(helper_perm));
    let outcome = start_ready(binding, &starter, fs);
    if let Some(error) = outcome.failure(&name) {
        let _ = binding.helper_rollback(&assignment.pid, &name, &grant);
        return Err(error.to_owned());
    }
    if let Some(host_error) = outcome.host {
        let _ = binding.helper_rollback(&assignment.pid, &name, &grant);
        return Err(host_error.to_owned());
    }
    let mut description = serde_json::from_str::<Value>(&binding.describe(&name)?.to_string())
        .unwrap_or_else(|_| json!({ "member": name }));
    description["request_id"] = json!(grant.request_id);
    Ok(description.to_string())
}

fn kill(
    assignment: &Assignment,
    input: &Value,
    ctx: &ToolDispatchContext,
) -> Result<String, String> {
    let name = field(input, "name")?;
    let binding = &assignment.binding;
    let tasks = assignment
        .route
        .settings
        .background_tasks
        .clone()
        .or_else(|| ctx.background_tasks.clone());
    let pids = binding.helper_agent_ids(&assignment.pid, name)?;
    let agents = super::super::global_agent_registry();
    let live = has_active_child_tasks(tasks.as_ref(), &pids)
        || pids
            .iter()
            .any(|pid| !agents.await_end(pid, Some(std::time::Duration::ZERO)));
    let stopping = live && binding.set_member_stopping(name, true)?;
    let mut summary: Value = match binding.helper_kill(&assignment.pid, name) {
        Ok(text) => serde_json::from_str(&text).unwrap_or_else(|_| json!({ "name": name })),
        Err(error) => {
            if live && !stopping {
                let _ = binding.set_member_stopping(name, false);
            }
            return Err(error);
        }
    };
    let latest = pids.last().cloned().unwrap_or_default();
    let deadline = std::time::Instant::now() + KILL_WAIT;
    request_stop_for_pids(tasks.as_ref(), &pids);
    for pid in &pids {
        let _ = super::super::abort_registered_agent(pid);
    }
    if await_member_end(tasks.as_ref(), &pids, Some(deadline)) {
        if !latest.is_empty() {
            let _ = binding.member_stopped(&latest);
        }
        binding.call_for_results(tasks.as_ref());
        return Ok(summary.to_string());
    }
    let binding = binding.clone();
    std::thread::spawn(move || {
        while !await_member_end(tasks.as_ref(), &pids, None) {}
        if !latest.is_empty() {
            let _ = binding.member_stopped(&latest);
        }
        binding.call_for_results(tasks.as_ref());
    });
    summary["stopping"] = json!(true);
    Ok(summary.to_string())
}
