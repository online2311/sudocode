//! Tell the user once why nobody works on a run that is not finished.
use super::{
    exact, is_control, peer, reader::COORDINATOR, requests::Room, Binding, Member, Mode, Phase,
    Run, TaskStore,
};
use crate::agent_mailbox::neutralize_untrusted_markup;
use crate::background_tasks::BackgroundTasks;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::fmt::Write as _;

mod channels;
mod missing;
mod unsettled;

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

/// Why nobody works, and a step for the coordinator if the reason names none.
pub(super) type Reason = (String, Option<String>);

/// Reasons can quote commands and errors, so keep them short, on one line and with
/// nothing hidden.
#[must_use]
pub fn one_line(text: &str) -> String {
    shorten(text, 240)
}

/// At most `bytes` of `text`, and a mark if something is missing.
fn shorten(text: &str, bytes: usize) -> String {
    let mut line = exact::name(text);
    if line.len() > bytes {
        line.truncate(line.floor_char_boundary(bytes));
        line.push('…');
    }
    line
}

impl Run {
    /// The user has to know that loading the session stopped this run.
    pub(crate) fn stop_unreported(&self) -> bool {
        self.stop_unreported
    }

    /// Whether nobody works on this run, although it is not finished.
    fn is_idle(&self) -> bool {
        self.phase == Phase::Running
            && !self.members.is_empty()
            && !self.working()
            && self.limit().is_none()
            && self.remote.as_ref().is_none_or(peer::Remote::permits)
    }

    fn active_wake_cooldown_in(&self, root: Option<&std::path::Path>) -> Option<(u64, String)> {
        if self.phase != Phase::Running || self.cooldown_blocked_member().is_none() {
            return None;
        }
        let cfg = super::limits::config_for(root);
        self.rate_limits
            .active_wake_cooldown(super::limits::now_ms(), &cfg)
    }

    /// Whether nothing moves this run. `reporting` tells whether the result of
    /// an agent is still on its way, which starts the next turn by itself.
    fn stalls_in(&self, reporting: &dyn Fn(&str) -> bool, root: Option<&std::path::Path>) -> bool {
        if self.active_wake_cooldown_in(root).is_some() {
            return false;
        }
        let run_idle = self.is_idle() && !self.members.values().any(|m| reporting(&m.agent_id));
        let chan_stalled = self.phase == Phase::Running
            && self.limit().is_none()
            && self.channel_stall_unreported(reporting).is_some();
        run_idle || chan_stalled
    }

    /// Add to the status why nobody works. A result in the queue of the session
    /// starts a turn by itself. The reminder of that turn does not look at this,
    /// because it is written before the turn has the result.
    pub(super) fn describe_stall_in(&self, root: Option<&std::path::Path>, status: &mut String) {
        if let Some((_, reason)) = self.active_wake_cooldown_in(root) {
            let _ = write!(status, "\nScheduled wait: {}", exact::line(&reason));
            return;
        }
        let mut members = self.members.values();
        if self.is_idle() && members.all(|m| m.queued_results.is_empty()) {
            let _ = write!(status, "\nNobody is at work: {}", self.stall_text_in(root));
        } else if self.phase == Phase::Running && self.limit().is_none() {
            if let Some((_, reason)) = self.channel_stall() {
                let _ = write!(status, "\nChannel stalled: {}", format_reason(reason));
            }
        }
    }

    /// The same for the reminder of the coordinator. It does not name members that
    /// start with the turn.
    pub(super) fn stall_hint_in(&self, root: Option<&std::path::Path>) -> String {
        if self.active_wake_cooldown_in(root).is_some() {
            return String::new();
        }
        if self.is_idle() && self.ready_in(root).is_empty() {
            let text = json!(neutralize_untrusted_markup(&self.stall_text_in(root)));
            return format!(" Nobody is at work now: {text} Act on that first, unless the user asks for something else. If only the user can decide, say what you need and end your turn.");
        }
        if self.phase == Phase::Running && self.limit().is_none() {
            if let Some((_, reason)) = self.channel_stall() {
                let text = json!(neutralize_untrusted_markup(&format_reason(reason)));
                return format!(" Channel stalled now: {text} Act on that first, unless the user asks for something else.");
            }
        }
        String::new()
    }

    /// Changes whenever the members, their calls, the work, the requests or what
    /// the coordinator has not read change. The room that is left also decides what
    /// the text names, but is no part of this, because each saved word changes it. So
    /// a run that fills up without any other change gets no second notice. The
    /// status and the reminder always have the present text.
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
            self.requests_state(),
            self.unread_state(),
            self.channel_stall_state()
        ]);
        format!("{:x}", Sha256::digest(state.to_string()))
    }

    /// The reason and the next step. A long reason must not hide the step.
    fn stall_text_in(&self, root: Option<&std::path::Path>) -> String {
        format_reason(self.stall_reason_in(root))
    }

    /// Why nobody works, and what the coordinator can do about it if the reason
    /// does not say that. Whoever can go on without the coordinator comes first.
    fn stall_reason_in(&self, workspace: Option<&std::path::Path>) -> Reason {
        let room = Room::of(self);
        let open = || {
            let request = self.first_request(None, &room)?;
            Some((format!("Open request {request}"), None))
        };
        self.starting_in(workspace)
            .or_else(|| self.stuck_member(&room))
            .or_else(|| self.unread())
            .or_else(open)
            .or_else(|| self.paused(&room, |m| m.role == "worker"))
            .or_else(|| self.channel_stall().map(|(_, reason)| reason))
            .unwrap_or_else(|| {
                let (reason, step) = self.missing(&room);
                (reason, Some(step))
            })
    }

    /// Who starts with the next turn.
    fn starting_in(&self, root: Option<&std::path::Path>) -> Option<Reason> {
        let mut members = self.members.iter();
        if let Some((name, m)) = members.find(|(name, m)| self.can_continue(name, m).is_ok()) {
            // The run does not know whether the user still has control.
            let why = "continues once the tools are returned, at the latest with the next turn";
            return Some((stopped(name, m, why), None));
        }
        let ready: Vec<_> = self
            .ready_in(root)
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
            let ready = ready.join(", ");
            return Some((format!("Ready to start with the next turn: {ready}."), None));
        }
        None
    }

    /// A member that has no quota left. The coordinator cannot do anything about
    /// that, so what it can do comes first.
    fn paused(&self, room: &Room<'_>, which: fn(&Member) -> bool) -> Option<Reason> {
        let mut members = self.members.iter();
        let (name, m) = members.find(|(_, m)| m.out_of_quota() && which(m))?;
        let step = self.way_past(name, room);
        let step = step.unwrap_or_else(|| self.go_without(name, room));
        Some((format!("The {} {name} is paused.", m.role), Some(step)))
    }

    /// The member that keeps the run from going on, and the way on. One without
    /// any is left out, because an open request has to be settled first then.
    fn stuck_member(&self, room: &Room<'_>) -> Option<Reason> {
        let answered = self.check_requests().is_ok();
        let way = |name: &str, m: &Member| {
            let without = || self.go_without(name, room);
            // An answer does not bring back what a blocked member depends on.
            let settled = m.status == "blocked" || answered;
            self.way_past(name, room).or_else(|| settled.then(without))
        };
        let stuck = |reason: &dyn Fn(&str, &Member) -> Option<String>| {
            let mut members = self.members.iter();
            members.find_map(|(name, m)| Some((reason(name, m)?, Some(way(name, m)?))))
        };
        let why = |m: &Member| {
            let reason = m.reason.as_ref();
            reason.map_or_else(String::new, |reason| format!(": {reason}"))
        };
        // Whoever comes back is held up by another member or by a request.
        let spent = |name: &str, m: &Member| {
            let why = self
                .can_continue(name, m)
                .err()
                .filter(|_| m.taken_over() && !m.comes_back())?;
            Some(stopped(name, m, &format!("cannot continue: {why}")))
        };
        let holding = |name: &str, m: &Member| {
            let failed = m.holding() && !m.out_of_quota();
            failed.then(|| {
                format!("Worker {name} failed and holds its files until it is returned or retired.")
            })
        };
        let no_environment = |name: &str, m: &Member| {
            let blocked = m.status == "environment_blocked";
            blocked.then(|| format!("Check {name} could not run{}.", why(m)))
        };
        // The run finishes without one that is not required.
        let blocked = |name: &str, m: &Member| {
            let cause = self.blocked_by(name, m).filter(|_| m.unresolved())?;
            Some(format!("Member {name} is {cause}."))
        };
        let failed = |name: &str, m: &Member| {
            let failed = m.status == "failed" && m.unresolved();
            failed.then(|| format!("Member {name} failed{}.", why(m)))
        };
        let called = |name: &str, m: &Member| {
            // The pause itself is the reason then, and what the coordinator can do
            // comes before it.
            let pause = self.obstacle(name).map(|name| &self.members[name]);
            if m.status != "waiting" || !m.has_work() || pause.is_some_and(Member::out_of_quota) {
                return None;
            }
            Some(match m.pending {
                Some(seq) => {
                    let ch = self
                        .post_channel(seq)
                        .map_or_else(String::new, |ch| format!(" (in #{ch})"));
                    format!(
                        "Worker {name} cannot answer the call in #{seq}{ch}{}.",
                        why(m)
                    )
                }
                None => format!("Worker {name} cannot start its new work{}.", why(m)),
            })
        };
        let asked = || {
            let mut members = self.members.iter();
            let (name, _) = members
                .find(|(_, m)| m.status == "waiting" && m.has_work() && m.pending.is_none())?;
            let request = self.first_request(Some(name), room)?;
            Some((format!("Open request {request}"), None))
        };
        stuck(&no_environment)
            .or_else(|| stuck(&spent))
            .or_else(|| stuck(&holding))
            .or_else(|| stuck(&blocked))
            .or_else(|| stuck(&failed))
            .or_else(asked)
            .or_else(|| stuck(&called))
    }
}

/// Format a reason and optional step within `480` bytes.
fn format_reason((reason, step): Reason) -> String {
    const BYTES: usize = 480;
    let step = step.map(|step| format!(" The next step is for {COORDINATOR}: {step}."));
    let step = step.unwrap_or_default();
    shorten(&reason, BYTES.saturating_sub(step.len())) + &step
}

/// The user interrupted `m`, and `why` tells what becomes of it.
fn stopped(name: &str, m: &Member, why: &str) -> String {
    let (role, why) = (&m.role, why.trim_end_matches('.'));
    format!("The {role} {name} stopped when the user took control and {why}.")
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

pub(super) const LEFT: &str = "The process that ran the active members ended.";

impl Run {
    /// What the views show for a member that was working when its process ended. Its
    /// saved status changes only when the user resumes the run. One that the user had
    /// paused goes on to show that.
    pub(super) fn left_status(&self, member: &Member) -> Option<&'static str> {
        let ended = self.left && member.status == "working";
        ended.then_some("ended with its process")
    }

    /// Tell the coordinator that no member works, in a session that only shows the run.
    pub(super) fn left_hint(&self) -> String {
        if !self.left {
            return String::new();
        }
        format!(" {}", left_members(self.mode))
    }
}

/// What a coordinator has to know about the members after the process that ran them ended.
pub(super) fn left_members(mode: Mode) -> String {
    let (slash, tool) = (mode.slash(), mode.tool());
    format!("The process that ran the {slash} run ended, and its members that were at work ended with it. None of them works any more, and none will report, so do not wait for them and do not call them working. Only the user can continue the run without them, with {slash} resume, or end it with {slash} stop. Tell the user that, and do not call {tool} or the board before.")
}

impl TaskStore {
    /// Makes this session the one that commands `run`, for a command that changes it.
    /// Members at work in a process that ended are interrupted, and only by `resume`.
    pub(super) fn take_command(&self, run: &mut Run, args: &str) -> Result<bool, String> {
        let terminal_cleanup = matches!(args, "stop" | "abandon");
        if is_control(args) && !terminal_cleanup {
            return Ok(false);
        }
        let owner = self.collaboration_owner()?;
        let mut reclaimed = false;
        if let Some(previous) = &run.owner {
            self.check_collaboration_owner(previous, terminal_cleanup)?;
            if previous != &owner && terminal_cleanup {
                reclaimed = true;
                for member in run.members.values_mut() {
                    member.stopping = false;
                }
            } else if previous != &owner && !terminal_cleanup && run.left_members() {
                if args != "resume" && run.phase == Phase::Running {
                    let slash = run.mode.slash();
                    return Err(format!(
                        "{LEFT} Use {slash} resume to continue without them, or {slash} stop."
                    ));
                }
                run.interrupt();
            }
        }
        run.continue_in(owner);
        Ok(reclaimed)
    }

    /// Whether the process that ran the members at work in `run` ended, so that they
    /// ended with it. It stays true until the run is resumed or stopped.
    pub(super) fn left_by_process(&self, run: &Run) -> Result<bool, String> {
        let left = run.phase == Phase::Running && run.left_members();
        let Some(owner) = run.owner.as_ref().filter(|_| left) else {
            return Ok(false);
        };
        Ok(*owner != self.collaboration_owner()?
            && self.check_collaboration_owner(owner, false).is_ok())
    }

    /// Tell a person who opens this session that its run was interrupted.
    pub fn collaboration_interrupted(&self) -> Result<Option<Stalled>, String> {
        let run = self.collaboration()?;
        let Some(run) = run.filter(|run| run.running_in(self.workspace())) else {
            return Ok(None);
        };
        Ok(self.left_by_process(&run)?.then(|| Stalled {
            mode: run.mode,
            reason: LEFT.into(),
            can_resume: true,
        }))
    }

    /// The reminder for the coordinator of `run`, as this session sees the run.
    pub(crate) fn reminder_of(&self, run: &Run) -> String {
        let root = self.workspace();
        if self.left_by_process(run).unwrap_or(false) {
            let mut shown = run.clone();
            shown.left = true;
            return shown.reminder_in(root);
        }
        run.reminder_in(root)
    }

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
                && run.stalls_in(reporting, self.store.workspace())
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
            let reason = if run.is_idle() {
                run.stall_text_in(self.store.workspace())
            } else if let Some((_, chan_reason)) = run.channel_stall_unreported(reporting) {
                format_reason(chan_reason)
            } else {
                run.stall_text_in(self.store.workspace())
            };
            Ok(Some(Stalled {
                mode: run.mode,
                reason,
                can_resume: true,
            }))
        })
    }
}
