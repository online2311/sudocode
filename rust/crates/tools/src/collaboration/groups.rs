//! Coordinator `add` (`count`/`shards`), `wake`, and `kill` dispatch for
//! numbered worker groups (C31).
use super::{field, kill_member, launch, model, optional, parse_rel_paths, wake};
use super::{Arc, Binding, FsBackend, ToolDispatchContext};
use runtime::collaboration::{chosen_model, GroupShard, NewMember};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

/// Parse homogeneous (`count`) or heterogeneous (`shards`) group creation inputs
/// and run per-shard launches, withdrawing failed shards on partial failure so
/// an identical retry only starts the missing/failed shards.
pub(super) fn add_group(
    binding: &Binding,
    input: &Value,
    ctx: &ToolDispatchContext,
    fs: &Arc<dyn FsBackend>,
) -> Result<String, String> {
    let base_name = field(input, "name")?;
    let role = input["role"].as_str().unwrap_or("worker");
    if role != "worker" {
        return Err("Numbered groups only support the worker role. Nothing was saved.".into());
    }
    let top_brief = optional::<Option<String>>(input, "brief")?
        .flatten()
        .filter(|b| !b.is_empty());
    let top_channel = optional::<Option<String>>(input, "channel")?.flatten();
    let (homogeneous, shards) = parse_group_shards(
        input,
        base_name,
        top_brief.as_deref(),
        top_channel.as_deref(),
    )?;

    let group_brief = top_brief.as_deref().unwrap_or("");
    let enqueue = binding.enqueue_group(
        base_name,
        group_brief,
        top_channel.as_deref(),
        homogeneous,
        &shards,
    )?;
    launch_group_shards(binding, base_name, enqueue, ctx, fs)
}

fn parse_group_shards(
    input: &Value,
    base_name: &str,
    top_brief: Option<&str>,
    top_channel: Option<&str>,
) -> Result<(bool, Vec<GroupShard>), String> {
    let count = optional::<Option<u64>>(input, "count")?.flatten();
    let shards_raw = optional::<Option<Vec<Value>>>(input, "shards")?.flatten();
    if count.is_some() && shards_raw.is_some() {
        return Err("`count` and `shards` cannot be used together. Nothing was saved.".into());
    }
    let top_files = parse_rel_paths(input, "files")?;
    let top_deps: Vec<String> = optional(input, "depends_on")?.unwrap_or_default();
    let top_required = optional::<bool>(input, "required")?.unwrap_or(true);
    let top_model = optional::<Option<String>>(input, "model")?
        .flatten()
        .filter(|m| !m.trim().is_empty())
        .and_then(|m| chosen_model(&m));

    if let Some(n) = count {
        if !(1..=32).contains(&n) {
            return Err("Expected `count` between 1 and 32. Nothing was saved.".into());
        }
        let brief = top_brief.ok_or("Expected brief")?;
        let n = usize::try_from(n).unwrap_or(32);
        let shards = (1..=n)
            .map(|i| GroupShard {
                member: NewMember {
                    name: format!("{base_name}-{i}"),
                    role: "worker".into(),
                    brief: brief.to_owned(),
                    files: top_files.clone(),
                    depends_on: top_deps.clone(),
                    required: top_required,
                    model: top_model.clone(),
                },
                channel: top_channel.map(str::to_owned),
            })
            .collect();
        return Ok((true, shards));
    }

    let items = shards_raw.ok_or("Expected `count` or `shards` for numbered group add")?;
    if items.is_empty() || items.len() > 32 {
        return Err("Expected between 1 and 32 entries in `shards`. Nothing was saved.".into());
    }
    if items.len() > 1 && !top_files.is_empty() {
        return Err(
            "Specify `files` per shard inside `shards` rather than at top level. Nothing was saved."
                .into(),
        );
    }
    let mut shards = Vec::with_capacity(items.len());
    for (idx, item) in items.iter().enumerate() {
        shards.push(parse_one_shard(
            base_name,
            idx,
            item,
            items.len() == 1,
            top_brief,
            top_channel,
            &top_files,
            &top_deps,
            top_required,
            top_model.as_deref(),
        )?);
    }
    Ok((false, shards))
}

#[allow(clippy::too_many_arguments)]
fn parse_one_shard(
    base_name: &str,
    idx: usize,
    item: &Value,
    inherit_top_files: bool,
    top_brief: Option<&str>,
    top_channel: Option<&str>,
    top_files: &[String],
    top_deps: &[String],
    top_required: bool,
    top_model: Option<&str>,
) -> Result<GroupShard, String> {
    let Some(obj) = item.as_object() else {
        return Err(format!(
            "Expected an object in shards[{idx}]. Nothing was saved."
        ));
    };
    for key in obj.keys() {
        if !matches!(
            key.as_str(),
            "brief" | "files" | "depends_on" | "required" | "model" | "channel"
        ) {
            return Err(format!(
                "Unknown field `{key}` in shards[{idx}]. Nothing was saved."
            ));
        }
    }
    let shard_name = format!("{base_name}-{}", idx + 1);
    let brief = optional::<Option<String>>(item, "brief")?
        .flatten()
        .filter(|b| !b.is_empty())
        .or_else(|| top_brief.map(str::to_owned))
        .ok_or_else(|| format!("Expected brief for shard {shard_name}"))?;
    let files = if item.get("files").is_some_and(|v| !v.is_null()) {
        parse_rel_paths(item, "files")?
    } else if inherit_top_files {
        top_files.to_vec()
    } else {
        Vec::new()
    };
    let depends_on = if item.get("depends_on").is_some_and(|v| !v.is_null()) {
        optional(item, "depends_on")?.unwrap_or_default()
    } else {
        top_deps.to_vec()
    };
    let required = optional(item, "required")?.unwrap_or(top_required);
    let model = if item.get("model").is_some_and(|v| !v.is_null()) {
        optional::<Option<String>>(item, "model")?
            .flatten()
            .filter(|m| !m.trim().is_empty())
            .and_then(|m| chosen_model(&m))
    } else {
        top_model.map(str::to_owned)
    };
    let channel = if item.get("channel").is_some_and(|v| !v.is_null()) {
        optional::<Option<String>>(item, "channel")?.flatten()
    } else {
        top_channel.map(str::to_owned)
    };
    Ok(GroupShard {
        member: NewMember {
            name: shard_name,
            role: "worker".into(),
            brief,
            files,
            depends_on,
            required,
            model,
        },
        channel,
    })
}

fn launch_group_shards(
    binding: &Binding,
    base_name: &str,
    enqueue: runtime::collaboration::GroupEnqueue,
    ctx: &ToolDispatchContext,
    fs: &Arc<dyn FsBackend>,
) -> Result<String, String> {
    let mut by_name: BTreeMap<String, Value> = enqueue.existing.into_iter().collect();
    let existing_count = by_name.len();
    let mut succeeded = 0usize;
    let mut first_error: Option<String> = None;
    let mut failed_shards = BTreeSet::new();

    for name in enqueue.to_start {
        let member = binding.assignment(&name)?;
        if let Some(dep) = member
            .depends_on
            .iter()
            .find(|dep| failed_shards.contains(dep.as_str()))
        {
            let error = format!("Upstream shard {dep} failed to launch");
            let _ = binding.withdraw(&name);
            failed_shards.insert(name.clone());
            if first_error.is_none() {
                first_error = Some(error.clone());
            }
            by_name.insert(
                name.clone(),
                json!({"member": name, "status": "failed", "error": error}),
            );
            continue;
        }
        let attempt = (|| -> Result<String, String> {
            let route = member
                .model
                .as_deref()
                .map(|m| model::check(binding, m, ctx, fs))
                .transpose()?;
            launch::preflight(&member, ctx, fs)?;
            if let Some(route) = &route {
                binding.set_model_route(&name, Some(route))?;
            }
            wake(binding, &name, ctx, fs)
        })();
        match attempt {
            Ok(desc) => {
                succeeded += 1;
                let mut value =
                    serde_json::from_str(&desc).unwrap_or_else(|_| json!({"member": name}));
                if let Some(obj) = value.as_object_mut() {
                    obj.entry("member").or_insert_with(|| json!(name));
                }
                by_name.insert(name, value);
            }
            Err(error) => {
                let _ = binding.withdraw(&name);
                failed_shards.insert(name.clone());
                if first_error.is_none() {
                    first_error = Some(error.clone());
                }
                by_name.insert(
                    name.clone(),
                    json!({"member": name, "status": "failed", "error": error}),
                );
            }
        }
    }

    if existing_count == 0 && succeeded == 0 {
        let _ = binding.withdraw_group_if_empty(base_name);
        return Err(first_error.unwrap_or_else(|| format!("Could not add group {base_name}")));
    }

    let members: Vec<Value> = enqueue
        .order
        .into_iter()
        .filter_map(|name| by_name.remove(&name))
        .collect();
    Ok(json!({
        "group": base_name,
        "partial": first_error.is_some(),
        "members": members,
    })
    .to_string())
}

/// Wake every ready/pending member of numbered group `name`.
pub(super) fn wake_group(
    binding: &Binding,
    name: &str,
    members: &[String],
    ctx: &ToolDispatchContext,
    fs: &Arc<dyn FsBackend>,
) -> Result<String, String> {
    let mut results = Vec::with_capacity(members.len());
    for member_name in members {
        if binding.describe_if_present(member_name)?.is_none() {
            results.push(json!({"member": member_name, "status": "not_started"}));
            continue;
        }
        match wake(binding, member_name, ctx, fs) {
            Ok(desc) => {
                let mut value = serde_json::from_str(&desc)
                    .unwrap_or_else(|_| json!({"member": member_name, "result": desc}));
                if let Some(obj) = value.as_object_mut() {
                    obj.entry("member").or_insert_with(|| json!(member_name));
                }
                results.push(value);
            }
            Err(error) => {
                results.push(json!({"member": member_name, "status": "failed", "error": error}));
            }
        }
    }
    Ok(json!({"group": name, "members": results}).to_string())
}

/// Retire all non-killed members of numbered group `name`.
pub(super) fn kill_group(
    binding: &Binding,
    name: &str,
    members: &[String],
    ctx: &ToolDispatchContext,
    fs: &Arc<dyn FsBackend>,
) -> Result<String, String> {
    binding.check_retire_group(members)?;
    let mut results = Vec::with_capacity(members.len());
    for member_name in members {
        let Some(current) = binding.describe_if_present(member_name)? else {
            results.push(json!({"member": member_name, "status": "not_started"}));
            continue;
        };
        if current["status"] == "killed" {
            results
                .push(json!({"member": member_name, "status": "killed", "already_killed": true}));
            continue;
        }
        let message = kill_member(binding, member_name, ctx, fs)?;
        let updated = binding.describe(member_name)?;
        results.push(json!({
            "member": member_name,
            "status": updated["status"],
            "message": message,
        }));
    }
    Ok(json!({"group": name, "members": results}).to_string())
}
