//! A pause ends an attempt without a result and without a failure. The member
//! keeps its files, and the run cannot finish before the coordinator returns or
//! retires it.
use super::{findings::OMIT_FILES, takeover::TakeOver, Binding, Member, Run};
use crate::{ExhaustedQuota, ModelSwitch};
use serde::{Deserialize, Serialize};
use std::fmt::{Display, Formatter};

pub(super) const PAUSED: &str = "paused";

/// Why a member is paused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cause", rename_all = "snake_case")]
pub enum Pause {
    Quota(ExhaustedQuota),
    /// The user took control of the tools.
    User(TakeOver),
}

impl Display for Pause {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Quota(quota) => write!(f, "{quota}"),
            Self::User(taken) => write!(f, "{taken}"),
        }
    }
}

impl Member {
    pub(super) fn paused(&self) -> bool {
        self.status == PAUSED
    }

    /// Whether it needs the user before it can go on.
    pub(super) fn out_of_quota(&self) -> bool {
        self.paused() && !self.taken_over()
    }

    /// Why this member is paused and which model answers it, for its status.
    pub(super) fn notes(&self) -> impl Iterator<Item = String> + '_ {
        let pause = self.pause.as_ref().filter(|_| self.paused());
        let switch = self.model_switch.as_ref();
        pause
            .map(|pause| format!("{pause}{}", self.after_return()))
            .into_iter()
            .chain(switch.map(ToString::to_string))
    }
}

impl Run {
    /// Why `name` is paused and what can be done, or `None` if it is not.
    pub(super) fn describe_pause(&self, name: &str) -> Option<String> {
        let member = self.members.get(name).filter(|m| m.paused())?;
        let why = member.notes().next().unwrap_or_default();
        let (keeps, again) = if member.role == "worker" {
            (" and keeps its files", format!("return {name}"))
        } else {
            ("", "add the same check again".to_owned())
        };
        let role = &member.role;
        let otherwise = if !self.unanswered(name) || member.findings_ended() {
            "Otherwise kill it.".to_owned()
        } else if member.has_findings() {
            let checked = member.checked_files();
            // A check that covers less does not end them, and the run needs a
            // review of everything anyway.
            let files = match member.files.len() {
                count if count == 0 || role == "reviewer" => OMIT_FILES.to_owned(),
                1 => format!("Give it the same file: {checked}."),
                _ => format!("Give it every file that {name} checked, corrected or not: {checked}. If all of them were corrected, several {role}s can share them."),
            };
            format!("Its findings are open, so it cannot be retired before they end. To go on without it, return the work to its worker, then add a {role} with a new name. {files} Once the corrected work is approved, kill {name}.")
        } else {
            format!("Its earlier attempt gave no result for this work, so it cannot be retired before the work is returned to its worker. To go on without it, do that, then kill {name} and add a {role} with a new name.")
        };
        let way_on = match (member.taken_over(), member.comes_back()) {
            (true, true) => "Leave it as it is until then.".to_owned(),
            (true, false) => format!("It has no attempts left to do so, therefore {again}."),
            (false, _) => format!("Once that is resolved, {again}."),
        };
        Some(format!(
            "The {role} {name} is paused{keeps}: {why}. {way_on} {otherwise}"
        ))
    }

    /// End the generation `pid` with a pause. Returns what the coordinator has
    /// to know.
    pub(super) fn pause(&mut self, pid: &str, pause: &Pause) -> Result<String, String> {
        let mut members = self.members.iter_mut();
        let (name, member) = members
            .find(|(_, m)| m.agent_id == pid && m.status == "working")
            .ok_or("Stale member generation")?;
        member.fail();
        member.status = PAUSED.into();
        member.reason = None;
        member.pause = Some(pause.clone());
        let name = name.clone();
        Ok(self.describe_pause(&name).unwrap_or_default())
    }
}

impl Binding {
    /// End a generation that cannot continue for now. A pause that could not be
    /// saved is one as well, and the next change records it. Returns what the
    /// coordinator has to know, or an error if the member no longer works.
    pub fn pause(&self, pid: &str, pause: &Pause) -> Result<String, String> {
        self.update(|run| run.pause(pid, pause)).or_else(|error| {
            if !self.unrecorded_pause(pid, pause) {
                return Err(error);
            }
            Ok(format!("This member is paused: {pause}. This is not saved yet: {error}. Look at the status before you continue."))
        })
    }

    /// Record which model answers this member from now on.
    pub fn record_model_switch(&self, pid: &str, switch: &ModelSwitch) -> Result<(), String> {
        self.update(|run| {
            let mut members = run.members.values_mut();
            let member = members
                .find(|m| m.agent_id == pid && m.status == "working")
                .ok_or("Stale member generation")?;
            member.model_switch = Some(switch.clone());
            Ok(())
        })
    }
}
