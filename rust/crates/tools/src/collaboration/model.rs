//! The model that the user chose for a member. Nothing else may answer it.
use super::super::{agent_model_route, lock_routes};
use super::{
    chosen_model, field, optional, AgentJob, Arc, Binding, FsBackend, ToolDispatchContext, Value,
};
use runtime::{collaboration::shown_name, ModelRoute, ProviderFallbackConfig};
use serde_json::json;

/// The model for the member that `input` adds. One that exists keeps its own
/// unless `input` names another.
pub(super) fn asked(binding: &Binding, input: &Value) -> Result<Option<String>, String> {
    let asked: Option<String> = optional(input, "model")?;
    if let Some(model) = asked.filter(|model| !model.trim().is_empty()) {
        return Ok(chosen_model(&model));
    }
    let existing = binding.assignment(field(input, "name")?);
    Ok(existing.ok().and_then(|member| member.model))
}

/// Why no agent can ask `model`, before anything starts.
pub(super) fn available(
    model: &str,
    ctx: &ToolDispatchContext,
    fs: &Arc<dyn FsBackend>,
) -> Result<ModelRoute, String> {
    if model.len() > 256 {
        return Err("The model name exceeds 256 bytes".into());
    }
    agent_model_route(model, ctx, fs)
        .map_err(|error| format!("Model {} is not available: {error}", shown_name(model)))
}

/// Why `model` cannot be given to a member now.
pub(super) fn check(
    binding: &Binding,
    model: &str,
    ctx: &ToolDispatchContext,
    fs: &Arc<dyn FsBackend>,
) -> Result<ModelRoute, String> {
    let route = available(model, ctx, fs)?;
    binding.check_quota(&route)?;
    Ok(route)
}

/// Resolve the effective model route for `choice` (`None` inherits the
/// coordinator's current model).
pub(super) fn effective_route(
    choice: Option<&str>,
    ctx: &ToolDispatchContext,
    fs: &Arc<dyn FsBackend>,
) -> Result<ModelRoute, String> {
    let model = super::super::resolve_agent_model(choice, Some(ctx))?;
    available(&model, ctx, fs)
}

/// Warning text to inject into a member's start prompt when stored Codex usage
/// for `route` has reached 90%, or `None` when below threshold / unknown.
pub(super) fn quota_warning(
    binding: &Binding,
    route: &ModelRoute,
) -> Result<Option<String>, String> {
    let Some(usage) = binding.quota_usage(route)? else {
        return Ok(None);
    };
    if !usage.warns() {
        return Ok(None);
    }
    Ok(Some(format!(
        "\n\nQuota warning for model {} ({usage}): usage is at or above 90%. Wrap up concisely and checkpoint or report your work before quota is exhausted.",
        shown_name(&route.model)
    )))
}

/// Give a worker another model for its next start or return.
pub(super) fn change(
    binding: &Binding,
    input: &Value,
    ctx: &ToolDispatchContext,
    fs: &Arc<dyn FsBackend>,
) -> Result<String, String> {
    let name = field(input, "name")?;
    let model = chosen_model(field(input, "model")?);
    binding.check_model_change(name)?;
    let route = model
        .as_deref()
        .map(|model| check(binding, model, ctx, fs))
        .transpose()?;
    let applies = binding.change_model_with_route(name, model.as_deref(), route.as_ref())?;
    let mut member = binding.describe(name)?;
    member["applies"] = json!(applies);
    Ok(member.to_string())
}

/// Limit which models answer this job, and record what it learns about them.
pub(super) fn assign(
    binding: &Binding,
    job: &mut AgentJob,
    chosen: bool,
    route: Option<&ModelRoute>,
) -> Result<(), String> {
    // The primary model of the fallback settings would replace the model that
    // this member was given, and a chosen one has no substitute at all.
    let fallbacks = if chosen {
        Vec::new()
    } else {
        job.fallback_config.fallbacks().to_vec()
    };
    job.fallback_config = ProviderFallbackConfig::new(None, fallbacks);
    let mut routes = lock_routes(&job.routes);
    let run = binding.clone();
    routes.on_quota_epoch = Some(Box::new(move || run.quota_epoch().unwrap_or(0)));
    let run = binding.clone();
    routes.can_clear_exhausted = Some(Box::new(move |route, epoch| {
        run.can_clear_exhausted(route, epoch).unwrap_or(false)
    }));
    let run = binding.clone();
    routes.on_quota = Some(Box::new(move |route, has_quota, usage, epoch| {
        // A run that stopped meanwhile gives nobody a model.
        if let Err(error) = run.record_quota_at(route, has_quota, usage, epoch) {
            tracing::warn!(model = route.model, has_quota, %error, "could not save the quota of a model");
        }
    }));
    let run = binding.clone();
    let pid = job.manifest.agent_id.clone();
    routes.on_route_serving = Some(Box::new(move |route| {
        let _ = run.record_model_route(&pid, route);
    }));
    drop(routes);
    let manifest = &job.manifest;
    if let Some(route) = route {
        binding.record_model_route(&manifest.agent_id, route)?;
    }
    match &manifest.model {
        Some(model) if !chosen => binding.record_inherited_model(&manifest.agent_id, model),
        _ => Ok(()),
    }
}
