//! Tell the user once why nobody works on a run that is not finished.
use super::{exact, peer, Binding, Member, Mode, Phase, Run, TaskStore};
use crate::background_tasks::BackgroundTasks;
use serde_json::json;
use sha2::{Digest, Sha256};

/// A run that continues only when the user acts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stalled {
    pub mode: Mode,
    pub reason: String,
    /// False if the run was stopped for good.
    pub can_resume: bool,
}

impl Stalled {
    /// One line for a person.
    #[must_use]
    pub fn notice(&self) -> String {
        let slash = self.mode.slash();
        if !self.can_resume {
            return format!("{slash} · stopped · {}", self.reason);
        }
        format!(
            "{slash} · nobody is at work · {} Use {slash} resume to continue.",
            self.reason
        )
    }
}

/// Reasons can quote commands and errors, so keep them short and on one line.
pub(super) fn one_line(text: &str) -> String {
    shorten(text, 240)
}

/// At most `bytes` of `text`, and a mark if something is missing.
fn shorten(text: &str, bytes: usize) -> String {
    let line = exact::line(text);
    let mut short: String = line.chars().filter(|c| !c.is_control()).collect();
    short.truncate(short.floor_char_boundary(bytes));
    if short.len() < line.len() {
        short.push('…');
    }
    short
}

impl Run {
    /// The user has to know that loading the session stopped this run.
    pub(crate) fn stop_unreported(&self) -> bool {
        self.stop_unreported
    }

    /// Whether nothing moves this run. `reporting` tells whether the result of
    /// an agent is still on its way, which starts the next turn by itself.
    fn stalls(&self, reporting: &dyn Fn(&str) -> bool) -> bool {
        self.phase == Phase::Running
            && !self.members.is_empty()
            && !self.working()
            && self.limit().is_none()
            && self.remote.as_ref().is_none_or(peer::Remote::permits)
            && !self.members.values().any(|m| reporting(&m.agent_id))
    }

    /// Changes whenever the members, their calls or the work change.
    fn stall_state(&self) -> String {
        let members: Vec<_> = self
            .members
            .iter()
            .map(|(name, m)| {
                json!([
                    name,
                    m.status,
                    m.generation,
                    m.pending,
                    m.work.new,
                    m.evidence.is_some()
                ])
            })
            .collect();
        let state = json!([
            self.revision,
            self.specs.len(),
            members,
            self.requests.count()
        ]);
        format!("{:x}", Sha256::digest(state.to_string()))
    }

    fn stall_reason(&self) -> String {
        let find = |test: &dyn Fn(&Member) -> bool| self.members.iter().find(|(_, m)| test(m));
        let why = |m: &Member| {
            let reason = m.reason.as_ref();
            reason.map_or_else(String::new, |reason| format!(": {reason}"))
        };
        if let Some((name, m)) = find(&Member::taken_over) {
            let why = match self.can_continue(m) {
                Ok(()) => "waits for the next turn".into(),
                Err(why) => format!("cannot continue: {why}"),
            };
            let line = format!(
                "The {} {name} stopped when you took control and {why}",
                m.role
            );
            return format!("{}.", line.trim_end_matches('.'));
        }
        // The notice of the pause already gave the reason and the way out.
        if let Some((name, m)) = find(&Member::paused) {
            return format!("The {} {name} is paused.", m.role);
        }
        if let Some((name, _)) = find(&Member::holding) {
            return format!(
                "Worker {name} failed and holds its files until it is returned or retired."
            );
        }
        if let Some((name, m)) = find(&|m| m.status == "environment_blocked") {
            return format!("Check {name} could not run{}.", why(m));
        }
        let blocked = self
            .members
            .iter()
            .find_map(|(name, m)| Some((name, self.blocked_by(name, m)?)));
        if let Some((name, cause)) = blocked {
            return format!("Member {name} is {cause}.");
        }
        if let Some((name, m)) = find(&|m| m.status == "failed" && !m.findings_ended()) {
            return format!("Member {name} failed{}.", why(m));
        }
        let ready: Vec<_> = self
            .ready()
            .into_iter()
            .map(|name| {
                let member = &self.members[&name];
                match (&member.reason, member.pending) {
                    (Some(reason), _) => format!("{name} ({reason})"),
                    (None, Some(seq)) => format!("{name} (called by #{seq})"),
                    (None, None) => name,
                }
            })
            .collect();
        if !ready.is_empty() {
            return format!("Ready but not started: {}.", ready.join(", "));
        }
        if let Some((name, m)) = find(&|m| m.status == "waiting" && m.has_work()) {
            return match m.pending {
                Some(seq) => {
                    format!("Worker {name} cannot answer the call in #{seq}{}.", why(m))
                }
                None => self.first_request(Some(name)).map_or_else(
                    || format!("Worker {name} cannot start its new work{}.", why(m)),
                    |request| format!("Open request {request}"),
                ),
            };
        }
        if let Some(request) = self.first_request(None) {
            return format!("Open request {request}");
        }
        if let Some((name, _)) = find(&|m| m.status == "queued") {
            return format!("Member {name} is queued and cannot start.");
        }
        let check = |m: &Member| m.role != "worker" && m.delivered();
        if let Some((name, _)) =
            find(&|m| check(m) && m.revision == self.revision && m.evidence.is_none())
        {
            return format!("Check {name} found problems or gave no evidence.");
        }
        if !self
            .members
            .values()
            .any(|m| m.role == "worker" && m.delivered())
            && !self.remote.as_ref().is_some_and(peer::Remote::confirmed)
        {
            return "No worker has delivered a result.".into();
        }
        let needed: &[&str] = match self.mode {
            Mode::Teamwork => &["reviewer", "verifier"],
            Mode::Swarm => &["verifier"],
        };
        let missing = needed.iter().find(|role| {
            !self.members.values().any(|m| {
                m.role == **role
                    && check(m)
                    && m.evidence.is_some()
                    && (m.role != "reviewer" || self.reviewed_all(m))
            })
        });
        match missing {
            Some(&"reviewer") => "No reviewer has approved all deliverables together yet.".into(),
            Some(role) => format!("No {role} has approved the work yet."),
            None => "The work is delivered but not finished.".into(),
        }
    }
}

/// Whether the result of an agent is still on its way. `due` is told the agent
/// if this process started it. While the user has control of the tools, their
/// return is still to come for everybody.
pub(crate) fn reporting<'a>(
    tasks: Option<&'a BackgroundTasks>,
    due: &'a dyn Fn(Option<&str>) -> bool,
) -> impl Fn(&str) -> bool + 'a {
    move |pid| {
        if tasks.is_some_and(BackgroundTasks::is_unsettled) {
            return true;
        }
        let task = tasks.and_then(|tasks| tasks.get(pid));
        task.as_ref().is_some_and(|task| task.status.is_active())
            || due(task.is_some().then_some(pid))
    }
}

impl TaskStore {
    /// Why loading the session stopped its run, unless the user already knows.
    pub(crate) fn report_stop(&self) -> Result<Option<Stalled>, String> {
        self.update_run(|slot| {
            Ok(slot.as_mut().and_then(|run| {
                std::mem::take(&mut run.stop_unreported).then(|| Stalled {
                    mode: run.mode,
                    reason: run.unreadable.clone().unwrap_or_default(),
                    can_resume: false,
                })
            }))
        })
    }

    /// See [`Binding::stalled`]. For a session between two turns.
    pub fn collaboration_stalled(
        &self,
        tasks: &BackgroundTasks,
        due: &dyn Fn(Option<&str>) -> bool,
    ) -> Result<Option<Stalled>, String> {
        let run = self.collaboration()?;
        let running = run.filter(|run| run.running_in(self.workspace()));
        running.map_or(Ok(None), |run| {
            run.bind(self.clone()).stalled(&reporting(Some(tasks), due))
        })
    }
}

impl Binding {
    /// Why this run stands still, unless the user already knows. The run keeps
    /// what was shown, so a restart does not repeat it.
    pub fn stalled(&self, reporting: &dyn Fn(&str) -> bool) -> Result<Option<Stalled>, String> {
        let due = |run: &Run| {
            run.id == self.id
                && run.stalls(reporting)
                && run.stall_notice.as_ref() != Some(&run.stall_state())
        };
        // Members that end without a saved change look busy until the next one.
        let look = |run: &Run| run.has_unsaved() || due(run);
        if !self.store.collaboration()?.as_ref().is_some_and(look) {
            return Ok(None);
        }
        self.store.update_run(|slot| {
            let Some(run) = slot.as_mut().filter(|run| due(run)) else {
                return Ok(None);
            };
            run.stall_notice = Some(run.stall_state());
            Ok(Some(Stalled {
                mode: run.mode,
                // Room for a request with the way out and who waits for whom.
                reason: shorten(&run.stall_reason(), 480),
                can_resume: true,
            }))
        })
    }
}
