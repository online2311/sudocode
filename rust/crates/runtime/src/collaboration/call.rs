//! What waits for the coordinator: calls on the board, requests and the results
//! of members that no turn brought to it.
use super::reader::COORDINATOR;
use super::{stall::Reason, Binding, Member, Mode, Phase, Run, ENDED};
use crate::background_tasks::{BackgroundTasks, Event};
use crate::session_tasks::TaskStore;
use crate::session_writer::ExecutionOwner;
use serde_json::{json, Value};
use std::fmt::Write as _;

/// Calls that became one input for the coordinator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Called {
    /// The same for the same calls.
    pub id: String,
    pub mode: Mode,
    /// The numbers of the board posts.
    pub posts: Vec<u64>,
    /// The requests, such as `R1`.
    pub requests: Vec<String>,
    pub prompt: String,
    /// One line for a person.
    pub display: String,
    /// False if the user or the client has to start the turn.
    pub starts_turn: bool,
}

/// Where the result of an agent waits for the coordinator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResultWaits {
    /// In an input of the session, which is lost with the session.
    InQueue,
    /// Only in the run, because the client starts no turn for it.
    InRun,
}

impl Member {
    /// The agent `pid` has ended with a result.
    pub(super) fn keep_result(&mut self, pid: &str, waits: Option<ResultWaits>) {
        match waits {
            Some(ResultWaits::InQueue) => self.queued_results.push(pid.to_owned()),
            Some(ResultWaits::InRun) => self.unread_results.push(pid.to_owned()),
            None => {}
        }
    }
}

impl Run {
    /// How far the coordinator has read the board, for the status.
    pub(super) fn describe_reading(&self, status: &mut String) {
        if self.mode != Mode::Swarm {
            return;
        }
        let read = self.read_position(COORDINATOR);
        let _ = write!(status, "\n{COORDINATOR} read #{read}");
        let calls: Vec<_> = self
            .coordinator_calls()
            .map(|(seq, _)| format!("#{seq}"))
            .collect();
        if !calls.is_empty() {
            let _ = write!(status, " · unread calls {}", first(&calls));
        }
        self.describe_subscriptions(COORDINATOR, status);
        let unread = self.unread_posts().count();
        if unread > 0 {
            let _ = write!(status, " · {unread} unread");
        }
    }

    pub(super) fn describe_unread_of(&self, name: &str, member: &Member, status: &mut String) {
        if member.status == "killed" {
            return;
        }
        let unread = self
            .post_index
            .iter()
            .filter(|post| post.seq > member.read && self.channels.sees(name, post))
            .count();
        if unread > 0 {
            let _ = write!(status, " · {unread} unread");
        }
    }

    /// The agents whose results no turn brought to the coordinator, with their
    /// members.
    fn unread_agents(&self) -> impl Iterator<Item = (&str, &str)> {
        self.members.iter().flat_map(|(name, m)| {
            let pids = m.unread_results.iter();
            pids.map(move |pid| (name.as_str(), pid.as_str()))
        })
    }

    /// What the coordinator has not read, and how it does that.
    pub(super) fn unread(&self) -> Option<Reason> {
        let results: Vec<_> = self.unread_agents().map(result_of).collect();
        if !results.is_empty() {
            let results = first(&results);
            return Some((
                format!("Results that the coordinator has not read: {results}."),
                Some("read each one with pid_output(pid)".into()),
            ));
        }
        let posts = self.coordinator_calls();
        let posts: Vec<_> = posts
            .map(|(seq, actor)| match self.post_channel(seq) {
                Some(ch) => format!("#{seq} from @{actor} (in #{ch})"),
                None => post_of((seq, actor)),
            })
            .collect();
        (!posts.is_empty()).then(|| {
            let posts = first(&posts);
            (
                format!("Posts that call the coordinator and that it has not read: {posts}."),
                Some("read the board with swarm_read_board".into()),
            )
        })
    }

    /// What the text of [`Self::unread`] depends on.
    pub(super) fn unread_state(&self) -> Value {
        let results: Vec<_> = self.unread_agents().map(|(_, pid)| pid).collect();
        let posts = self.coordinator_calls();
        json!([results, posts.map(|(seq, _)| seq).collect::<Vec<_>>()])
    }

    /// The inputs of another session of this run are lost, so the coordinator has
    /// to read the results that waited there.
    fn recover_results(&mut self, session: &ExecutionOwner) {
        if self.owner.as_ref() != Some(session) {
            for member in self.members.values_mut() {
                member.unread_results.append(&mut member.queued_results);
            }
        }
    }

    /// The same for a session that has not resumed the run. While the other one
    /// lives, its queue still brings the results.
    pub(crate) fn recover_ended(&mut self, session: &ExecutionOwner, store: &TaskStore) {
        let owner = self.owner.as_ref();
        if !owner.is_some_and(|owner| store.is_live(owner)) {
            self.recover_results(session);
        }
    }

    /// The session `owner` executes the run from now on.
    pub(super) fn continue_in(&mut self, owner: ExecutionOwner) {
        self.recover_results(&owner);
        self.owner = Some(owner);
    }

    /// The hint at `unread_agents` for the reminder.
    pub(super) fn unread_results(&self) -> String {
        let unread: Vec<_> = self.unread_agents().map(result_of).collect();
        if unread.is_empty() {
            return String::new();
        }
        format!(
            " These agents ended, and you have not read their results: {}. Read each one with pid_output(pid).",
            unread.join(", ")
        )
    }
}

fn result_of((name, pid): (&str, &str)) -> String {
    format!("{name} (pid {pid})")
}

fn post_of((seq, actor): (u64, &str)) -> String {
    format!("#{seq} from @{actor}")
}

/// The first of `all`, so that a notice or a status has room for them.
fn first(all: &[String]) -> String {
    const SHOWN: usize = 3;
    let shown = all[..all.len().min(SHOWN)].join(", ");
    match all.len().saturating_sub(SHOWN) {
        0 => shown,
        more => format!("{shown} and {more} more"),
    }
}

impl Binding {
    pub(crate) fn is_same(&self, other: &Self) -> bool {
        self.id == other.id
    }

    pub(crate) fn sid(&self) -> &str {
        self.store.sid()
    }

    /// The run as it is now, also after a revision of its task.
    fn run_now(&self) -> Option<Run> {
        let run = self.store.collaboration().unwrap_or_else(|error| {
            tracing::warn!(%error, "could not look for calls of the coordinator");
            None
        });
        run.filter(|run| run.id == self.id)
    }

    /// The input for those of `events` that the coordinator has not dealt with.
    pub(crate) fn called(
        &self,
        events: &[Event],
        starts_turn: bool,
    ) -> Result<Option<Called>, String> {
        let run = self.store.collaboration()?.filter(|run| run.id == self.id);
        let Some(run) = run.filter(|run| run.running_in(self.store.workspace())) else {
            return Ok(None);
        };
        if run.limit().is_some() {
            return Ok(None);
        }
        let (mut posts, mut from, mut requests) = (Vec::new(), Vec::new(), Vec::new());
        // It can wait for any post, so some of these may not call it.
        let (mut calling, mut others) = (Vec::new(), Vec::new());
        // Whether a post calls was decided when it was written. Its sender knows
        // the answer, also if the coordinator has read on since.
        for (seq, actor) in run.unread_posts() {
            if events.contains(&Event::Post(seq)) {
                posts.push(seq);
                from.push(post_of((seq, actor)));
                let calls = run.post_calls_coordinator(seq);
                let kind = if calls { &mut calling } else { &mut others };
                kind.push(post_of((seq, actor)));
            }
        }
        let mut id = format!("called:{}", self.id);
        for seq in &posts {
            let _ = write!(id, ":{seq}");
        }
        for event in events {
            let Event::Request(seq) = event else { continue };
            if let Some(request) = run.awaits_coordinator(*seq) {
                let _ = write!(id, ":r{seq}");
                requests.push(request);
            }
        }
        let mut results = Vec::new();
        for (name, pid) in run.unread_agents() {
            if events.contains(&Event::Result(pid.to_owned())) {
                let _ = write!(id, ":{pid}");
                results.push(result_of((name, pid)));
            }
        }
        if posts.is_empty() && requests.is_empty() && results.is_empty() {
            return Ok(None);
        }
        let mut prompt = String::new();
        let from = (!from.is_empty()).then(|| first(&from));
        let kinds = [
            ("Board posts that call you", &calling),
            ("New board posts", &others),
        ];
        for (kind, posts) in kinds {
            if !posts.is_empty() {
                let _ = write!(prompt, "{kind}: {}. ", first(posts));
            }
        }
        if from.is_some() {
            prompt.push_str("Read the board with swarm_read_board. ");
        }
        if !requests.is_empty() {
            let _ = write!(
                prompt,
                "Requests that wait for you: {}. Read them with handoff(action=pending). ",
                requests.join(", ")
            );
        }
        if !results.is_empty() {
            let _ = write!(
                prompt,
                "Results that you have not read: {}. Read each one with pid_output(pid). ",
                results.join(", ")
            );
        }
        prompt.push_str("Then decide. If you have already dealt with this, end your turn.");
        let results = results.iter().map(|result| format!("result of {result}"));
        let what = from.into_iter().chain(requests.iter().cloned());
        let what: Vec<_> = what.chain(results).collect();
        Ok(Some(Called {
            id,
            mode: self.mode,
            posts,
            requests,
            prompt,
            display: format!("Call for the coordinator: {}", what.join(", ")),
            starts_turn,
        }))
    }

    /// The agent `pid` has ended, and its result `waits`. Returns true if that
    /// needs no turn, because the coordinator still has to deal with a call of that
    /// agent. The run then keeps the result as unread. If nobody is at work any
    /// more, no later result would continue the run. So this one is then only merged
    /// if a call still reaches the present turn. In any case `call_for_results`
    /// follows once the result can be read.
    #[must_use]
    pub fn merge_result(
        &self,
        pid: &str,
        waits: Option<ResultWaits>,
        tasks: Option<&BackgroundTasks>,
    ) -> bool {
        let follows = tasks.is_some_and(BackgroundTasks::call_reaches_turn);
        if waits != Some(ResultWaits::InQueue) {
            return false;
        }
        let merged = self.update_any(|run| {
            let mut members = run.members.iter();
            let ended = members.find(|(_, m)| m.agent_id == pid && m.delivered());
            let Some(name) = ended.map(|(name, _)| name.clone()) else {
                return Ok(false);
            };
            let calls = run.coordinator_calls().any(|(_, actor)| actor == name);
            let merged = (calls || run.awaits_answer_to(&name))
                && run.phase == Phase::Running
                && (follows || run.working())
                && run.limit().is_none()
                && !run.leaves_request(&name);
            if let Some(member) = run.members.get_mut(&name).filter(|_| merged) {
                member.queued_results.retain(|known| known != pid);
                member.unread_results.push(pid.to_owned());
            }
            Ok(merged)
        });
        merged.unwrap_or_else(|error| {
            tracing::warn!(%error, "a result gets a turn of its own");
            false
        })
    }

    /// Tell the session if the event `seq` of a member needs the coordinator. Returns what becomes of that.
    #[must_use]
    pub fn call_for_request(
        &self,
        seq: u64,
        tasks: Option<&BackgroundTasks>,
    ) -> Option<&'static str> {
        self.run_now()?.awaits_coordinator(seq)?;
        self.call_coordinator(Event::Request(seq), tasks)
    }

    pub(super) fn call_coordinator(
        &self,
        event: Event,
        tasks: Option<&BackgroundTasks>,
    ) -> Option<&'static str> {
        let tasks = tasks?;
        if self.run_now()?.limit().is_some() {
            return Some(
                "The rework limit stopped the run. The coordinator sees it in its next turn.",
            );
        }
        // The call can continue the run before the answer to its sender is read.
        let outcome = tasks.call_outcome();
        tasks.call_coordinator(self, event);
        Some(outcome)
    }

    /// The coordinator has read a result by itself, or one was merged with a call,
    /// so no turn follows for that. If nobody is at work any more, nothing else
    /// would tell it of the results that it has not read. While an agent still
    /// writes its result, that one is about to tell it.
    pub fn call_for_results(&self, tasks: Option<&BackgroundTasks>) {
        let Some(tasks) = tasks.filter(|tasks| tasks.starts_turns()) else {
            return;
        };
        let run = self.run_now().filter(|run| !run.working());
        let Some(run) = run.filter(|run| run.limit().is_none()) else {
            return;
        };
        let writes = |pid: &str| tasks.get(pid).is_some_and(|task| task.status.is_active());
        let mut agents = run.members.values().map(|m| m.agent_id.as_str());
        if agents.any(writes) || run.unread_agents().any(|(_, pid)| writes(pid)) {
            return;
        }
        for (_, pid) in run.unread_agents() {
            tasks.call_coordinator(self, Event::Result(pid.to_owned()));
        }
    }

    /// The same run for an agent that ends now. The save of its result then also
    /// notes where that waits for the coordinator.
    #[must_use]
    pub fn with_result(&self, waits: Option<ResultWaits>) -> Self {
        Self {
            result_waits: waits,
            ..self.clone()
        }
    }

    /// For the results of a run that a loaded session has not resumed. Its owner
    /// stays the same, and must not be at work in another session.
    pub(super) fn update_unowned<T>(
        &self,
        f: impl FnOnce(&mut Run) -> Result<T, String>,
    ) -> Result<T, String> {
        self.store.update_run(|slot| {
            let run = slot.as_mut().filter(|run| run.id == self.id);
            let run = run.ok_or(ENDED)?;
            if let Some(owner) = &run.owner {
                self.store.check_collaboration_owner(owner, false)?;
            }
            f(run)
        })
    }

    /// The coordinator has read the result of the agent `pid`.
    pub fn result_read(&self, pid: &str) -> Result<(), String> {
        let is_unread = |m: &Member| {
            let mut unread = m.unread_results.iter().chain(&m.queued_results);
            unread.any(|known| known == pid)
        };
        // What is not saved yet can be this result.
        if !self
            .run_now()
            .is_some_and(|run| run.has_unsaved() || run.members.values().any(is_unread))
        {
            return Ok(());
        }
        self.update_unowned(|run| {
            for member in run.members.values_mut() {
                member.unread_results.retain(|known| known != pid);
                member.queued_results.retain(|known| known != pid);
            }
            Ok(())
        })
    }
}
