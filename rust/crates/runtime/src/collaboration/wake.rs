//! Which members can start now, and what became of a call.
use super::{
    admits, channels::Hears, limits, pause::PAUSED, reader, Binding, DepState, Member, Mode, Pause,
    Phase, ResultWaits, Run, TaskStore, ROLES,
};
use serde::{Deserialize, Serialize};
use std::sync::{Mutex, MutexGuard, PoisonError};
use uuid::Uuid;

/// What a member has from its earlier attempts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EarlierWork {
    /// The agent whose saved session continues.
    pub checkpoint: Option<String>,
    /// The latest attempt that ran did not finish, so no checkpoint shows it.
    pub unfinished: bool,
    /// Whether any attempt ran.
    pub ran: bool,
}

/// A worker that was called and has not started on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Waiting {
    pub name: String,
    /// It never starts for this call.
    pub refused: bool,
    /// What it waits for. `None` if the run would let it start now.
    pub reason: Option<String>,
    /// Cooldown expiry timestamp (Unix epoch ms) when queued by wake rate limits.
    pub retry_at: Option<u64>,
}

/// Work of a member that no board post shows.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct Work {
    /// No generation has taken it yet.
    pub(super) new: bool,
    /// The current generation took it. A checkpoint settles it.
    pub(super) taken: bool,
    /// The latest generation with a saved result.
    #[serde(default)]
    settled: u32,
    /// The request and its round that the current generation was started for, as
    /// long as its final text can be about nothing else.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) asked: Option<(u64, u32)>,
}

impl Work {
    pub(super) fn take(&mut self) {
        self.taken |= std::mem::take(&mut self.new);
        self.asked = None;
    }

    /// Give back what the current generation took but did not settle.
    pub(super) fn keep(&mut self) {
        self.new |= std::mem::take(&mut self.taken);
    }
}

/// How a generation ended, other than with a result.
#[derive(Clone, PartialEq, Eq)]
enum End {
    /// Its agent never ran. The member goes back to where it was.
    Released,
    /// The same, but the host refused the start, so this is no failed launch.
    Postponed,
    /// Its agent never ran, and the coordinator decides what comes next.
    Returned,
    /// Its agent ran, but the run could not record how it ended. Its result waits
    /// here for the coordinator.
    Unrecorded(Option<ResultWaits>),
    /// The same for an agent that ended with this pause.
    Paused(Pause),
    /// The agent of a stopped or killed member ended, which frees its files.
    Stopped,
}

/// A generation without an agent that the run may still show at work.
pub(crate) struct Ended {
    run: Uuid,
    pid: String,
    reason: String,
    end: End,
}

impl Ended {
    /// Whether `member` still waits for this.
    fn is_open(&self, member: &Member) -> bool {
        let open = match self.end {
            End::Stopped => member.stopping,
            _ => member.status == "working",
        };
        open && member.agent_id == self.pid
    }
}

/// What could not be saved in a run. Without this its members would look busy
/// until the process ends.
fn unsaved() -> MutexGuard<'static, Vec<Ended>> {
    static UNSAVED: Mutex<Vec<Ended>> = Mutex::new(Vec::new());
    UNSAVED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Keep what a storage error left open. A stop or a kill settles the member
/// itself, so nothing remains then. Returns whether something does.
pub(crate) fn remember(store: &TaskStore, mut ended: Vec<Ended>) -> bool {
    if ended.is_empty() {
        return false;
    }
    if let Ok(run) = store.collaboration() {
        ended.retain(|ended| {
            run.as_ref().is_some_and(|run| {
                run.id == ended.run && run.members.values().any(|m| ended.is_open(m))
            })
        });
    }
    for ended in &ended {
        tracing::warn!(pid = %ended.pid, reason = %ended.reason, "could not save the end of a member");
    }
    let remains = !ended.is_empty();
    unsaved().extend(ended);
    remains
}

/// Launches in a row that may fail before a member needs the coordinator.
const LAUNCHES: u32 = 3;

/// How often a member can start without the coordinator.
pub(super) const GENERATIONS: u32 = 64;

impl Member {
    /// Whether this member was called and no saved result covers that yet.
    pub(super) fn has_work(&self) -> bool {
        self.pending.is_some() || self.work.new
    }

    /// Whether this member has delivered at least one settled result.
    pub(super) const fn has_settled(&self) -> bool {
        self.work.settled > 0
    }

    /// Its result is saved, so it knows all that the present generation saw.
    pub(super) fn settle_work(&mut self) {
        self.work.taken = false;
        self.work.settled = self.generation;
    }

    /// Whether this member still knows what that generation saw.
    pub(super) fn remembers(&self, generation: u32) -> bool {
        generation <= self.work.settled
            || (self.status == "working" && generation == self.generation)
    }

    /// Which posts wake it. A wait lasts until the next generation, and a launch that
    /// failed was none.
    pub(super) fn hears(&self) -> Hears<'_> {
        let latest = match self.status.as_str() {
            "waiting" => self.work.settled,
            _ => self.generation,
        };
        if self.any_post_for == Some(latest) {
            Hears::any(self.any_post_in.as_ref())
        } else {
            Hears::Calls
        }
    }

    pub(super) fn check_launches(&self) -> Result<(), String> {
        if self.lost_launches < LAUNCHES {
            return Ok(());
        }
        let again = match self.role.as_str() {
            "worker" => "Return it to start it again.",
            _ => "Add this check again to start it again.",
        };
        Err(format!("Its last {LAUNCHES} launches failed. {again}"))
    }

    /// Generations spent on substantive work (excluding pure board catch-up turns).
    pub(super) const fn work_generations(&self) -> u32 {
        self.generation.saturating_sub(self.catchup_wakes)
    }

    /// Whether this waiting worker has new work and may run again.
    pub(super) fn called(&self) -> bool {
        self.role == "worker"
            && self.status == "waiting"
            && self.has_work()
            && self.work_generations() < GENERATIONS
            && self.check_launches().is_ok()
    }
}

impl Run {
    /// Members that can all start now, beside each other. Checks come after the
    /// work.
    pub(super) fn ready_in(&self, root: Option<&std::path::Path>) -> Vec<String> {
        let now = limits::now_ms();
        let cfg = limits::config_for(root);
        self.ready_with(now, &cfg).0
    }

    /// Name of the first called worker currently runnable except for an active
    /// wake rate-limit cooldown.
    pub(super) fn cooldown_blocked_member(&self) -> Option<String> {
        if self.limit().is_some() || self.phase != Phase::Running {
            return None;
        }
        let active: Vec<_> = self
            .members
            .iter()
            .filter(|(_, m)| m.at_work())
            .map(|(n, m)| (n.as_str(), m))
            .collect();
        let in_order = ROLES
            .iter()
            .flat_map(|role| self.members.iter().filter(move |(_, m)| m.role == *role));
        for (name, m) in in_order {
            let cand = Some((name.as_str(), m.parent.as_deref()));
            let can_start = self.can_start(name, m).is_ok() || self.can_continue(name, m).is_ok();
            let board_wake = !can_start
                && m.called()
                && m.pending.is_some()
                && self.permits().is_ok()
                && self.check_holds(cand, &m.role, &m.paths()).is_ok();
            if board_wake && admits(active.iter().copied(), cand, &m.role, &m.paths()).is_ok() {
                return Some(name.clone());
            }
        }
        None
    }

    pub(super) fn ready_with(
        &self,
        now: u64,
        cfg: &limits::RateLimitConfig,
    ) -> (Vec<String>, bool) {
        if self.limit().is_some() {
            return (Vec::new(), false);
        }
        let cutoff = now.saturating_sub(cfg.window_ms());
        let active_wakes = self.rate_limits.active_wake_count(cutoff);
        let mut wake_slots = cfg.wakes_per_window.saturating_sub(active_wakes);
        let mut wake_blocked = false;
        let mut active: Vec<_> = self
            .members
            .iter()
            .filter(|(_, m)| m.at_work())
            .map(|(n, m)| (n.as_str(), m))
            .collect();
        let mut ready = Vec::new();
        let in_order = ROLES
            .iter()
            .flat_map(|role| self.members.iter().filter(move |(_, m)| m.role == *role));
        for (name, m) in in_order {
            let cand = Some((name.as_str(), m.parent.as_deref()));
            let can_start = self.can_start(name, m).is_ok() || self.can_continue(name, m).is_ok();
            let wants_wake = !can_start
                && m.called()
                && self.permits().is_ok()
                && self.check_holds(cand, &m.role, &m.paths()).is_ok();
            let board_wake = wants_wake && m.pending.is_some();
            if !(can_start || wants_wake)
                || admits(active.iter().copied(), cand, &m.role, &m.paths()).is_err()
            {
                continue;
            }
            if board_wake {
                if wake_slots == 0 {
                    wake_blocked = true;
                    continue;
                }
                wake_slots -= 1;
            }
            active.push((name.as_str(), m));
            ready.push(name.clone());
        }
        (ready, wake_blocked)
    }

    pub(super) fn has_unsaved(&self) -> bool {
        unsaved().iter().any(|ended| ended.run == self.id)
    }

    /// Settle what could not be saved earlier. The caller has to
    /// [`remember`] it again if this change is not saved either.
    pub(crate) fn settle_unsaved(&mut self) -> Vec<Ended> {
        let mut all = unsaved();
        let (own, others): (Vec<_>, _) = all.drain(..).partition(|ended| ended.run == self.id);
        *all = others;
        drop(all);
        for ended in &own {
            // A stop or a kill can have settled it already.
            let _ = self.end(ended);
        }
        if !own.is_empty() {
            self.settle_blocks();
        }
        own
    }

    fn end(&mut self, ended: &Ended) -> Result<(), String> {
        let member = self.members.iter_mut().find(|(_, m)| ended.is_open(m));
        if ended.end == End::Stopped {
            // Its status is settled already. Most members end without a kill.
            if let Some((_, member)) = member {
                member.stopping = false;
            }
            return Ok(());
        }
        if let End::Paused(pause) = &ended.end {
            return self.pause(&ended.pid, pause).map(|_| ());
        }
        let (name, member) = member.ok_or("Stale member generation")?;
        if let End::Unrecorded(waits) = ended.end {
            member.fail();
            member.keep_result(&ended.pid, waits);
            member.reason = Some(ended.reason.clone());
            return Ok(());
        }
        // The generation stays counted. Nothing ran, so this neither adds nor
        // ends a hold on its files.
        member.failed_launches += 1;
        member.staged_read = None;
        member.return_scope = None;
        member.catchup_eligible = false;
        let rolled_back_wake = member.wake_recorded_at.take();
        member.work.keep();
        if ended.end == End::Returned {
            member.status = "failed".into();
            member.reason = Some(ended.reason.clone());
            return Ok(());
        }
        if let Some(ts) = rolled_back_wake {
            self.rate_limits.rollback_wake(ts);
        }
        if ended.end == End::Released {
            member.lost_launches += 1;
        }
        let launches = member.check_launches();
        member.status = match &launches {
            Ok(()) if member.continues() => PAUSED,
            Err(_) if member.continues() => "failed",
            // A check that waits would count as one that delivered. A fresh fork
            // has a checkpoint before its own first turn settles.
            _ if member.role == "worker" && member.checkpoint.is_some() && member.has_settled() => {
                "waiting"
            }
            Ok(()) => "queued",
            Err(_) => "failed",
        }
        .into();
        member.agent_id = member.past_agent_ids.pop().unwrap_or_default();
        member.reason = Some(match launches {
            Ok(()) => format!("Could not start: {}", ended.reason),
            Err(limit) => format!("{limit} {}", ended.reason),
        });
        if member.hears() != Hears::Calls {
            // A post since the claim did not call it.
            member.pending = reader::pending_post(
                &self.post_index,
                &self.channels,
                name,
                member.read,
                member.hears(),
            );
        }
        Ok(())
    }

    /// What the user and the coordinator see. A Teamwork worker that is done has
    /// delivered, although it can continue.
    pub(super) fn shown_status<'a>(&self, name: &str, member: &'a Member) -> &'a str {
        match member.status.as_str() {
            "waiting" if self.mode == Mode::Teamwork && self.is_done(name, member, None) => {
                "delivered"
            }
            status => status,
        }
    }

    /// Why a member does not work, as far as the run knows.
    pub(super) fn waits_for(&self, name: &str, member: &Member) -> Option<String> {
        let waits = matches!(member.status.as_str(), "queued" | "waiting");
        let limit = self.limit().filter(|_| waits);
        let peer = || self.permits().err().filter(|_| member.waits());
        limit
            .or_else(peer)
            .or_else(|| self.in_the_way(name, member))
            .or_else(|| member.reason.clone())
    }

    /// The other members that keep this one from starting.
    pub(super) fn in_the_way(&self, name: &str, member: &Member) -> Option<String> {
        let cand = Some((name, member.parent.as_deref()));
        let busy = || self.admits(cand, &member.role, &member.paths()).err();
        self.blocked_by(name, member)
            .or_else(|| self.held_up(name, member))
            .or_else(|| self.awaits_request(name, member))
            .or_else(|| self.awaits_pause(member))
            .or_else(|| self.held_back(name, member))
            .or_else(|| self.upstream(name, member))
            .or_else(|| (member.status == "queued").then(busy).flatten())
    }

    /// The paused member that a queued one depends on, also through others that
    /// are queued. Nothing starts before the user or the coordinator acts.
    pub(super) fn awaits_pause(&self, member: &Member) -> Option<String> {
        let mut seen = std::collections::BTreeSet::new();
        let mut waiting = vec![member];
        while let Some(member) = waiting.pop() {
            if member.status != "queued" {
                continue;
            }
            for name in &member.depends_on {
                match self.members.get(name) {
                    Some(m) if m.paused() => {
                        return Some(format!("It waits for {name}, which is paused."));
                    }
                    Some(m) if seen.insert(name) => waiting.push(m),
                    _ => {}
                }
            }
        }
        None
    }

    pub(super) fn waiting_in(
        &self,
        name: &str,
        member: &Member,
        root: Option<&std::path::Path>,
    ) -> Waiting {
        let now = limits::now_ms();
        let cfg = limits::config_for(root);
        self.waiting_with(name, member, now, &cfg)
    }

    pub(super) fn waiting_with(
        &self,
        name: &str,
        member: &Member,
        now: u64,
        cfg: &limits::RateLimitConfig,
    ) -> Waiting {
        let status = member.status.as_str();
        // It does not start by itself any more, whatever else is in its way.
        let refusal = match status {
            "waiting" if member.work_generations() >= GENERATIONS => {
                Some("Its wake budget is exhausted.".into())
            }
            "waiting" => {
                let error = member.check_launches().err();
                error.map(|error| member.reason.clone().unwrap_or(error))
            }
            _ => None,
        };
        let refused = refusal.is_some();
        let cooldown = (!refused
            && member.called()
            && member.pending.is_some()
            && self.in_the_way(name, member).is_none())
        .then(|| self.rate_limits.wake_cooldown_hint(now, cfg))
        .flatten();
        let retry_at = cooldown.as_ref().map(|(at, _)| *at);
        let reason = refusal
            .or_else(|| cooldown.map(|(_, why)| why))
            .or_else(|| match status {
                "working" => Some("It is at work and continues with this afterwards.".into()),
                "queued" | "blocked" | "waiting" => self.waits_for(name, member).or_else(|| {
                    self.admits(
                        Some((name, member.parent.as_deref())),
                        &member.role,
                        &member.paths(),
                    )
                    .err()
                }),
                _ => {
                    let why = member.notes().next().filter(|_| member.paused());
                    let why = why.or_else(|| member.reason.clone());
                    let why = why.map_or_else(String::new, |why| format!(" ({why})"));
                    let way_on = if member.comes_back() {
                        ""
                    } else {
                        " Return it to continue."
                    };
                    let held = self.held_back(name, member);
                    let held = held.map_or_else(String::new, |held| format!(" {held}"));
                    Some(format!("It is {status}{why}.{way_on}{held}"))
                }
            });
        Waiting {
            name: name.to_owned(),
            refused,
            reason,
            retry_at,
        }
    }

    /// The unfinished members that a queued one waits for.
    fn upstream(&self, name: &str, member: &Member) -> Option<String> {
        if member.status != "queued" || self.dep_state(name, member) != DepState::Pending {
            return None;
        }
        let open = |name: &&String| {
            let upstream = self.members.get(*name);
            upstream.is_some_and(|m| {
                matches!(m.status.as_str(), "working" | "queued") || (m.delivered() && m.has_work())
            })
        };
        let names: Vec<_> = member.depends_on.iter().filter(open).cloned().collect();
        Some(format!("It waits for {}.", names.join(", ")))
    }
}

impl Binding {
    /// The workers with a call from post `seq` or a later one, and why each has
    /// not started on it.
    pub fn called_since(&self, seq: u64) -> Result<Vec<Waiting>, String> {
        let now = limits::now_ms();
        let cfg = limits::config_for(self.store.workspace());
        self.update(|run| {
            let called = run
                .members
                .iter()
                .filter(|(_, m)| m.pending.is_some_and(|call| call >= seq));
            Ok(called
                .map(|(name, m)| run.waiting_with(name, m, now, &cfg))
                .collect())
        })
    }

    /// Queued members that can all start now, and waiting ones that can all be
    /// woken. Of members that conflict, only the first is here. Checks come after
    /// the work.
    pub fn ready_members(&self) -> Result<Vec<String>, String> {
        let now = limits::now_ms();
        let cfg = limits::config_for(self.store.workspace());
        self.update(|run| {
            let (ready, wake_blocked) = run.ready_with(now, &cfg);
            if wake_blocked {
                let _ = run.rate_limits.can_wake(now, &cfg);
            } else if ready.is_empty() {
                run.rate_limits.prune(now, &cfg);
            }
            Ok(ready)
        })
    }

    /// Undo a claim whose agent never ran. The member goes back to where it was
    /// and keeps its work. One that never worked fails after some attempts, so
    /// that nothing waits for it.
    pub fn release_launch(&self, pid: &str, reason: &str) -> Result<(), String> {
        self.end_generation(pid, reason, End::Released)
    }

    /// The same for a start that the host refused after the claim. That says
    /// nothing about the member, so it does not count as a failed launch.
    pub fn postpone_launch(&self, pid: &str, reason: &str) -> Result<(), String> {
        self.end_generation(pid, reason, End::Postponed)
    }

    /// Undo the claim of a returned worker. The coordinator sees the error and
    /// decides, so the member fails. Its checkpoint stays.
    pub fn fail_launch(&self, pid: &str, reason: &str) -> Result<(), String> {
        self.end_generation(pid, reason, End::Returned)
    }

    /// The agent of a killed member ended, so its files are free again. An
    /// earlier agent can report late, while the latest one still works. The kill
    /// itself waits for all of them.
    pub fn member_stopped(&self, pid: &str) -> Result<(), String> {
        self.end_generation(pid, "Its agent has ended", End::Stopped)
    }

    fn end_generation(&self, pid: &str, reason: &str, end: End) -> Result<(), String> {
        let ended = self.ended(pid, reason, end);
        self.update(|run| run.end(&ended)).inspect_err(|_| {
            remember(&self.store, vec![ended]);
        })
    }

    fn ended(&self, pid: &str, reason: &str, end: End) -> Ended {
        Ended {
            run: self.id,
            pid: pid.to_owned(),
            reason: reason.chars().take(200).collect(),
            end,
        }
    }

    /// The run could not record how the agent `pid` ended.
    pub(super) fn unrecorded(&self, pid: &str, error: &str) {
        let reason = format!("Its result could not be saved: {error}");
        let ended = self.ended(pid, &reason, End::Unrecorded(self.result_waits));
        remember(&self.store, vec![ended]);
    }

    /// The run could not record that this pause ended the agent `pid`. Returns
    /// whether that is still to be done.
    pub(super) fn unrecorded_pause(&self, pid: &str, pause: &Pause) -> bool {
        let ended = self.ended(pid, &pause.to_string(), End::Paused(pause.clone()));
        remember(&self.store, vec![ended])
    }

    pub fn earlier_work(&self, name: &str) -> Result<EarlierWork, String> {
        self.update(|run| {
            let member = run.members.get(name).ok_or("Unknown member")?;
            Ok(EarlierWork {
                checkpoint: member.checkpoint.clone(),
                unfinished: member.held.is_some(),
                ran: member.ran(),
            })
        })
    }
}
