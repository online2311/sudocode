//! Whose work keeps `finish` from ending the run.
use super::one_line;
use crate::collaboration::{peer::Remote, Member, Run};

/// More members than this do not help to decide what to do next.
const NAMED: usize = 10;

impl Run {
    /// Refuse to finish before work was delivered and every member is settled,
    /// reading workspace-scoped limits from `root` for any stall hint.
    pub(in super::super) fn check_settled_in(
        &self,
        root: Option<&std::path::Path>,
    ) -> Result<(), String> {
        let open: Vec<_> = self
            .members
            .iter()
            .filter(|(_, m)| m.unresolved())
            .map(|(name, m)| self.holds_up(name, m))
            .collect();
        if open.is_empty() {
            let delivered = |m: &Member| m.role == "worker" && m.delivered();
            let has_work = self.remote.as_ref().is_some_and(Remote::confirmed)
                || self.members.values().any(delivered);
            return if has_work {
                Ok(())
            } else {
                Err("Unverified work. No worker has delivered a result.".into())
            };
        }
        let mut text = open[..open.len().min(NAMED)].join("; ");
        if open.len() > NAMED {
            text = format!("{text}; and {} more", open.len() - NAMED);
        }
        let step = if self.working() {
            " End your turn. The next result starts a new turn by itself.".to_owned()
        } else if self.is_idle() {
            match self.stall_reason_in(root) {
                (_, Some(step)) => format!(" The next step: {step}."),
                (reason, None) => format!(" {reason}"),
            }
        } else {
            String::new()
        };
        Err(format!("Unverified work. {text}.{step}"))
    }

    /// What the status says about a member that is not settled, as a sentence.
    fn holds_up(&self, name: &str, m: &Member) -> String {
        let state = match m.status.as_str() {
            _ if m.stopping => "is being stopped",
            "working" => return format!("{name} ({}) is still working", m.role),
            "queued" => "waits to start",
            "environment_blocked" => "could not run",
            "failed" => "failed",
            "blocked" => "cannot start",
            _ => "has new work",
        };
        let why = self.waits_for(name, m).map_or_else(String::new, |why| {
            format!(": {}", one_line(why.trim_end_matches('.')))
        });
        format!("{name} ({}) {state}{why}", m.role)
    }
}
