//! Depth-1 local helper workers created by top-level workers.
use super::record::Call;
use super::{
    check_assignment, path_within, paths_overlap, reader, Binding, Member, NewMember, Run,
};
use crate::{ModelRoute, PermissionMode, ToolDispatchContext};
use serde_json::json;
use std::fmt::Write as _;

const MAX_HELPERS_PER_PARENT: usize = 4;

#[derive(Debug, Clone)]
pub struct HelperGrant {
    pub request_id: String,
    request_seq: u64,
    subscribed_channels: Vec<String>,
    restricted_channels: Vec<String>,
}

impl Run {
    pub(super) fn is_helper(&self, name: &str) -> bool {
        self.members.get(name).is_some_and(|m| m.parent.is_some())
    }

    pub(super) fn describe_helper_tag(&self, m: &Member, s: &mut String) {
        if let Some(parent) = &m.parent {
            let _ = write!(s, " · helper of {parent}");
            if self
                .members
                .get(parent)
                .is_some_and(|parent_member| parent_member.status == "killed")
            {
                s.push_str(" (orphaned)");
            }
        }
    }

    fn helper_caller(&self, pid: &str) -> Result<String, String> {
        let Some((name, member)) = self
            .members
            .iter()
            .find(|(_, m)| m.agent_id == pid || m.past_agent_ids.iter().any(|past| past == pid))
        else {
            return Err("Inactive member".into());
        };
        if member.status == "killed" {
            return Err(format!("Parent {name} is retired and cannot use helper"));
        }
        if member.agent_id != pid || member.status != "working" {
            return Err("Inactive member".into());
        }
        if member.role != "worker" {
            return Err("Only a worker can use helper".into());
        }
        if member.parent.is_some() {
            return Err("Helpers cannot add or manage helpers of their own".into());
        }
        Ok(name.clone())
    }

    fn check_helper_scope(&self, parent_name: &str, files: &[String]) -> Result<(), String> {
        let parent = self
            .members
            .get(parent_name)
            .ok_or_else(|| format!("Unknown parent worker {parent_name}"))?;
        for file in files {
            let allowed = match &parent.return_scope {
                Some(scope) => scope.iter().any(|owned| path_within(owned, file)),
                None => parent
                    .files
                    .iter()
                    .chain(&parent.written)
                    .any(|owned| path_within(owned, file)),
            };
            if !allowed {
                return Err(format!(
                    "Nothing was saved: helper file {file} is outside {parent_name}'s file scope"
                ));
            }
        }
        for (other_name, other) in &self.members {
            if other_name == parent_name {
                continue;
            }
            if (other.at_work() || other.waits() || other.holding())
                && files
                    .iter()
                    .any(|file| other.paths().any(|path| paths_overlap(path, file)))
            {
                return Err(format!(
                    "Nothing was saved: {other_name} already owns or holds a requested helper file"
                ));
            }
        }
        Ok(())
    }
}

impl Binding {
    pub fn is_helper(&self, name: &str) -> Result<bool, String> {
        self.update(|run| Ok(run.is_helper(name)))
    }

    pub fn member_permission_mode(&self, name: &str) -> Result<Option<PermissionMode>, String> {
        self.update(|run| {
            let member = run.members.get(name).ok_or("Unknown member")?;
            Ok(member.permission_mode)
        })
    }

    /// Add a depth-1 helper under the calling active top-level worker and emit
    /// the mandatory `parent -> helper` handoff request atomically.
    pub fn helper_add(
        &self,
        pid: &str,
        spec: &NewMember,
        model_route: Option<&ModelRoute>,
        permission_mode: Option<PermissionMode>,
        ctx: &ToolDispatchContext,
    ) -> Result<HelperGrant, String> {
        check_assignment(spec)?;
        if spec.role != "worker" {
            return Err("Helpers must use role worker".into());
        }
        if !spec.depends_on.is_empty() {
            return Err("Helpers cannot declare depends_on".into());
        }
        let call = Call::of(ctx)?;
        self.check_record()?;
        self.update(|run| {
            let parent_name = run.helper_caller(pid)?;
            let parent_perm = run.members.get(&parent_name).and_then(|p| p.permission_mode);
            let active_helpers = run
                .members
                .values()
                .filter(|m| m.parent.as_deref() == Some(parent_name.as_str()) && m.status != "killed")
                .count();
            if active_helpers >= MAX_HELPERS_PER_PARENT {
                return Err(format!(
                    "Helper limit reached: {parent_name} already has {MAX_HELPERS_PER_PARENT} active helpers"
                ));
            }
            run.check_limit()?;
            run.permits()?;
            if spec.name == reader::COORDINATOR || run.members.contains_key(&spec.name) {
                return Err("Member name already reserved".into());
            }
            run.check_capacity("worker")?;
            run.check_helper_scope(&parent_name, &spec.files)?;
            let head = run.board_head();
            let mut member = Member::new(spec, run.revision, head);
            member.parent = Some(parent_name.clone());
            member.model_route = model_route.cloned();
            let base_perm = permission_mode
                .or(parent_perm)
                .unwrap_or(PermissionMode::WorkspaceWrite);
            let clamped_perm = match parent_perm {
                Some(cap) if base_perm != cap => {
                    base_perm.lower(cap).unwrap_or(PermissionMode::ReadOnly)
                }
                _ => base_perm,
            };
            member.permission_mode = Some(clamped_perm);
            run.members.insert(spec.name.clone(), member);
            if let Some(parent) = run.members.get_mut(&parent_name) {
                parent.catchup_eligible = false;
            }
            let (subscribed_channels, restricted_channels) = run
                .channels
                .inherit_parent_channels(&parent_name, &spec.name, head);
            let (request_id, request_seq) =
                run.submit_helper_request(&parent_name, &spec.name, &spec.brief, &call)?;
            run.settle_requests();
            run.check_room()?;
            Ok(HelperGrant {
                request_id,
                request_seq,
                subscribed_channels,
                restricted_channels,
            })
        })
    }

    /// Roll back an unstarted helper when launching it fails.
    pub fn helper_rollback(
        &self,
        pid: &str,
        name: &str,
        grant: &HelperGrant,
    ) -> Result<(), String> {
        self.update(|run| {
            let parent_name = run.helper_caller(pid)?;
            let unstarted = run.members.get(name).is_some_and(|m| {
                m.parent.as_deref() == Some(parent_name.as_str())
                    && (m.status == "queued"
                        || (m.generation <= 1 && !m.has_settled() && m.status == "failed"))
            });
            if unstarted {
                if let Some(removed) = run.members.remove(name) {
                    if removed.generation == 1
                        && removed.role == "worker"
                        && run.revision == removed.revision
                    {
                        run.revision -= 1;
                    }
                    run.channels.revoke_helper_grant(
                        name,
                        &grant.subscribed_channels,
                        &grant.restricted_channels,
                    );
                    run.rollback_helper_request(&parent_name, &grant.request_id, grant.request_seq);
                    run.settle_requests();
                }
            }
            Ok(())
        })
    }

    /// Describe helpers owned by the calling top-level worker.
    pub fn helper_status(&self, pid: &str, name: Option<&str>) -> Result<String, String> {
        self.update(|run| {
            let parent_name = run.helper_caller(pid)?;
            let format_helper = |helper_name: &str, member: &Member| {
                let mut entry = json!({
                    "name": helper_name,
                    "parent": parent_name,
                    "status": run.shown_status(helper_name, member),
                    "model": member.present_model(),
                    "files": member.files,
                });
                if !member.agent_id.is_empty() {
                    entry["agentId"] = json!(member.agent_id);
                }
                if let Some(reason) = &member.reason {
                    entry["reason"] = json!(reason);
                }
                entry
            };
            if let Some(target) = name {
                let member = run
                    .members
                    .get(target)
                    .ok_or_else(|| format!("Unknown helper {target}"))?;
                if member.parent.as_deref() != Some(parent_name.as_str()) {
                    return Err(format!(
                        "Not allowed: {target} is not a helper of {parent_name}"
                    ));
                }
                return Ok(format_helper(target, member).to_string());
            }
            let helpers: Vec<_> = run
                .members
                .iter()
                .filter(|(_, m)| m.parent.as_deref() == Some(parent_name.as_str()))
                .map(|(helper_name, member)| format_helper(helper_name, member))
                .collect();
            Ok(json!({"parent": parent_name, "helpers": helpers}).to_string())
        })
    }

    /// Authorize killing a helper owned by `pid` and return its active agent IDs.
    pub fn helper_agent_ids(&self, pid: &str, name: &str) -> Result<Vec<String>, String> {
        self.update(|run| {
            let parent_name = run.helper_caller(pid)?;
            let member = run
                .members
                .get(name)
                .ok_or_else(|| format!("Unknown member {name}"))?;
            if member.parent.as_deref() != Some(parent_name.as_str()) {
                return Err(format!(
                    "Not allowed: {name} is not a helper of {parent_name}"
                ));
            }
            Ok(member.all_agent_ids())
        })
    }

    /// Retire a helper owned by `pid`.
    pub fn helper_kill(&self, pid: &str, name: &str) -> Result<String, String> {
        self.update(|run| {
            let parent_name = run.helper_caller(pid)?;
            let member = run
                .members
                .get(name)
                .ok_or_else(|| format!("Unknown member {name}"))?;
            if member.parent.as_deref() != Some(parent_name.as_str()) {
                return Err(format!(
                    "Not allowed: {name} is not a helper of {parent_name}"
                ));
            }
            run.retire(name)?;
            if let Some(parent) = run.members.get_mut(&parent_name) {
                parent.catchup_eligible = false;
            }
            let status = run
                .members
                .get(name)
                .map_or("killed", |m| run.shown_status(name, m));
            Ok(json!({"name": name, "parent": parent_name, "status": status}).to_string())
        })
    }
}
