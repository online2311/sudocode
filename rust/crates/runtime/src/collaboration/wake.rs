//! Which members can start now, and what a direct call between them needs.
use super::{admits, Binding, Member, Run, ROLES};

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

impl Member {
    /// Whether this waiting worker has unread calls and may run again.
    fn called(&self) -> bool {
        self.role == "worker"
            && self.status == "waiting"
            && self.pending.is_some()
            && self.generation < 64
    }
}

impl Run {
    /// Eligible members that can all start now, beside each other. Checks come
    /// after the work.
    pub(super) fn ready(&self, eligible: impl Fn(&Member) -> bool) -> Vec<String> {
        if self.limit().is_some() {
            return Vec::new();
        }
        let mut active: Vec<_> = self.members.values().filter(|m| m.at_work()).collect();
        let mut ready = Vec::new();
        let in_order = ROLES
            .iter()
            .flat_map(|role| self.members.iter().filter(move |(_, m)| m.role == *role));
        for (name, m) in in_order.filter(|(_, m)| eligible(m)) {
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
}

impl Binding {
    /// Waiting workers that post `seq` or a later one calls and that can start
    /// now. The others keep their call for the next coordinator turn.
    pub fn called_members(&self, seq: u64) -> Result<Vec<String>, String> {
        self.update(|run| {
            Ok(run.ready(|m| m.status == "waiting" && m.pending.is_some_and(|call| call >= seq)))
        })
    }

    /// Undo a direct wake whose agent never ran. The call stays pending.
    pub fn release_call(&self, pid: &str) -> Result<(), String> {
        self.update(|run| {
            let member = run
                .members
                .values_mut()
                .find(|m| m.agent_id == pid && m.status == "working")
                .ok_or("Stale member generation")?;
            member.status = "waiting".into();
            member.staged_read = None;
            // The generation stays counted, which bounds repeated attempts.
            member.failed_launches += 1;
            if let Some(previous) = member.past_agent_ids.pop() {
                member.agent_id = previous;
            }
            Ok(())
        })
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
