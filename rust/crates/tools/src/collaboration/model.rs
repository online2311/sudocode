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
) -> Result<(), String> {
    binding.check_quota(&available(model, ctx, fs)?)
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
    if let Some(model) = &model {
        check(binding, model, ctx, fs)?;
    }
    let applies = binding.change_model(name, model.as_deref())?;
    let mut member = binding.describe(name)?;
    member["applies"] = json!(applies);
    Ok(member.to_string())
}

/// Limit which models answer this job, and record what it learns about them.
pub(super) fn assign(binding: &Binding, job: &mut AgentJob, chosen: bool) -> Result<(), String> {
    // The primary model of the fallback settings would replace the model that
    // this member was given, and a chosen one has no substitute at all.
    let fallbacks = if chosen {
        Vec::new()
    } else {
        job.fallback_config.fallbacks().to_vec()
    };
    job.fallback_config = ProviderFallbackConfig::new(None, fallbacks);
    let run = binding.clone();
    lock_routes(&job.routes).on_quota = Some(Box::new(move |route, has_quota| {
        // A run that stopped meanwhile gives nobody a model.
        if let Err(error) = run.record_quota(route, has_quota) {
            tracing::warn!(model = route.model, has_quota, %error, "could not save the quota of a model");
        }
    }));
    let manifest = &job.manifest;
    match &manifest.model {
        Some(model) if !chosen => binding.record_inherited_model(&manifest.agent_id, model),
        _ => Ok(()),
    }
}
