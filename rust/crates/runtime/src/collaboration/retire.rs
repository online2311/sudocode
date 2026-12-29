//! Give up a member. The run must not lose what a check found.
use super::{pause::PAUSED, wake, Member, Mode, Run};

impl Run {
    /// Whether the check `name` still needs an answer: it has findings, or an
    /// attempt at this work ended without a result. A later attempt that ends
    /// without one answers neither.
    pub(super) fn unanswered(&self, name: &str) -> bool {
        let open = |attempt: &Member| {
            attempt.revision == self.revision
                && attempt.evidence.is_none()
                && matches!(attempt.status.as_str(), "failed" | "delivered")
        };
        let retried = || {
            let mut prior = self.prior_checks.iter();
            prior.any(|(check, attempt)| check == name && open(attempt))
        };
        let check = self.members.get(name).filter(|m| m.role != "worker");
        self.mode == Mode::Teamwork
            && check.is_some_and(|check| {
                check.findings.is_some() || open(check) || (check.evidence.is_none() && retried())
            })
    }

    /// Why the coordinator cannot retire `name` now.
    pub(super) fn check_retire(&self, name: &str) -> Result<(), String> {
        let member = self.members.get(name).ok_or("Unknown member")?;
        if !self.unanswered(name) {
            return Ok(());
        }
        Err(match member.status.as_str() {
            "working" | "queued" | "blocked" | "environment_blocked" => return Ok(()),
            PAUSED if member.findings_ended() => return Ok(()),
            PAUSED => self.describe_pause(name).unwrap_or_default(),
            _ if member.findings.is_some() => format!("{} {name} needs no retiring. Its findings stay on record, so that rejected content cannot come back. They do not block finish once a new {} approved corrected work. If they do not hold, add the same check again with a revised brief.", member.title(), member.role),
            _ => "Add the unresolved check again before you retire it".into(),
        })
    }

    /// Retire `name`, or end only its present attempt if the check still needs
    /// an answer. Returns the agent to stop.
    pub(super) fn retire(&mut self, name: &str) -> Result<String, String> {
        self.check_retire(name)?;
        let unanswered = self.unanswered(name);
        let member = self.members.get_mut(name).ok_or("Unknown member")?;
        let working = member.status == "working";
        if unanswered {
            member.fail();
            member.reason = Some("stopped, its earlier result stays on record".into());
        } else {
            member.status = "killed".into();
            member.pending = None;
            member.work = wake::Work::default();
        }
        member.stopping |= working;
        Ok(member.agent_id.clone())
    }
}
