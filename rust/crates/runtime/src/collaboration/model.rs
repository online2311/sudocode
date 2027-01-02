//! The model of a member. A model that the user chose stays until they choose
//! another one. Any other member gets the coordinator's at each start.
use super::{exact, takeover, Binding, Member, Pause, Run, ENDED};
use crate::run_ledger::CollaborationKind;
use crate::{ModelRoute, QuotaUsage};
use std::fmt::Write as _;

/// The choice that `name` makes, or `None` for the coordinator's model.
#[must_use]
pub fn chosen_model(name: &str) -> Option<String> {
    let name = name.trim();
    let inherits = name.is_empty() || name.eq_ignore_ascii_case("inherit");
    (!inherits).then(|| name.to_owned())
}

/// Names are looked up without regard to case.
fn same(a: Option<&str>, b: Option<&str>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
        (a, b) => a == b,
    }
}

impl Member {
    /// The model that answers it now, or that did so in its latest attempt.
    pub(super) fn present_model(&self) -> String {
        let switched = self.model_switch.as_ref().map(|switch| &switch.to);
        let model = switched
            .or(self.model.as_ref())
            .or(self.inherited_model.as_ref());
        model.map_or_else(|| "inherited".to_owned(), |model| exact::name(model))
    }

    /// Why the same assignment with the choice `model` is not this one.
    pub(super) fn check_model(&self, name: &str, model: Option<&str>) -> Result<(), String> {
        if same(self.model.as_deref(), model) {
            return Ok(());
        }
        let model = self.model.as_deref().map_or_else(
            || "the coordinator's model".to_owned(),
            |model| format!("model {}", exact::name(model)),
        );
        let change = match self.check_model_change() {
            Ok(()) => "To change it, use action model.".to_owned(),
            Err(step) => step,
        };
        Err(format!(
            "The member {name} exists already with this brief, but with {model}. {change}"
        ))
    }

    /// The step that gives this member another model, if action model cannot now.
    fn check_model_change(&self) -> Result<(), String> {
        let step = match (self.role.as_str(), self.status.as_str()) {
            (_, "killed" | "stopped") => {
                return Err(format!("It is {}. Add a member with a new name.", self.status))
            }
            ("worker", "queued" | "waiting" | "failed") => return Ok(()),
            ("worker", _) if self.paused() && !self.comes_back() => return Ok(()),
            ("worker", _) => "Use action model once it has a result or failed.",
            (_, "delivered") => "To repeat a check with another model, add it again with that model and a revised brief.",
            (_, "failed" | "environment_blocked") => "Add this check again with that model.",
            _ if self.out_of_quota() => "Add this check again with that model.",
            _ => "Once this check has ended, add it again with that model and a revised brief.",
        };
        Err(format!("It is {}. {step}", self.status))
    }
}

impl Run {
    fn check_model_change(&self, name: &str) -> Result<(), String> {
        let member = self.members.get(name).ok_or("Unknown member")?;
        let refused = |step| format!("{name} cannot get another model now. {step}");
        member.check_model_change().map_err(refused)
    }

    pub(super) fn describe_member_quota(&self, m: &Member, s: &mut String) {
        let usage = m
            .model_route
            .as_ref()
            .and_then(|route| self.quota_usage.get(&route.quota_key()));
        match usage {
            Some(usage) if usage.warns() => {
                let _ = write!(s, " · quota warning: {usage} (>= 90% used)");
            }
            Some(usage) => {
                let _ = write!(s, " · quota {usage}");
            }
            None => {
                s.push_str(" · quota unknown");
            }
        }
    }
}

impl Binding {
    /// Read the active run without acquiring the session write lock.
    fn inspect<T>(&self, f: impl FnOnce(&Run) -> Result<T, String>) -> Result<T, String> {
        let slot = self.store.collaboration()?;
        let run = slot.as_ref().filter(|r| r.id == self.id).ok_or(ENDED)?;
        if run.owner.as_ref() != Some(&self.store.collaboration_owner()?) {
            return Err(format!(
                "This session does not execute the {} run, so its members and its board are out of reach.",
                run.mode.slash()
            ));
        }
        self.check_running(run)?;
        f(run)
    }

    /// Why the member `name` cannot get another model now, and what gives it one.
    pub fn check_model_change(&self, name: &str) -> Result<(), String> {
        self.update(|run| run.check_model_change(name))
    }

    /// Give a worker without a running attempt the chosen `model`, or the
    /// coordinator's again. Its session stays. Returns when the model applies.
    pub fn change_model(&self, name: &str, model: Option<&str>) -> Result<&'static str, String> {
        self.change_model_with_route(name, model, None)
    }

    /// Same as [`Self::change_model`], recording the resolved `route` when known.
    pub fn change_model_with_route(
        &self,
        name: &str,
        model: Option<&str>,
        route: Option<&ModelRoute>,
    ) -> Result<&'static str, String> {
        self.update(|run| {
            run.check_model_change(name)?;
            let member = run.members.get_mut(name).ok_or("Unknown member")?;
            if !same(member.model.as_deref(), model) {
                member.model = model.map(str::to_owned);
                member.model_route = route.cloned();
                // These describe attempts with the earlier model.
                member.inherited_model = None;
                member.model_switch = None;
                if std::mem::take(&mut member.lost_launches) > 0 {
                    member.reason = None;
                }
            } else if let Some(route) = route {
                member.model_route = Some(route.clone());
            }
            Ok(match member.status.as_str() {
                "queued" => "from its start",
                "waiting" => "from its next start, in the same session",
                _ => "from its return, in the same session",
            })
        })
    }

    /// Record the resolved route for a member by name (for example when queued).
    pub fn set_model_route(&self, name: &str, route: Option<&ModelRoute>) -> Result<(), String> {
        self.update(|run| {
            let member = run.members.get_mut(name).ok_or("Unknown member")?;
            member.model_route = route.cloned();
            Ok(())
        })
    }

    /// Record which model the agent `pid` got from the coordinator.
    pub fn record_inherited_model(&self, pid: &str, model: &str) -> Result<(), String> {
        self.update(|run| {
            let mut members = run.members.values_mut();
            let member = members
                .find(|m| m.agent_id == pid && m.status == "working")
                .ok_or("Stale member generation")?;
            member.inherited_model = Some(model.to_owned());
            Ok(())
        })
    }

    /// Record the resolved route for the currently working agent `pid`.
    pub fn record_model_route(&self, pid: &str, route: &ModelRoute) -> Result<(), String> {
        let needs_write = self.inspect(|run| {
            let Some(member) = run
                .members
                .values()
                .find(|m| m.agent_id == pid && m.status == "working")
            else {
                return Ok(false);
            };
            Ok(member.model_route.as_ref() != Some(route))
        })?;
        if !needs_write {
            return Ok(());
        }
        self.update(|run| {
            let mut members = run.members.values_mut();
            let member = members
                .find(|m| m.agent_id == pid && m.status == "working")
                .ok_or("Stale member generation")?;
            member.model_route = Some(route.clone());
            Ok(())
        })
    }

    /// Current monotonic quota epoch of the run, read without locking writes.
    pub fn quota_epoch(&self) -> Result<u64, String> {
        self.inspect(|run| Ok(run.quota_epoch))
    }

    /// Whether a successful response started at `request_epoch` may clear
    /// `route` from `Run.exhausted`.
    pub fn can_clear_exhausted(
        &self,
        route: &ModelRoute,
        request_epoch: u64,
    ) -> Result<bool, String> {
        self.inspect(|run| {
            if !run.exhausted.contains(route) {
                return Ok(false);
            }
            let key = route.quota_key();
            Ok(run
                .exhausted_epoch
                .get(&key)
                .is_none_or(|&at| request_epoch >= at))
        })
    }

    /// Stored quota usage for `route`, if any was reported.
    pub fn quota_usage(&self, route: &ModelRoute) -> Result<Option<QuotaUsage>, String> {
        self.inspect(|run| Ok(run.quota_usage.get(&route.quota_key()).cloned()))
    }

    /// Record whether a model has quota, as a member found. One without stays so
    /// until it answers a member or the user resumes the run.
    pub fn record_quota(&self, route: &ModelRoute, has_quota: bool) -> Result<(), String> {
        let request_epoch = if has_quota { u64::MAX } else { 0 };
        self.record_quota_at(route, has_quota, None, request_epoch)
    }

    /// Record quota state and optional Codex usage from a request that started
    /// at `request_epoch`.
    ///
    /// - A successful response (`has_quota == true`) skips acquiring the write
    ///   lock when `route` is not in `Run.exhausted` and `usage` introduces no
    ///   newer quota data.
    /// - A late-arriving success from before an exhaustion (`request_epoch <
    ///   exhausted_epoch`) never clears `Run.exhausted` or overwrites newer
    ///   usage.
    pub fn record_quota_at(
        &self,
        route: &ModelRoute,
        has_quota: bool,
        usage: Option<&QuotaUsage>,
        request_epoch: u64,
    ) -> Result<(), String> {
        let key = route.quota_key();
        let known_usage = usage.filter(|u| u.is_known());
        if has_quota {
            let needs_write = self.inspect(|run| {
                let stale_exhaustion = run
                    .exhausted_epoch
                    .get(&key)
                    .is_some_and(|&at| request_epoch < at);
                let needs_clear = !stale_exhaustion && run.exhausted.contains(route);
                let stale_usage = run
                    .usage_epoch
                    .get(&key)
                    .is_some_and(|&at| request_epoch < at);
                let needs_usage = known_usage.is_some_and(|u| {
                    !stale_exhaustion && !stale_usage && run.quota_usage.get(&key) != Some(u)
                });
                Ok(needs_clear || needs_usage)
            })?;
            if !needs_write {
                return Ok(());
            }
        }
        self.update(|run| {
            if has_quota {
                if run
                    .exhausted_epoch
                    .get(&key)
                    .is_some_and(|&at| request_epoch < at)
                {
                    return Ok(());
                }
                run.exhausted.retain(|exhausted| exhausted != route);
                run.exhausted_epoch.remove(&key);
                if let Some(u) = known_usage {
                    let stale_usage = run
                        .usage_epoch
                        .get(&key)
                        .is_some_and(|&at| request_epoch < at);
                    if !stale_usage && run.quota_usage.get(&key) != Some(u) {
                        run.quota_usage.insert(key.clone(), u.clone());
                        run.quota_epoch = run.quota_epoch.saturating_add(1);
                        run.usage_epoch.insert(key, run.quota_epoch);
                    }
                }
            } else {
                run.quota_epoch = run.quota_epoch.saturating_add(1);
                run.exhausted_epoch.insert(key.clone(), run.quota_epoch);
                if !run.exhausted.contains(route) {
                    run.exhausted.push(route.clone());
                }
                if let Some(u) = known_usage {
                    run.quota_usage.insert(key.clone(), u.clone());
                    run.usage_epoch.insert(key, run.quota_epoch);
                }
            }
            Ok(())
        })
    }

    /// Why no member can be given this model now.
    pub fn check_quota(&self, route: &ModelRoute) -> Result<(), String> {
        self.inspect(|run| {
            if !run.exhausted.contains(route) {
                return Ok(());
            }
            Err(format!(
                "The quota of model {} is used up, as an earlier member found. Tell the user, who can choose another model or confirm with {} resume that there is quota again.",
                exact::name(&route.model),
                run.mode.slash()
            ))
        })
    }

    /// Return a worker from its existing checkpoint, optionally switching it to
    /// an authorized `model`.
    pub fn prepare_return_with_model(
        &self,
        name: &str,
        reason: &str,
        scope: &[String],
        pid: &str,
        model: Option<Option<&str>>,
        route: Option<&ModelRoute>,
    ) -> Result<(), String> {
        let paused = self.update(|run| {
            run.check_return(name, scope)?;
            run.invalidate_checks_for_scope(name, scope);
            run.assign_work();
            let revision = run.revision;
            let member = run.members.get_mut(name).ok_or("Unknown member")?;
            let paused = member.paused();
            let quota_pause = match &member.pause {
                Some(Pause::Quota(exhausted)) => Some(exhausted.clone()),
                _ => None,
            };
            let old_route = member.model_route.clone();
            if let Some(choice) = model {
                if !same(member.model.as_deref(), choice) {
                    member.model = choice.map(str::to_owned);
                    member.lost_launches = 0;
                }
            }
            member.start(pid, revision);
            member.return_scope = Some(scope.to_vec());
            member.reason = Some(format!("{}{reason}", takeover::RETURNED));
            if let Some(route) = route {
                member.model_route = Some(route.clone());
            }
            if let (Some(exhausted), Some(new_route)) = (quota_pause, route) {
                let switched_route = old_route.as_ref() != Some(new_route);
                let to = old_route
                    .as_ref()
                    .map_or_else(|| new_route.model.clone(), |old| new_route.label(old));
                let from = old_route
                    .as_ref()
                    .map_or(exhausted.model, |old| old.label(new_route));
                if (switched_route && from != to)
                    || (old_route.is_none() && !from.eq_ignore_ascii_case(&to))
                {
                    member.model_switch = Some(crate::ModelSwitch {
                        from,
                        to,
                        reason: crate::SwitchReason::QuotaExhausted {
                            usage: exhausted.usage,
                        },
                    });
                }
            }
            Ok(paused)
        })?;
        // Continuing after a pause corrects nothing.
        if !paused {
            self.record(CollaborationKind::Return, Some("worker"));
        }
        Ok(())
    }
}
