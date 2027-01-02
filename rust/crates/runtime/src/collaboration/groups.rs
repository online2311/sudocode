//! Numbered worker groups (`count` / `shards`) and mention resolution order
//! (C31, C14 remaining rules).
use super::channels::MAIN;
use super::reader::COORDINATOR;
use super::{check_assignment, valid_name, Binding, Member, Mode, NewMember, Run};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::fmt::Write as _;

/// Maximum shards in one numbered group (bounded by the 32-member capacity).
const MAX_SHARDS: usize = 32;

/// Input specification for one `<group>-<i>` shard.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GroupShard {
    pub member: NewMember,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
}

/// Persisted numbered group metadata on [`Run`].
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Group {
    #[serde(default)]
    pub(super) brief: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) channel: Option<String>,
    #[serde(default)]
    pub(super) homogeneous: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) brief_keys: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) members: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) shards: Vec<GroupShard>,
}

/// Outcome of atomically registering or retrying a numbered group in [`Run`].
pub struct GroupEnqueue {
    pub to_start: Vec<String>,
    pub existing: Vec<(String, Value)>,
    pub order: Vec<String>,
}

/// Result of resolving `@<target>` against members, reserved targets, and groups.
pub(super) enum MentionMatch<'a> {
    Coordinator,
    All,
    Member {
        name: &'a str,
        active: bool,
        role: &'a str,
    },
    Group {
        members: Vec<&'a str>,
    },
    Ambiguous(Vec<&'a str>),
    Unmatched,
}

impl Run {
    /// Resolve `@<target>` with precedence:
    /// 1. Exact member name (case-sensitive) — including retired members so they
    ///    never fall through to a same-named group.
    /// 2. Reserved `@all` / `@coordinator`.
    /// 3. Case-insensitive unique member name (if >1, report ambiguity).
    /// 4. Registered numbered group (`Run.groups`, exact then case-insensitive unique).
    pub(super) fn resolve_mention(&self, target: &str) -> MentionMatch<'_> {
        if let Some((name, member)) = self.members.get_key_value(target) {
            return MentionMatch::Member {
                name,
                active: member.status != "killed",
                role: &member.role,
            };
        }
        if target == "all" {
            return MentionMatch::All;
        }
        if target == COORDINATOR {
            return MentionMatch::Coordinator;
        }
        let ci_members: Vec<(&String, &Member)> = self
            .members
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case(target))
            .collect();
        if ci_members.len() > 1 {
            return MentionMatch::Ambiguous(
                ci_members.into_iter().map(|(n, _)| n.as_str()).collect(),
            );
        }
        if let Some(&(name, member)) = ci_members.first() {
            return MentionMatch::Member {
                name,
                active: member.status != "killed",
                role: &member.role,
            };
        }
        let group = if let Some((_, group)) = self.groups.get_key_value(target) {
            Some(group)
        } else {
            let ci_groups: Vec<(&String, &Group)> = self
                .groups
                .iter()
                .filter(|(name, _)| name.eq_ignore_ascii_case(target))
                .collect();
            if ci_groups.len() > 1 {
                return MentionMatch::Ambiguous(
                    ci_groups.into_iter().map(|(n, _)| n.as_str()).collect(),
                );
            }
            ci_groups.first().map(|&(_, group)| group)
        };
        let Some(group) = group else {
            return MentionMatch::Unmatched;
        };
        let members = group
            .members
            .iter()
            .filter_map(|name| {
                self.members
                    .get_key_value(name)
                    .filter(|(_, m)| m.status != "killed" && m.role == "worker")
                    .map(|(key, _)| key.as_str())
            })
            .collect();
        MentionMatch::Group { members }
    }
}

/// Append a concise summary of registered numbered groups to `/swarm status`.
pub(super) fn describe_groups(
    groups: &std::collections::BTreeMap<String, Group>,
    members: &std::collections::BTreeMap<String, Member>,
    s: &mut String,
) {
    if groups.is_empty() {
        return;
    }
    for (name, group) in groups {
        let active = group
            .members
            .iter()
            .filter(|m| {
                members
                    .get(*m)
                    .is_some_and(|member| member.status != "killed")
            })
            .count();
        let _ = write!(
            s,
            "\nGroup {name}: {active}/{} active ({})",
            group.members.len(),
            group.members.join(", ")
        );
    }
}

impl Binding {
    /// Atomically validate and enqueue (or retry missing/unstarted shards of) a
    /// numbered Swarm worker group.
    pub fn enqueue_group(
        &self,
        base_name: &str,
        brief: &str,
        channel: Option<&str>,
        homogeneous: bool,
        shards: &[GroupShard],
    ) -> Result<GroupEnqueue, String> {
        let norm_shards = validate_group_input(base_name, brief, homogeneous, shards)?;
        let raw_channel = channel.map(str::trim).filter(|c| !c.is_empty());
        let group_channel = super::brief::normalize_channel(channel);
        self.update(|run| {
            if run.mode != Mode::Swarm {
                return Err(
                    "Numbered groups (`count`/`shards`) are only supported in /swarm. Nothing was saved."
                        .into(),
                );
            }
            if raw_channel.is_some() {
                let target = group_channel.as_deref().unwrap_or(MAIN);
                run.channels.check_post(COORDINATOR, target)?;
            }
            run.check_limit()?;
            run.permits()?;

            let PlannedGroup {
                to_enqueue,
                existing_views,
                order,
            } = plan_group_enqueue(
                run,
                base_name,
                brief,
                group_channel.as_deref(),
                homogeneous,
                &norm_shards,
            )?;
            check_group_capacity_and_deps(run, &norm_shards, &to_enqueue)?;
            let (brief_keys, shard_brief_seqs) = run.ensure_group_brief_posts(
                base_name,
                brief,
                group_channel.as_deref(),
                homogeneous,
                &norm_shards,
            )?;
            let to_start = apply_group_enqueue(
                run,
                base_name,
                brief,
                group_channel,
                homogeneous,
                norm_shards,
                &to_enqueue,
                brief_keys,
                &shard_brief_seqs,
                &order,
            )?;
            Ok(GroupEnqueue {
                to_start,
                existing: existing_views,
                order,
            })
        })
    }

    /// Remove a freshly created group and its unstarted brief post(s) if none
    /// of its shards succeeded in starting.
    pub fn withdraw_group_if_empty(&self, base_name: &str) -> Result<(), String> {
        self.update(|run| {
            let Some(group) = run.groups.get(base_name) else {
                return Ok(());
            };
            if group
                .members
                .iter()
                .any(|name| run.members.contains_key(name))
            {
                return Ok(());
            }
            let Some(removed) = run.groups.remove(base_name) else {
                return Ok(());
            };
            for key in &removed.brief_keys {
                run.retract_brief_post_by_key(key);
            }
            for name in &removed.members {
                run.retract_brief_post_by_key(name);
            }
            Ok(())
        })
    }

    /// If `name` is NOT a member and IS a registered group, return its member names.
    pub fn group_members(&self, name: &str) -> Result<Option<Vec<String>>, String> {
        self.update(|run| {
            if run.members.contains_key(name) {
                return Ok(None);
            }
            Ok(run.groups.get(name).map(|g| g.members.clone()))
        })
    }

    /// Validate `check_retire` for every non-killed member of a group before retiring any.
    pub fn check_retire_group(&self, members: &[String]) -> Result<(), String> {
        self.update(|run| {
            for name in members {
                if run.members.get(name).is_some_and(|m| m.status != "killed") {
                    run.check_retire(name)?;
                }
            }
            Ok(())
        })
    }

    /// Describe `name` if it is currently present in `Run.members`, or `Ok(None)` if withdrawn.
    pub fn describe_if_present(&self, name: &str) -> Result<Option<Value>, String> {
        let present = self.update(|run| Ok(run.members.contains_key(name)))?;
        if !present {
            return Ok(None);
        }
        self.describe(name).map(Some)
    }
}

fn validate_group_input(
    base_name: &str,
    brief: &str,
    homogeneous: bool,
    shards: &[GroupShard],
) -> Result<Vec<GroupShard>, String> {
    if !valid_name(base_name)
        || matches!(
            base_name.to_ascii_lowercase().as_str(),
            "all" | "coordinator"
        )
    {
        return Err("Expected a valid group name. Nothing was saved.".into());
    }
    if shards.is_empty() || shards.len() > MAX_SHARDS {
        return Err(format!(
            "Expected between 1 and {MAX_SHARDS} shards in group {base_name}. Nothing was saved."
        ));
    }
    if brief.len() > 16_384 {
        return Err("Brief exceeds 16384 bytes. Nothing was saved.".into());
    }
    let mut norm_shards = Vec::with_capacity(shards.len());
    for (idx, shard) in shards.iter().enumerate() {
        let expected_name = format!("{base_name}-{}", idx + 1);
        if shard.member.name != expected_name {
            return Err(format!(
                "Expected shard name {expected_name}, got {}. Nothing was saved.",
                shard.member.name
            ));
        }
        if shard.member.role != "worker" {
            return Err("Numbered groups only support the worker role. Nothing was saved.".into());
        }
        check_assignment(&shard.member)?;
        norm_shards.push(GroupShard {
            member: shard.member.clone(),
            channel: super::brief::normalize_channel(shard.channel.as_deref()),
        });
    }
    if homogeneous
        && norm_shards.len() > 1
        && norm_shards.iter().any(|s| !s.member.files.is_empty())
    {
        return Err(
            "Cannot assign overlapping `files` to all shards with `count > 1`; omit `files` or use `shards` with per-shard files. Nothing was saved."
                .into(),
        );
    }
    Ok(norm_shards)
}

struct PlannedGroup {
    to_enqueue: Vec<usize>,
    existing_views: Vec<(String, Value)>,
    order: Vec<String>,
}

fn plan_group_enqueue(
    run: &Run,
    base_name: &str,
    brief: &str,
    group_channel: Option<&str>,
    homogeneous: bool,
    norm_shards: &[GroupShard],
) -> Result<PlannedGroup, String> {
    let mut to_enqueue = Vec::new();
    let mut existing_views = Vec::new();
    let order: Vec<String> = norm_shards.iter().map(|s| s.member.name.clone()).collect();
    if let Some(existing) = run.groups.get(base_name) {
        if existing.brief != brief
            || existing.channel.as_deref() != group_channel
            || existing.homogeneous != homogeneous
            || existing.shards.len() != norm_shards.len()
        {
            return Err(format!(
                "Group {base_name} already reserved. Nothing was saved."
            ));
        }
        for (idx, shard) in norm_shards.iter().enumerate() {
            let prev_shard = &existing.shards[idx];
            match run.members.get(&shard.member.name) {
                Some(m)
                    if m.status == "failed"
                        && m.generation == 1
                        && !m.has_settled()
                        && !m.ran()
                        && m.held.is_none() =>
                {
                    if !shard_matches_unstarted(prev_shard, shard) {
                        return Err(format!(
                            "Group {base_name} already reserved. Nothing was saved."
                        ));
                    }
                    to_enqueue.push(idx);
                }
                Some(m) if m.status == "failed" && (m.ran() || m.held.is_some()) => {
                    return Err(format!(
                        "Shard {} ran and failed; return or kill it before retrying group {base_name}. Nothing was saved.",
                        shard.member.name
                    ));
                }
                Some(m) => {
                    if prev_shard != shard {
                        return Err(format!(
                            "Group {base_name} already reserved. Nothing was saved."
                        ));
                    }
                    existing_views.push((
                        shard.member.name.clone(),
                        json!({
                            "member": shard.member.name,
                            "status": run.shown_status(&shard.member.name, m),
                            "model": m.present_model(),
                            "existing_agent": m.agent_id
                        }),
                    ));
                }
                None => {
                    if !shard_matches_unstarted(prev_shard, shard) {
                        return Err(format!(
                            "Group {base_name} already reserved. Nothing was saved."
                        ));
                    }
                    to_enqueue.push(idx);
                }
            }
        }
    } else {
        if let Some(collision) = norm_shards
            .iter()
            .find(|s| run.members.contains_key(&s.member.name))
        {
            return Err(format!(
                "Member name {} already reserved. Nothing was saved.",
                collision.member.name
            ));
        }
        to_enqueue.extend(0..norm_shards.len());
    }
    Ok(PlannedGroup {
        to_enqueue,
        existing_views,
        order,
    })
}

fn check_group_capacity_and_deps(
    run: &Run,
    norm_shards: &[GroupShard],
    to_enqueue: &[usize],
) -> Result<(), String> {
    let new_slots = to_enqueue
        .iter()
        .filter(|&&idx| !run.members.contains_key(&norm_shards[idx].member.name))
        .count();
    if run.members.len() + new_slots > 256 {
        return Err("Member name reserved or run capacity reached. Nothing was saved.".into());
    }
    let active_count = run
        .members
        .values()
        .filter(|m| m.status != "killed")
        .count();
    let new_active = to_enqueue
        .iter()
        .filter(|&&idx| {
            run.members
                .get(&norm_shards[idx].member.name)
                .is_none_or(|m| m.status == "killed")
        })
        .count();
    if active_count + new_active > MAX_SHARDS {
        return Err("Member name reserved or run capacity reached. Nothing was saved.".into());
    }
    for (idx, shard) in norm_shards.iter().enumerate() {
        let earlier: BTreeSet<&str> = norm_shards[..idx]
            .iter()
            .map(|s| s.member.name.as_str())
            .collect();
        for dep in &shard.member.depends_on {
            if !run.members.contains_key(dep) && !earlier.contains(dep.as_str()) {
                return Err(format!("Unknown dependency: {dep}. Nothing was saved."));
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn apply_group_enqueue(
    run: &mut Run,
    base_name: &str,
    brief: &str,
    group_channel: Option<String>,
    homogeneous: bool,
    norm_shards: Vec<GroupShard>,
    to_enqueue: &[usize],
    brief_keys: Vec<String>,
    shard_brief_seqs: &[u64],
    order: &[String],
) -> Result<Vec<String>, String> {
    let mut to_start = Vec::with_capacity(to_enqueue.len());
    for &idx in to_enqueue {
        let shard = &norm_shards[idx];
        let name = &shard.member.name;
        if let Some(removed) = run.members.remove(name) {
            if let Some(grant) = &removed.brief_grant {
                run.channels.revoke_grant(name, grant);
            }
            if removed.generation == 1
                && removed.role == "worker"
                && run.revision == removed.revision
            {
                run.revision -= 1;
            }
        }
        let brief_seq = shard_brief_seqs[idx];
        let mut member = Member::new(&shard.member, run.revision, brief_seq);
        member.brief_seq = Some(brief_seq);
        if let Some(ch) = &shard.channel {
            member.brief_grant = run.channels.subscribe_member(name, ch, brief_seq);
        }
        run.members.insert(name.clone(), member);
        run.check_asked(name)?;
        to_start.push(name.clone());
    }
    run.groups.insert(
        base_name.to_owned(),
        Group {
            brief: brief.to_owned(),
            channel: group_channel,
            homogeneous,
            brief_keys,
            members: order.to_vec(),
            shards: norm_shards,
        },
    );
    run.settle_blocks();
    run.check_room()?;
    Ok(to_start)
}

fn shard_matches_unstarted(prev: &GroupShard, next: &GroupShard) -> bool {
    prev.member.name == next.member.name
        && prev.member.role == next.member.role
        && prev.member.brief == next.member.brief
        && prev.member.files == next.member.files
        && prev.member.depends_on == next.member.depends_on
        && prev.member.required == next.member.required
        && prev.channel == next.channel
}
