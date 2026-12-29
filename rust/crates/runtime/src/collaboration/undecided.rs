//! A review that ended without a verdict. It is no result, so it neither approves
//! the work nor counts against it. Only the user continues after two in a row.
use super::Binding;
use std::fmt::{Display, Formatter};

/// Why a review has no verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Undecided {
    /// It gave none, not even when it was asked for it.
    Silent,
    /// It had no steps left, so nobody knows what it did not look at.
    StepLimit,
    /// Its reply did not end by itself, for example at the output limit.
    CutOff,
    /// It could not be asked. The next attempt pauses if this lasts, so it is no
    /// reason to stop the run.
    NoQuota,
}

impl Display for Undecided {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Silent => "it gave no verdict",
            Self::StepLimit => "it reached its step limit before it was finished",
            Self::CutOff => "its reply was cut off",
            Self::NoQuota => "its model had no quota left when it was asked for its verdict",
        })
    }
}

impl Binding {
    /// End the check `pid` without a verdict. The coordinator has to add it again,
    /// and what the check found before stays open.
    pub fn member_undecided(&self, pid: &str, why: Undecided) -> Result<(), String> {
        let ended = self.update(|run| {
            let mut members = run.members.values_mut();
            let member = members
                .find(|m| m.agent_id == pid && m.status == "working")
                .ok_or("Stale member generation")?;
            member.fail();
            member.reason = Some(why.to_string());
            // The next attempt gets what this one wrote, but open findings come first.
            if !member.has_findings() {
                member.checkpoint = Some(pid.to_owned());
            }
            member.keep_result(pid, self.result_waits);
            if why != Undecided::NoQuota {
                let (role, files) = (member.role.clone(), member.files.clone());
                run.count_undecided(&role, &files);
            }
            Ok(())
        });
        ended.inspect_err(|error| self.unrecorded(pid, error))
    }
}
