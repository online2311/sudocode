//! Which members can start now, and what became of a call.
use super::{admits, Binding, DepState, Member, Mode, Run, ROLES};
use serde::{Deserialize, Serialize};
use std::sync::{Mutex, MutexGuard, PoisonError};
use uuid::Uuid;

/// What a worker has from its earlier attempts.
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
}

/// Work of a member that no board post shows.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct Work {
    /// No generation has taken it yet.
    pub(super) new: bool,
    /// The current generation took it. A checkpoint settles it.
    pub(super) taken: bool,
}

impl Work {
    pub(super) fn take(&mut self) {
        self.taken |= std::mem::take(&mut self.new);
    }

    /// Give back what the current generation took but did not settle.
    pub(super) fn keep(&mut self) {
        self.new |= std::mem::take(&mut self.taken);
    }
}

/// A claim whose agent never ran.
struct Claim {
    run: Uuid,
    pid: String,
    reason: String,
    /// The member fails instead of going back to where it was.
    fails: bool,
}

/// Claims that could not be undone, because the session could not be saved.
/// Without this their members would look busy until the process ends.
fn unsaved() -> MutexGuard<'static, Vec<Claim>> {
    static UNSAVED: Mutex<Vec<Claim>> = Mutex::new(Vec::new());
    UNSAVED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Launches in a row that may fail before a member needs the coordinator.
const LAUNCHES: u32 = 3;

impl Member {
    /// Whether this member was called and no saved result covers that yet.
    pub(super) fn has_work(&self) -> bool {
        self.pending.is_some() || self.work.new
    }

    pub(super) fn check_launches(&self) -> Result<(), String> {
        if self.lost_launches < LAUNCHES {
            return Ok(());
        }
        Err(format!(
            "Its last {LAUNCHES} launches failed. Return it to start it again."
        ))
    }

    /// Whether this waiting worker has new work and may run again.
    fn called(&self) -> bool {
        self.role == "worker"
            && self.status == "waiting"
            && self.has_work()
            && self.generation < 64
            && self.check_launches().is_ok()
    }
}

impl Run {
    /// Members that can all start now, beside each other. Checks come after the
    /// work.
    pub(super) fn ready(&self) -> Vec<String> {
        if self.limit().is_some() {
            return Vec::new();
        }
        let mut active: Vec<_> = self.members.values().filter(|m| m.at_work()).collect();
        let mut ready = Vec::new();
        let in_order = ROLES
            .iter()
            .flat_map(|role| self.members.iter().filter(move |(_, m)| m.role == *role));
        for (name, m) in in_order {
            let wakes = m.called() && self.check_holds(&m.role, &m.paths()).is_ok();
            if (wakes || self.can_start(m).is_ok())
                && admits(active.iter().copied(), &m.role, &m.paths()).is_ok()
            {
                active.push(m);
                ready.push(name.clone());
            }
        }
        ready
    }

    fn undo(&mut self, claim: &Claim) -> Result<(), String> {
        let member = self
            .members
            .values_mut()
            .find(|m| m.agent_id == claim.pid && m.status == "working")
            .ok_or("Stale member generation")?;
        // The generation stays counted. Nothing ran, so this neither adds nor
        // ends a hold on its files.
        member.failed_launches += 1;
        member.staged_read = None;
        member.return_scope = None;
        member.work.keep();
        if claim.fails {
            member.status = "failed".into();
            member.reason = Some(claim.reason.clone());
            return Ok(());
        }
        member.lost_launches += 1;
        let launches = member.check_launches();
        member.status = match &launches {
            _ if member.checkpoint.is_some() => "waiting",
            Ok(()) => "queued",
            Err(_) => "failed",
        }
        .into();
        member.agent_id = member.past_agent_ids.pop().unwrap_or_default();
        member.reason = Some(match launches {
            Ok(()) => format!("Could not start: {}", claim.reason),
            Err(limit) => format!("{limit} {}", claim.reason),
        });
        Ok(())
    }

    /// See [`Binding::call_worker`]. For a caller that commits more with it.
    pub(super) fn call_worker(&mut self, name: &str) -> Result<(), String> {
        let member = self
            .members
            .get_mut(name)
            .filter(|m| m.role == "worker" && m.status != "killed")
            .ok_or_else(|| format!("Unknown worker: {name}"))?;
        member.work.new = true;
        Ok(())
    }

    /// What the user and the coordinator see. A finished Teamwork worker has
    /// delivered, although it can continue.
    pub(super) fn shown_status<'a>(&self, member: &'a Member) -> &'a str {
        match member.status.as_str() {
            "waiting" if self.mode == Mode::Teamwork => "delivered",
            status => status,
        }
    }

    /// Why a member does not work, as far as the run knows.
    pub(super) fn waits_for(&self, member: &Member) -> Option<String> {
        let waits = matches!(member.status.as_str(), "queued" | "waiting");
        self.blocked_by(member)
            .or_else(|| self.limit().filter(|_| waits))
            .or_else(|| self.held_up(member))
            .or_else(|| member.reason.clone())
    }

    fn waiting(&self, name: &str, member: &Member) -> Waiting {
        let status = member.status.as_str();
        let refused = status == "waiting" && member.generation >= 64;
        let reason = match status {
            _ if refused => Some("Its wake budget is exhausted.".into()),
            "working" => Some("It is at work and continues with this afterwards.".into()),
            "queued" | "blocked" | "waiting" => self
                .waits_for(member)
                .or_else(|| self.upstream(member))
                .or_else(|| self.admits(&member.role, &member.paths()).err()),
            _ => {
                let why = member.reason.as_ref();
                let why = why.map_or_else(String::new, |why| format!(" ({why})"));
                Some(format!("It is {status}{why}. Return it to continue."))
            }
        };
        Waiting {
            name: name.to_owned(),
            refused,
            reason,
        }
    }

    /// The unfinished members that a queued one waits for.
    fn upstream(&self, member: &Member) -> Option<String> {
        if member.status != "queued" || self.dep_state(member) != DepState::Pending {
            return None;
        }
        let open = |name: &&String| {
            let upstream = self.members.get(*name);
            upstream.is_some_and(|m| matches!(m.status.as_str(), "working" | "queued"))
        };
        let names: Vec<_> = member.depends_on.iter().filter(open).cloned().collect();
        Some(format!("It waits for {}.", names.join(", ")))
    }
}

impl Binding {
    /// Give a worker work that no board post shows, such as a request. It starts
    /// with the next evaluation of the members that can run.
    pub fn call_worker(&self, name: &str) -> Result<(), String> {
        self.update(|run| run.call_worker(name))
    }

    /// The workers with a call from post `seq` or a later one, and why each has
    /// not started on it.
    pub fn called_since(&self, seq: u64) -> Result<Vec<Waiting>, String> {
        self.update(|run| {
            let called = run
                .members
                .iter()
                .filter(|(_, m)| m.pending.is_some_and(|call| call >= seq));
            Ok(called.map(|(name, m)| run.waiting(name, m)).collect())
        })
    }

    /// Queued members that can all start now, and waiting ones that can all be
    /// woken. Launching one that would be refused leaves a failed job behind, so
    /// conflicting members stay as they are. Checks come after the work.
    pub fn ready_members(&self) -> Result<Vec<String>, String> {
        let undone = self.take_undone();
        let ready = self.update(|run| {
            for claim in &undone {
                // A stop or a kill can have settled it already.
                let _ = run.undo(claim);
            }
            Ok(run.ready())
        });
        if ready.is_err() {
            unsaved().extend(undone);
        }
        ready
    }

    /// Undo a claim whose agent never ran. The member goes back to where it was
    /// and keeps its work. One that never worked fails after some attempts, so
    /// that nothing waits for it.
    pub fn release_launch(&self, pid: &str, reason: &str) -> Result<(), String> {
        self.undo_claim(pid, reason, false)
    }

    /// Undo the claim of a returned worker or a retried check. The coordinator
    /// sees the error and decides, so the member fails. Its checkpoint stays.
    pub fn fail_launch(&self, pid: &str, reason: &str) -> Result<(), String> {
        self.undo_claim(pid, reason, true)
    }

    fn undo_claim(&self, pid: &str, reason: &str, fails: bool) -> Result<(), String> {
        let claim = Claim {
            run: self.id,
            pid: pid.to_owned(),
            reason: reason.chars().take(200).collect(),
            fails,
        };
        self.update(|run| run.undo(&claim))
            .inspect_err(|_| unsaved().push(claim))
    }

    fn take_undone(&self) -> Vec<Claim> {
        let mut claims = unsaved();
        let (own, others) = claims.drain(..).partition(|claim| claim.run == self.id);
        *claims = others;
        own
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
