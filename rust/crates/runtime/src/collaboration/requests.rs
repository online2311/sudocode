//! Requests that one participant has to answer before the run can finish.
//!
//! The snapshot keeps the state of each request. The texts are events in the
//! record of the run.
use super::attachments::{self, Attachment, Verifier};
use super::channels::Hears;
use super::reader::{pending_post, COORDINATOR, PAGE_BYTES};
use super::record::{short_digest, Call, EventRef, Record};
use super::stall::one_line;
use super::takeover::RETURNED;
use super::wake::GENERATIONS;
use super::{
    field, path_key, paths_overlap, Binding, DepState, Member, Mode, Phase, Run, ENDED, ROLES,
};
use crate::agent_mailbox::{neutralize_untrusted_markup, untrusted_json};
use crate::ToolDispatchContext;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::cell::Cell;
use std::collections::BTreeSet;
use std::fmt::Write as _;

mod advice;
mod missed;
mod waiver;
pub(super) use advice::Room;
pub(super) use missed::Report;
pub use waiver::{Waiver, WaiverQuestion};

/// Rounds of one request. A repeated event is no new round.
const ROUNDS: u32 = 8;
/// Unfinished requests of a run.
const OPEN: usize = 64;
/// The longest text of an event, also of a post.
pub(super) const TEXT_BYTES: usize = 4096;
/// What the snapshot needs at most for one event of a request, with a reason of
/// [`one_line`], which counts bytes and not characters.
const EVENT_BYTES: usize = 512;
/// Requests that a status names.
const SHOWN: usize = 8;
/// Events that one page looks up.
const PAGE_ITEMS: usize = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum State {
    /// Saved, and the recipient has not seen it.
    Submitted,
    /// The recipient has it.
    Pending,
    Replied,
    Rejected,
    /// The recipient cannot answer any more.
    Exception,
    Resolved,
    /// Another request took its place after the last round.
    Superseded,
    /// The user agreed to go on without an answer.
    Waived,
}

impl State {
    const fn name(self) -> &'static str {
        match self {
            Self::Submitted => "submitted",
            Self::Pending => "pending",
            Self::Replied => "replied",
            Self::Rejected => "rejected",
            Self::Exception => "exception",
            Self::Resolved => "resolved",
            Self::Superseded => "superseded",
            Self::Waived => "waived",
        }
    }

    const fn is_open(self) -> bool {
        !matches!(self, Self::Resolved | Self::Superseded | Self::Waived)
    }

    /// Whether the recipient still owes an answer.
    const fn is_unanswered(self) -> bool {
        matches!(self, Self::Submitted | Self::Pending)
    }

    const fn is_answered(self) -> bool {
        matches!(self, Self::Replied | Self::Rejected)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// Start another round.
    Ask,
    /// Go on in a new request.
    Replace,
    /// The recipient sees the request.
    Take,
    /// The agent that saw it ended without a saved result.
    Lose,
    Reply,
    Reject,
    Resolve,
    /// The recipient cannot answer any more.
    Fail,
    /// Go on without an answer.
    Waive,
}

/// What somebody is to a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum By {
    Requester,
    Recipient,
    /// The coordinator, for a request between two others, or in the place of a
    /// requester that is at rest.
    Coordinator,
    Runtime,
    User,
}

/// Every change of a request that exists. `None` changes nothing.
const fn next(state: State, step: Step, by: By) -> Option<State> {
    match (state, step, by) {
        (State::Submitted | State::Pending, Step::Take, By::Runtime) => Some(State::Pending),
        // An answer fails only if the task changed.
        (
            State::Submitted | State::Pending | State::Replied | State::Rejected,
            Step::Fail,
            By::Runtime,
        ) => Some(State::Exception),
        (State::Submitted | State::Pending, Step::Reply, By::Recipient) => Some(State::Replied),
        (State::Submitted | State::Pending, Step::Reject, By::Recipient) => Some(State::Rejected),
        (State::Pending, Step::Lose, By::Runtime)
        | (
            State::Submitted | State::Pending | State::Replied | State::Rejected | State::Exception,
            Step::Ask,
            By::Requester | By::Coordinator,
        ) => Some(State::Submitted),
        (State::Replied, Step::Resolve, By::Requester | By::Coordinator) => Some(State::Resolved),
        (
            State::Submitted | State::Pending | State::Replied | State::Rejected | State::Exception,
            Step::Replace,
            By::Requester | By::Coordinator,
        ) => Some(State::Superseded),
        (
            State::Submitted | State::Pending | State::Replied | State::Rejected | State::Exception,
            Step::Waive,
            By::User,
        ) => Some(State::Waived),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Request,
    Reply,
    Reject,
    Resolve,
    Waive,
}

impl Kind {
    const fn name(self) -> &'static str {
        match self {
            Self::Request => "request",
            Self::Reply => "reply",
            Self::Reject => "reject",
            Self::Resolve => "resolve",
            Self::Waive => "waive",
        }
    }

    const fn step(self) -> Step {
        match self {
            Self::Request => Step::Ask,
            Self::Reply => Step::Reply,
            Self::Reject => Step::Reject,
            Self::Resolve => Step::Resolve,
            Self::Waive => Step::Waive,
        }
    }
}

/// Something that a participant did with a request. The text is in the record.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Entry {
    /// Its number among all events of all requests of the run.
    seq: u64,
    round: u32,
    kind: Kind,
    actor: String,
    /// The tool call, and a digest of what it said. The same call counts once.
    call: String,
    content: String,
    /// Why it came too late. It is kept, but changed nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    late: Option<String>,
    /// The runtime took it from the final text of the actor.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    passed_on: bool,
    /// Attached workspace files with persisted size and SHA-256 digest.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    files: Vec<Attachment>,
    #[serde(flatten)]
    event: EventRef,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Request {
    number: u64,
    from: String,
    /// The only participant that can answer the current round.
    to: String,
    /// Who had to answer before, each with the last of its rounds.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    former: Vec<(u32, String)>,
    round: u32,
    /// The number of the request that it goes on for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    replaces: Option<u64>,
    spec_revision: usize,
    state: State,
    /// The generation that started with the latest event, of the member that has
    /// to act now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    seen: Option<u32>,
    /// The round whose recipient ended without an answer and was reminded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reminded: Option<u32>,
    /// Why the recipient cannot answer, or why this request is closed without a
    /// confirmed answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    entries: Vec<Entry>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct Requests {
    list: Vec<Request>,
    /// The number of the latest entry.
    seq: u64,
    /// Highest rolled-back request number above `list`, so IDs stay monotonic.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retired_number: Option<u64>,
}

impl Requests {
    pub(super) fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    fn next_number(&self) -> u64 {
        self.list
            .iter()
            .map(|r| r.number)
            .max()
            .unwrap_or(0)
            .max(self.retired_number.unwrap_or(0))
            + 1
    }

    fn allocate_number(&mut self) -> u64 {
        let next = self.next_number();
        self.retired_number = None;
        next
    }

    pub(super) fn events(&self) -> impl Iterator<Item = &EventRef> {
        let entries = self.list.iter().flat_map(|request| &request.entries);
        entries.map(|entry| &entry.event)
    }

    fn open(&self) -> impl Iterator<Item = &Request> {
        self.list.iter().filter(|request| request.state.is_open())
    }

    /// What the snapshot has to keep free, so that these can be closed.
    pub(super) fn closing_bytes(&self) -> usize {
        let events = self.list.iter().map(Request::closing_events);
        events.sum::<usize>() * EVENT_BYTES
    }

    fn entry(&self, test: impl Fn(&Entry) -> bool) -> Option<(&Request, &Entry)> {
        self.list.iter().find_map(|request| {
            let entry = request.entries.iter().find(|entry| test(entry))?;
            Some((request, entry))
        })
    }

    fn find(&self, id: &str) -> Result<usize, String> {
        let number = id.strip_prefix(['R', 'r']).unwrap_or(id).parse::<u64>();
        let position = |number| self.list.iter().position(|r| r.number == number);
        number
            .ok()
            .and_then(position)
            .ok_or_else(|| format!("Unknown request {id:?}. Look for it with action=pending."))
    }
}

impl Request {
    fn id(&self) -> String {
        format!("R{}", self.number)
    }

    fn closing_events(&self) -> usize {
        closing_events(self.state, self.round, &self.to)
    }

    /// Who had to answer that round.
    fn recipient_of(&self, round: u32) -> &str {
        let mut former = self.former.iter();
        let former = former.find(|(last, _)| round <= *last);
        former.map_or(&self.to, |(_, name)| name)
    }

    /// Whether `actor` may read that round.
    fn shows(&self, actor: &str, round: u32) -> bool {
        self.role_of(actor).is_ok() || self.recipient_of(round) == actor
    }

    fn entry_addressee(&self, entry: &Entry) -> &str {
        match entry.kind {
            Kind::Request | Kind::Resolve => self.recipient_of(entry.round),
            Kind::Reply | Kind::Reject | Kind::Waive => &self.from,
        }
    }

    /// Whether another round for `to` gives it to somebody. The coordinator can
    /// also take back what it refused, or what the task ended.
    fn moves_to(&self, to: &str) -> bool {
        to != self.to
            || (to == COORDINATOR && matches!(self.state, State::Rejected | State::Exception))
    }

    fn role_of(&self, actor: &str) -> Result<By, String> {
        if actor == self.to {
            Ok(By::Recipient)
        } else if actor == self.from {
            Ok(By::Requester)
        } else if actor == COORDINATOR {
            Ok(By::Coordinator)
        } else {
            Err(format!(
                "Not allowed: {} is between {} and {}",
                self.id(),
                self.from,
                self.to
            ))
        }
    }

    /// The only way to another state.
    fn change(&mut self, step: Step, by: By) -> Result<(), String> {
        self.state = self.check(step, by)?;
        Ok(())
    }

    /// The state after `step`, or why it does not fit.
    fn check(&self, step: Step, by: By) -> Result<State, String> {
        if let Some(state) = next(self.state, step, by) {
            return Ok(state);
        }
        let Self {
            from, to, state, ..
        } = self;
        let why = match (step, by) {
            (Step::Resolve, By::Recipient) => {
                format!("{to} cannot confirm its own answer. That is for {from}.")
            }
            (Step::Reply | Step::Reject, By::Requester | By::Coordinator) => {
                format!("Only {to} can answer it.")
            }
            (Step::Ask, By::Recipient) => format!("Only {from} or the coordinator can ask again."),
            _ => match state {
                State::Submitted | State::Pending => format!("{to} has not answered it yet."),
                State::Replied => format!("{from} has to confirm the answer."),
                State::Rejected => "It has no answer.".into(),
                State::Exception => {
                    let reason = self.reason.as_deref().unwrap_or_default();
                    format!("It has no answer: {reason}")
                }
                State::Resolved => "It is closed. Use a new request.".into(),
                State::Superseded | State::Waived => {
                    let reason = self.reason.as_deref().unwrap_or_default();
                    format!("It is closed. {reason}")
                }
            },
        };
        Err(format!(
            "{} round {} is {}. {why}",
            self.id(),
            self.round,
            state.name()
        ))
    }

    /// Who has to do something with it, if nothing went wrong.
    fn holder(&self) -> Option<&str> {
        if self.state.is_unanswered() {
            Some(&self.to)
        } else {
            self.state.is_answered().then_some(&self.from)
        }
    }

    fn needs(&self, name: &str) -> bool {
        self.holder() == Some(name)
    }

    /// `name` gets the latest event, with the start of a `generation` or on a
    /// page that it asked for. The latter does not replace the start.
    fn show(&mut self, name: &str, generation: Option<u32>) -> Result<(), String> {
        if self.needs(name) {
            self.seen = generation.or(self.seen);
            if self.state == State::Submitted {
                self.change(Step::Take, By::Runtime)?;
            }
        }
        Ok(())
    }

    /// The latest event of the current round that counts.
    fn latest(&self) -> Option<&Entry> {
        let current = |entry: &&Entry| entry.late.is_none() && entry.round == self.round;
        self.entries.iter().rev().find(current)
    }

    /// The question of `round`, once it is saved.
    fn question(&self, round: u32) -> Option<&Entry> {
        let mut entries = self.entries.iter();
        entries.find(|entry| entry.kind == Kind::Request && entry.round == round)
    }

    fn fresh(
        number: u64,
        from: String,
        to: String,
        replaces: Option<u64>,
        spec_revision: usize,
    ) -> Self {
        Self {
            number,
            from,
            to,
            former: Vec::new(),
            round: 1,
            replaces,
            spec_revision,
            state: State::Submitted,
            seen: None,
            reminded: None,
            reason: None,
            entries: Vec::new(),
        }
    }
}

/// The events that a request in this state still needs in the worst case, with
/// all that it has to keep room for.
///
/// Whatever a member does, the coordinator can take the request, answer it and
/// confirm that. This needs two events more in the last round, because a new
/// request is saved then. The first round can also be refused and asked once
/// more. The same for all rounds would keep a third of the snapshot free.
///
/// A step that needs more than was kept for it is refused if the run has no room,
/// see [`Room::holds`]. So all others together, however often they are repeated,
/// stay within what was kept. A new spec checks the room as well.
fn closing_events(state: State, round: u32, to: &str) -> usize {
    let take = if round < ROUNDS { 3 } else { 4 };
    let again = if round == 1 { 2 } else { 0 };
    let own = to == COORDINATOR;
    match state {
        State::Resolved | State::Superseded | State::Waived => 0,
        State::Replied if own => 1,
        State::Submitted | State::Pending if own => 2,
        State::Replied => take,
        State::Rejected | State::Exception => take + again,
        State::Submitted | State::Pending => take + again + 1,
    }
}

/// Who uses the tool.
struct Caller<'a> {
    name: String,
    /// Set if this agent was replaced or stopped. It has no say then, but its
    /// late answers are kept.
    past_agent: Option<&'a str>,
}

/// What a participant submits.
struct Submission<'a> {
    kind: Kind,
    text: &'a str,
    to: Option<&'a str>,
    /// The request and its round, unless this is a new one.
    target: Option<(&'a str, u32)>,
    call: &'a Call<'a>,
    /// The consent of the user, which only the host can give.
    waiver: Option<&'a Waiver>,
    /// The agent whose final text this is.
    passed_on: Option<&'a str>,
    /// Attached workspace files verified at submit.
    files: Vec<Attachment>,
}

impl<'a> Submission<'a> {
    fn of(kind: Kind, input: &'a Value, call: &'a Call<'a>) -> Result<Self, String> {
        let text = input["text"].as_str().map_or("", str::trim);
        if text.len() > TEXT_BYTES || (text.is_empty() && kind != Kind::Resolve) {
            return Err(format!("Expected a text of 1 to {TEXT_BYTES} bytes"));
        }
        let new = kind == Kind::Request && input["request_id"].is_null();
        let target = if new {
            None
        } else {
            let round = input["revision"].as_u64();
            let round = round.and_then(|round| u32::try_from(round).ok());
            let round = round.ok_or("Expected the revision of the request")?;
            Some((field(input, "request_id")?, round))
        };
        Ok(Self {
            kind,
            text,
            to: input["to"]
                .as_str()
                .map(|to| to.trim().trim_start_matches('@')),
            target,
            call,
            waiver: None,
            passed_on: None,
            files: Vec::new(),
        })
    }

    fn digest(&self) -> String {
        short_digest(&json!([
            self.kind,
            self.to,
            self.target,
            self.text,
            self.files
        ]))
    }
}

/// What [`Binding::handoff`] did.
pub enum Handoff {
    /// JSON without markup that a model could mistake for the host's.
    Page(String),
    /// An event is saved. The members can have new work now, unless `repeated`.
    Saved {
        /// For [`Binding::handoff_receipt`].
        event: u64,
        /// `run_id`, `spec_revision`, `request_id`, `revision`, `event_id`,
        /// `recipient`, `delivery` (committed or late), `execution` (queued,
        /// running, blocked, finished or none), `state`, and `reason` and
        /// `current_revision` where they apply. `replaces` names the request
        /// that a new one goes on for, and `unused_answer` an answer that no
        /// longer counts because the request went to somebody else.
        receipt: Value,
        repeated: bool,
    },
}

impl Run {
    /// End what the recipients cannot answer any more, and give back what an
    /// agent saw that ended without a result. This runs with every change of the
    /// members, so that it is saved together with that change. A status that is
    /// not named here keeps the requests of the member.
    pub(super) fn settle_requests(&mut self) {
        let mut list = std::mem::take(&mut self.requests.list);
        let mut freed = BTreeSet::new();
        for request in &mut list {
            let revised = request.spec_revision != self.specs.len();
            let reason =
                if revised && (request.state.is_unanswered() || request.state.is_answered()) {
                    Some("The task was revised since.".into())
                } else if request.state.is_unanswered() {
                    self.cannot_answer(&request.to)
                } else {
                    continue;
                };
            if let Some(reason) = reason {
                if request.change(Step::Fail, By::Runtime).is_ok() {
                    request.reason = Some(one_line(&reason));
                    freed.insert(request.to.clone());
                }
                continue;
            }
            let holder = request.holder().and_then(|name| self.members.get(name));
            let forgotten = holder
                .zip(request.seen)
                .is_some_and(|(m, generation)| !m.remembers(generation));
            if forgotten {
                request.seen = None;
                let _ = request.change(Step::Lose, By::Runtime);
            }
        }
        self.requests.list = list;
        for name in freed {
            self.call_for_requests(&name);
        }
    }

    /// Why `name` never answers unless the coordinator returns it, if it can.
    /// What to do about that is for [`Run::next_step`].
    fn cannot_answer(&self, name: &str) -> Option<String> {
        if name == COORDINATOR {
            return None;
        }
        let Some(member) = self.members.get(name) else {
            return Some(format!("{name} is no member any more."));
        };
        // A check can get the name of a worker that a new task dropped.
        if member.role != "worker" {
            return Some(format!(
                "{name} is a {}, and checks take no requests.",
                member.role
            ));
        }
        match member.status.as_str() {
            "killed" => Some(format!("{name} was retired.")),
            "failed" => {
                let why = member.reason.as_ref();
                let why = why.map_or_else(String::new, |why| format!(" ({why})"));
                Some(format!("{name} failed{why}."))
            }
            "waiting" if member.work_generations() >= GENERATIONS => {
                Some(format!("{name} used up its {GENERATIONS} runs."))
            }
            "waiting" => {
                let error = member.check_launches().err()?;
                let why = member.reason.clone().unwrap_or(error);
                Some(format!("{name} cannot start: {why}"))
            }
            _ => None,
        }
    }

    /// The requests that `name` has to act on and that no start showed it yet.
    fn unseen<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Request> {
        let list = self.requests.list.iter();
        list.filter(move |request| request.needs(name) && request.seen.is_none())
    }

    /// Call `name` for as long as a request that it has to act on needs a start.
    fn call_for_requests(&mut self, name: &str) {
        let new = self.unseen(name).next().is_some();
        let needed = self.requests.list.iter().any(|r| r.needs(name));
        let member = self.members.get_mut(name);
        if let Some(member) = member.filter(|m| m.status != "killed") {
            member.work.new = new;
            // A failed launch gives back only what still needs this member.
            member.work.taken &= needed;
        }
    }

    /// An open request of `name`. `reader` disregards it if `name` waits for an
    /// answer of `reader`, which could not come otherwise.
    fn unsettled(&self, name: &str, reader: Option<&str>) -> Option<&Request> {
        let own = || self.requests.open().filter(|request| request.from == name);
        let asks_reader = |r: &Request| r.state.is_unanswered() && Some(r.to.as_str()) == reader;
        own().next().filter(|_| !own().any(asks_reader))
    }

    /// Whether the result of `name` is complete, as `reader` has to see it. New
    /// work or an open request of its own can still change it.
    pub(super) fn is_done(&self, name: &str, member: &Member, reader: Option<&str>) -> bool {
        member.delivered() && !member.has_work() && self.unsettled(name, reader).is_none()
    }

    fn not_done(&self, name: &str, request: &Request) -> String {
        format!(
            "{name} is not done, because its request {} to {} is {}. The next step is for {}.",
            request.id(),
            request.to,
            request.state.name(),
            self.responsible(request)
        )
    }

    /// Whom `name` waits for before it can start or, once it has, before its open
    /// requests are settled. Members that can act now are left out. `asker`
    /// counts as a member with an open request.
    fn waits_on<'a>(&'a self, name: &str, asker: &str) -> Vec<&'a String> {
        let Some(member) = self.members.get(name) else {
            return Vec::new();
        };
        let asks = |from: &str, to: Option<&str>| {
            let mut open = self.requests.open().filter(|r| r.from == from);
            open.any(|r| to.is_none_or(|to| r.to == to))
        };
        let check = member.role != "worker";
        self.members
            .iter()
            .filter(|(other, m)| {
                if m.status == "killed" {
                    return false;
                }
                let upstream = member.unstarted()
                    && member.depends_on.contains(other)
                    && self.upstream_state(name, other) != DepState::Satisfied
                    && !asks(other, Some(name));
                let judged = check
                    && !member.delivered()
                    && m.role == "worker"
                    && (*other == asker || asks(other, None))
                    && judges(&member.paths(), m);
                let answers = !member.unstarted() && m.unstarted() && asks(name, Some(other));
                upstream || judged || answers
            })
            .map(|(other, _)| other)
            .collect()
    }

    /// Who waits for whom until `from`, if `to` starts only after others and one
    /// of them is `from`. Nobody can go on then.
    ///
    /// A request that would close such a circle is refused, but one can also
    /// close later, when a worker changes other files or a first launch fails.
    /// The coordinator can always open it, because it can take the request.
    fn circle<'a>(&'a self, from: &'a str, to: &'a str) -> Option<Vec<&'a str>> {
        // Whoever has started can answer at any time.
        self.members.get(to).filter(|m| m.unstarted())?;
        let mut seen = BTreeSet::new();
        let mut open = vec![vec![to]];
        while let Some(path) = open.pop() {
            let name = path[path.len() - 1];
            for next in self.waits_on(name, from) {
                if next == from {
                    // It starts for the question of `from`.
                    if name == to {
                        continue;
                    }
                    return Some(path.iter().copied().chain([from]).collect());
                }
                if seen.insert(next) {
                    open.push(path.iter().copied().chain([next.as_str()]).collect());
                }
            }
        }
        None
    }

    /// The requests of idle members that each wait for the answer of the next one,
    /// from `request` on. Each of them saw the question and ended without an
    /// answer, so another round would likely end the same way.
    fn deadlock<'a>(&'a self, request: &'a Request) -> Option<Vec<&'a Request>> {
        let waits = |r: &Request| r.state.is_unanswered() && self.rests(&r.to);
        let mut seen = BTreeSet::from([request.number]);
        let mut open: Vec<_> = waits(request).then(|| vec![request]).into_iter().collect();
        while let Some(path) = open.pop() {
            let to = &path[path.len() - 1].to;
            if *to == request.from {
                return Some(path);
            }
            let mut next: Vec<_> = self.requests.open().collect();
            next.retain(|r| r.from == *to && waits(r) && seen.insert(r.number));
            open.extend(next.iter().map(|r| [path.as_slice(), &[*r]].concat()));
        }
        None
    }

    /// The same as text.
    fn deadlocked(&self, request: &Request) -> Option<String> {
        let path = self.deadlock(request)?;
        let ids: Vec<_> = path.iter().map(|r| r.id()).collect();
        let mut names: Vec<_> = path.iter().map(|r| r.from.as_str()).collect();
        names.push(&request.from);
        let ids = ids.join(", ");
        Some(format!("{ids} wait for each other: {}.", links(&names)))
    }

    /// Why nobody could go on if `from` asked `to`.
    fn would_block(&self, from: &str, to: &str) -> Option<String> {
        let links = links(&self.circle(from, to)?);
        Some(format!("{links}, and {from} would wait for {to}"))
    }

    /// Why nobody can go on, for a request that has no answer yet.
    fn blocks(&self, request: &Request) -> Option<String> {
        let Request { from, to, .. } = request;
        let unanswered = request.state.is_unanswered();
        let links = links(&unanswered.then(|| self.circle(from, to)).flatten()?);
        Some(format!("{links}, and {from} waits for {to}."))
    }

    /// Why a queued member has to wait for a request of a worker that it depends
    /// on.
    pub(super) fn awaits_request(&self, name: &str, member: &Member) -> Option<String> {
        if member.status != "queued" {
            return None;
        }
        member.depends_on.iter().find_map(|dep| {
            self.members.get(dep).filter(|m| m.delivered())?;
            Some(self.not_done(dep, self.unsettled(dep, Some(name))?))
        })
    }

    /// Refuse a check of what a worker with an open request made. Without
    /// `paths` it judges everything.
    pub(super) fn check_askers<'a>(
        &self,
        paths: &(impl Iterator<Item = &'a String> + Clone),
    ) -> Result<(), String> {
        let workers = self.members.iter();
        let mut workers =
            workers.filter(|(_, m)| m.role == "worker" && m.status != "killed" && judges(paths, m));
        workers
            .find_map(|(name, _)| Some(self.not_done(name, self.unsettled(name, None)?)))
            .map_or(Ok(()), Err)
    }

    /// Whether `name` does nothing more by itself.
    fn rests(&self, name: &str) -> bool {
        name != COORDINATOR
            && self.members.get(name).is_none_or(|m| {
                matches!(m.status.as_str(), "killed" | "failed" | "stopped")
                    || (m.delivered() && !m.called())
            })
    }

    /// The member that keeps `name` from working until the coordinator does
    /// something about it. That can be `name` itself.
    pub(super) fn obstacle<'a>(&'a self, name: &'a str) -> Option<&'a String> {
        let mut seen = BTreeSet::new();
        let mut waiting = vec![name];
        while let Some(name) = waiting.pop() {
            let Some((name, m)) = self.members.get_key_value(name) else {
                continue;
            };
            let ended = match m.status.as_str() {
                "failed" | "killed" | "environment_blocked" => true,
                // It has work, but no start left for it.
                "waiting" => m.has_work() && !m.called(),
                _ => m.paused() && !m.comes_back(),
            };
            if ended {
                return Some(name);
            }
            let upstream = m.depends_on.iter().filter(|_| m.unstarted());
            waiting.extend(upstream.map(String::as_str).filter(|dep| {
                self.upstream_state(name, dep) != DepState::Satisfied && seen.insert(*dep)
            }));
            let holder = self
                .holder(Some((name, m.parent.as_deref())), &m.role, &m.paths())
                .filter(|_| m.waits());
            if let Some((holder, _)) = holder.filter(|(_, h)| !h.comes_back()) {
                return Some(holder);
            }
        }
        None
    }

    /// Whether `name` can do nothing about its own requests before the coordinator
    /// acts, which takes its place then.
    fn is_absent(&self, name: &str) -> bool {
        self.rests(name) || self.obstacle(name).is_some()
    }

    /// Who has to act next.
    fn responsible<'a>(&self, request: &'a Request) -> &'a str {
        let Request { from, to, .. } = request;
        if request.state.is_unanswered() && !self.rests(to) {
            if self.obstacle(to).is_some() || self.circle(from, to).is_some() {
                return COORDINATOR;
            }
            return to;
        }
        // Only the coordinator can go on after the last round, and it decides about
        // a recipient that ended again after its reminder.
        let over =
            (request.round >= ROUNDS && request.state != State::Replied) || request.is_reminded();
        if over || self.is_absent(from) {
            COORDINATOR
        } else {
            from
        }
    }

    /// As whom `actor` can ask again or confirm. The coordinator takes the place
    /// of a requester that cannot act, also after it answered itself. It can give
    /// a request to somebody in any case, which `moves` says.
    fn asks_as(&self, request: &Request, actor: &str, moves: bool) -> Result<By, String> {
        let by = request.role_of(actor)?;
        let stands_in = request.from == COORDINATOR || self.is_absent(&request.from);
        match by {
            By::Recipient if actor == COORDINATOR && (stands_in || moves) => Ok(By::Coordinator),
            By::Coordinator if request.state == State::Replied && !stands_in && !moves => {
                Err(format!(
                    "{} round {} is replied. {from} is not done with it, so the next step is for {from}.",
                    request.id(),
                    request.round,
                    from = request.from
                ))
            }
            _ => Ok(by),
        }
    }

    /// Why `actor` cannot ask `to` in another round, whatever becomes of `to`.
    fn dead_end(
        &self,
        request: &Request,
        actor: &str,
        to: &str,
        room: &Room<'_>,
    ) -> Option<String> {
        let id = request.id();
        let last = request.round >= ROUNDS;
        if last && !(actor == COORDINATOR && request.moves_to(to)) {
            return Some(format!("{id} had its {ROUNDS} rounds"));
        }
        if !Self::has_room(request, to, room) {
            return Some(format!(
                "there is no room for another round of {id} with {to}"
            ));
        }
        self.would_block(&request.from, to)
    }

    /// Whether another round for `to` fits.
    fn has_room(request: &Request, to: &str, room: &Room<'_>) -> bool {
        // After the last round, a new request takes the place of two events.
        let (round, new) = if request.round >= ROUNDS {
            (1, 2)
        } else {
            (request.round + 1, 1)
        };
        let needed = new + closing_events(State::Submitted, round, to);
        room.holds(request.closing_events(), needed)
    }

    /// Why `by` cannot answer or confirm it.
    fn check_answer(
        request: &Request,
        by: By,
        kind: Kind,
        room: &Room<'_>,
    ) -> Result<State, String> {
        let state = request.check(kind.step(), by)?;
        let needed = 1 + closing_events(state, request.round, &request.to);
        if !room.holds(request.closing_events(), needed) {
            return Err(format!(
                "Nothing was saved, because this run has no room to go on after a rejection. Use reply for {} instead.",
                request.id()
            ));
        }
        Ok(state)
    }

    /// Refuse a new member that takes a name which an open request still asks, if
    /// it could never start for that.
    pub(super) fn check_asked(&self, name: &str) -> Result<(), String> {
        let mut asked = self.requests.open().filter(|r| r.to == name);
        let circle = asked.find_map(|r| self.would_block(&r.from, name));
        circle.map_or(Ok(()), |circle| {
            Err(format!(
                "Nothing was added, because nobody could go on: {circle}. Add {name} without that dependency."
            ))
        })
    }

    /// The open request that nobody could answer if the check `name` was repeated,
    /// and why. The member that it asks would wait for the check, and that for the
    /// member that asks.
    fn blocked_by_repeat(&self, name: &str) -> Option<(&Request, String)> {
        let mut run = self.clone();
        run.members.get_mut(name)?.status = "queued".into();
        self.requests.open().find_map(|request| {
            let names = run.circle(&request.from, &request.to)?;
            let why = run.blocks(request).filter(|_| names.contains(&name))?;
            Some((request, why))
        })
    }

    /// Refuse to repeat the check `name` if nobody could go on then.
    pub(super) fn check_repeated(&self, name: &str) -> Result<(), String> {
        let blocked = self.blocked_by_repeat(name);
        blocked.map_or(Ok(()), |(request, circle)| {
            Err(format!(
                "Nothing was added, because nobody could go on: {circle} Settle {} first. {}",
                request.id(),
                self.next(request, &Room::of(self))
            ))
        })
    }

    fn caller<'a>(&self, pid: Option<&'a str>) -> Result<Caller<'a>, String> {
        self.participant(pid).map_or_else(
            |error| {
                let used = |m: &Member| m.all_agent_ids().iter().any(|id| Some(id.as_str()) == pid);
                let member = self.members.iter().find(|(_, m)| used(m));
                let (name, _) = member.ok_or(error)?;
                Ok(Caller {
                    name: name.clone(),
                    past_agent: pid,
                })
            },
            |name| {
                Ok(Caller {
                    name,
                    past_agent: None,
                })
            },
        )
    }

    /// The members that `text` can mean, retired ones included.
    fn named(&self, text: &str) -> Vec<(&String, &Member)> {
        if let Some(exact) = self.members.get_key_value(text) {
            return vec![exact];
        }
        let find = |test: &dyn Fn(&String, &Member) -> bool| {
            let members = self.members.iter();
            members
                .filter(|(name, m)| test(name, m))
                .collect::<Vec<_>>()
        };
        let named = find(&|name, _| name.eq_ignore_ascii_case(text));
        if named.is_empty() {
            find(&|_, m| m.role == text || m.owns(text))
        } else {
            named
        }
    }

    /// The one participant that `text` names and that `actor` may ask.
    fn recipient(&self, actor: &str, text: &str) -> Result<String, String> {
        const TO_YOURSELF: &str = "Not allowed: a request to yourself";
        if text == actor {
            return Err(TO_YOURSELF.into());
        }
        if text == COORDINATOR {
            return Ok(text.to_owned());
        }
        let named = self.named(text);
        let mut current = named.iter().filter(|(_, m)| m.status != "killed");
        let Some((name, member)) = current.next() else {
            let (problem, whom) = if named.is_empty() {
                ("Unknown", "one")
            } else {
                ("Retired", "the member that has its work now")
            };
            return Err(format!(
                "{problem} recipient {text:?}. Look for {whom} with action=members."
            ));
        };
        let others: Vec<_> = current.take(SHOWN).map(|(name, _)| name.as_str()).collect();
        if !others.is_empty() {
            return Err(format!(
                "Ambiguous recipient {text:?}: {name}, {}. Use one exact name.",
                others.join(", ")
            ));
        }
        if *name == actor {
            return Err(TO_YOURSELF.into());
        }
        if member.role != "worker" {
            return Err(format!(
                "Not allowed: {name} is a {}, and checks take no requests",
                member.role
            ));
        }
        Ok((*name).clone())
    }

    /// Create the mandatory `parent -> helper` request when adding a helper,
    /// returning `(request_id, entry_seq)` for rollback if launch fails.
    pub(super) fn submit_helper_request(
        &mut self,
        parent: &str,
        helper: &str,
        brief: &str,
        call: &Call<'_>,
    ) -> Result<(String, u64), String> {
        let mut limit = brief.len().min(TEXT_BYTES);
        while !brief.is_char_boundary(limit) {
            limit -= 1;
        }
        let text = brief[..limit].trim();
        let text = if text.is_empty() {
            "Complete the assigned helper task."
        } else {
            text
        };
        let caller = Caller {
            name: parent.to_owned(),
            past_agent: None,
        };
        let new = Submission {
            kind: Kind::Request,
            text,
            to: Some(helper),
            target: None,
            call,
            waiver: None,
            passed_on: None,
            files: Vec::new(),
        };
        let seq = self.submit(&caller, self.specs.len(), &new)?;
        let (request, _) = self
            .requests
            .entry(|entry| entry.seq == seq)
            .ok_or("Missing helper request")?;
        Ok((request.id(), seq))
    }

    pub(super) fn rollback_helper_request(&mut self, parent: &str, request_id: &str, seq: u64) {
        if let Some(index) = self.requests.list.iter().position(|r| {
            r.id() == request_id
                && r.from == parent
                && r.state == State::Submitted
                && r.entries.len() == 1
                && r.entries[0].seq == seq
        }) {
            let removed = self.requests.list.remove(index);
            let floor = self
                .requests
                .retired_number
                .unwrap_or(0)
                .max(removed.number);
            let list_max = self
                .requests
                .list
                .iter()
                .map(|r| r.number)
                .max()
                .unwrap_or(0);
            self.requests.retired_number = (floor > list_max).then_some(floor);
            self.call_for_requests(parent);
        }
    }

    /// Save what `caller` submits and return the number of the event.
    /// `spec_revision` is the task that the caller works on.
    fn submit(
        &mut self,
        caller: &Caller<'_>,
        spec_revision: usize,
        new: &Submission<'_>,
    ) -> Result<u64, String> {
        if new.kind == Kind::Waive {
            return self.waive(caller, spec_revision, new);
        }
        let actor = &caller.name;
        let index = new.target.map(|(id, _)| self.requests.find(id));
        let index = index.transpose()?;
        if let (Some(index), Some((_, round))) = (index, new.target) {
            let request = &self.requests.list[index];
            let answers = matches!(new.kind, Kind::Reply | Kind::Reject)
                && request.recipient_of(round) == actor;
            if !answers {
                request.role_of(actor)?;
            }
            if round > request.round {
                return Err(format!(
                    "Expected a revision up to {}, the current round of {}",
                    request.round,
                    request.id()
                ));
            }
            let late = if spec_revision != self.specs.len() {
                Some("the task was revised since".into())
            } else if self.phase != Phase::Running {
                Some("the run does not go on any more".into())
            } else if caller.past_agent.is_some() {
                Some("the agent that sent it has ended or was replaced".into())
            } else if request.state == State::Waived {
                Some("the user agreed to go on without an answer".into())
            } else if request.state == State::Superseded {
                let reason = request.reason.as_deref().unwrap_or_default();
                Some(reason.trim_end_matches('.').into())
            } else {
                (round < request.round)
                    .then(|| format!("the request is in round {}", request.round))
            };
            if let Some(late) = late {
                if answers {
                    let kept = self.requests.list[index]
                        .entries
                        .iter()
                        .find(|e| e.late.is_some() && e.round == round && e.actor == *actor);
                    if let Some(kept) = kept {
                        return Err(format!(
                            "Nothing was saved, because {late}, and event {} already keeps a late answer of {actor} to round {round} of {}. Do not send it again. Put it into your result.",
                            kept.event.id,
                            self.requests.list[index].id()
                        ));
                    }
                    let seq = self.keep(index, caller, Some(late), new);
                    self.check_room()?;
                    return Ok(seq);
                }
                return Err(format!(
                    "{} round {} is {}. This came too late, because {late}.",
                    request.id(),
                    request.round,
                    request.state.name()
                ));
            }
        }
        if caller.past_agent.is_some() {
            return Err("Inactive member".into());
        }
        if self.phase != Phase::Running || spec_revision != self.specs.len() {
            return Err(ENDED.into());
        }
        self.check_attachment_page_fit(index, new)?;
        let before = index.map(|index| self.requests.list[index].to.clone());
        let index = match (new.kind, index) {
            (Kind::Request, index) => self.ask(actor, index, new)?,
            (kind, Some(index)) => {
                self.answer(actor, index, kind, new.text)?;
                index
            }
            (_, None) => return Err("Expected request_id".into()),
        };
        let seq = self.keep(index, caller, None, new);
        let request = &self.requests.list[index];
        let (from, to) = (request.from.clone(), request.to.clone());
        for name in [Some(from), Some(to), before].into_iter().flatten() {
            self.call_for_requests(&name);
        }
        if new.target.is_none() {
            self.check_room()?;
        }
        Ok(seq)
    }

    /// Begin a request, or the next round of the one at `index`.
    fn ask(
        &mut self,
        actor: &str,
        index: Option<usize>,
        new: &Submission<'_>,
    ) -> Result<usize, String> {
        self.check_limit()?;
        // It never runs again by itself, so it could not use an answer.
        if self.members.get(actor).is_some_and(|m| m.role != "worker") {
            return Err(
                "Not allowed: a check sends no requests. Report what is open in your result."
                    .into(),
            );
        }
        if let Some(index) = index {
            return self.ask_again(actor, index, new.to);
        }
        let to = self.recipient(actor, new.to.ok_or("Expected to")?)?;
        if self.requests.open().count() >= OPEN {
            return Err(format!(
                "The run has {OPEN} unfinished requests. A new one is possible once one of them is answered and confirmed with resolve."
            ));
        }
        if let Some(why) = self.cannot_answer(&to) {
            return Err(format!(
                "Nothing was sent. {why} The coordinator can return it. Otherwise ask another one."
            ));
        }
        if let Some(circle) = self.would_block(actor, &to) {
            return Err(format!(
                "Nothing was sent, because nobody could go on: {circle}. Finish your own part first, or ask the coordinator."
            ));
        }
        Ok(self.begin(actor.to_owned(), to, None))
    }

    /// Add the first round of a request and return its place.
    fn begin(&mut self, from: String, to: String, replaces: Option<u64>) -> usize {
        let number = self.requests.allocate_number();
        let index = self.requests.list.len();
        self.requests
            .list
            .push(Request::fresh(number, from, to, replaces, self.specs.len()));
        index
    }

    /// Begin the next round of a request, with `to` for somebody else. After the
    /// last round, the coordinator goes on in a new request.
    fn ask_again(&mut self, actor: &str, index: usize, to: Option<&str>) -> Result<usize, String> {
        let request = &self.requests.list[index];
        let to = match to {
            None => request.to.clone(),
            Some(COORDINATOR) if actor == COORDINATOR => COORDINATOR.to_owned(),
            Some(name) if name == request.from && name != actor => {
                return Err(format!("Not allowed: {name} asked this itself"));
            }
            Some(name) => self.recipient(&request.from, name)?,
        };
        let by = self.asks_as(request, actor, request.moves_to(&to))?;
        request.check(Step::Ask, by)?;
        let room = Room::of(self);
        let refused = self.dead_end(request, actor, &to, &room);
        if let Some(why) = refused.or_else(|| self.cannot_answer(&to)) {
            let what = if to == request.to {
                "be asked again".to_owned()
            } else {
                format!("go to {to}")
            };
            return Err(format!(
                "Nothing was sent. {} round {} is {} and cannot {what} now, because {}. {}",
                request.id(),
                request.round,
                request.state.name(),
                why.trim_end_matches('.'),
                self.next(request, &room)
            ));
        }
        let number = self.requests.next_number();
        let spec_revision = self.specs.len();
        let request = &mut self.requests.list[index];
        if request.round >= ROUNDS {
            request.change(Step::Replace, by)?;
            request.reason = Some(format!("R{number} replaces it."));
            let (from, replaces) = (request.from.clone(), request.number);
            return Ok(self.begin(from, to, Some(replaces)));
        }
        request.change(Step::Ask, by)?;
        if to != request.to {
            let former = std::mem::replace(&mut request.to, to);
            request.former.push((request.round, former));
        }
        request.round += 1;
        request.spec_revision = spec_revision;
        request.reason = None;
        Ok(index)
    }

    fn answer(&mut self, actor: &str, index: usize, kind: Kind, text: &str) -> Result<(), String> {
        let request = &self.requests.list[index];
        let by = match kind {
            Kind::Resolve => self.asks_as(request, actor, false)?,
            _ => request.role_of(actor)?,
        };
        let room = Room::of(self);
        let state = Self::check_answer(request, by, kind, &room).map_err(|error| {
            let dead = matches!(request.state, State::Rejected | State::Exception);
            let next = dead.then(|| format!(" {}", self.next(request, &room)));
            error + &next.unwrap_or_default()
        })?;
        if by == By::Coordinator && text.is_empty() {
            return Err(format!(
                "Expected a text that says how you checked the answer, because {} asked",
                request.from
            ));
        }
        self.requests.list[index].state = state;
        Ok(())
    }

    /// Add an event to the record. The request refers to it.
    fn keep(
        &mut self,
        index: usize,
        caller: &Caller<'_>,
        late: Option<String>,
        new: &Submission<'_>,
    ) -> u64 {
        let actor = &caller.name;
        let request = &self.requests.list[index];
        // A question begins the round that it belongs to.
        let named = new.target.filter(|_| new.kind != Kind::Request);
        let round = named.map_or(request.round, |(_, round)| round);
        let mut body = json!({
            "request_id": request.id(), "revision": round, "to": request.recipient_of(round),
            "text": new.text
        });
        if let Some(number) = request.replaces.filter(|_| round == 1) {
            body["replaces"] = json!(format!("R{number}"));
        }
        if let Some(question) = request.question(round) {
            body["reply_to"] = json!(question.event.id);
        }
        if let Some(late) = &late {
            body["late"] = json!(late);
        }
        if let Some(agent) = new.passed_on {
            body["passed_on"] = json!({ "agent": agent });
        }
        if let Some(waiver) = new.waiver {
            body["question"] = json!(waiver.question);
            body["answer"] = json!(waiver.answer);
        }
        if !new.files.is_empty() {
            body["files"] = json!(new.files);
        }
        let mut event = self.event(actor, new.call, new.kind.name(), body);
        if let Some(agent) = caller.past_agent {
            // Only the agent tells which generation this was.
            event.generation = 0;
            event.body["agent"] = json!(agent);
        }
        let event = self.record.append(event);
        self.requests.seq += 1;
        if late.is_none() {
            self.requests.list[index].seen = None;
        }
        let entry = Entry {
            seq: self.requests.seq,
            round,
            kind: new.kind,
            actor: actor.clone(),
            call: new.call.key(self.id, actor),
            content: new.digest(),
            late,
            passed_on: new.passed_on.is_some(),
            files: new.files.clone(),
            event,
        };
        self.requests.list[index].entries.push(entry);
        self.requests.seq
    }

    /// What the sender of the event `seq` can know now.
    fn receipt_in(&self, seq: u64, root: Option<&std::path::Path>) -> Result<Value, String> {
        let found = self.requests.entry(|entry| entry.seq == seq);
        let (request, entry) = found.ok_or("Unknown event")?;
        let recipient = match entry.kind {
            Kind::Request | Kind::Resolve => request.recipient_of(entry.round),
            Kind::Reply | Kind::Reject | Kind::Waive => &request.from,
        };
        let (execution, mut reason) = self.execution_in(request, entry, recipient, root);
        let stuck = request.state == State::Exception || self.responsible(request) != request.to;
        if let Some(why) = reason
            .as_mut()
            .filter(|_| stuck && execution != "none" && entry.kind == Kind::Request)
        {
            let _ = write!(why, " {}", self.next(request, &Room::of(self)));
        }
        let mut receipt = json!({
            "run_id": self.id,
            "spec_revision": request.spec_revision,
            "request_id": request.id(),
            "revision": entry.round,
            "event_id": entry.event.id,
            "recipient": recipient,
            "delivery": if entry.late.is_some() { "late" } else { "committed" },
            "execution": execution,
            "state": request.state.name(),
        });
        if entry.round != request.round {
            receipt["current_revision"] = json!(request.round);
        }
        if let Some(number) = request.replaces {
            receipt["replaces"] = json!(format!("R{number}"));
        }
        if let Some(reason) = reason {
            receipt["reason"] = untrusted_json(&reason);
        }
        if let Some(unused) = self.unused_answer(request, entry) {
            receipt["unused_answer"] = json!(unused);
        }
        Ok(receipt)
    }

    /// The answer that `entry` left without effect because it gave the request to
    /// somebody else. The sender may not have seen it, because an answer begins no
    /// round.
    fn unused_answer(&self, request: &Request, entry: &Entry) -> Option<String> {
        if entry.kind != Kind::Request {
            return None;
        }
        let (before, round) = match request.replaces.filter(|_| entry.round == 1) {
            Some(number) => {
                let before = self.requests.list.iter().find(|r| r.number == number)?;
                (before, before.round)
            }
            None => (request, entry.round.checked_sub(1)?),
        };
        let from = before.recipient_of(round);
        if from == request.recipient_of(entry.round) {
            return None;
        }
        let mut entries = before.entries.iter();
        let answer =
            entries.find(|e| e.round == round && e.kind == Kind::Reply && e.late.is_none())?;
        Some(format!(
            "{from} had answered round {round} of {id} with event {}. That answer no longer counts. Read it with action=history and request_id={id}.",
            answer.event.id,
            id = before.id()
        ))
    }

    /// What the recipient of an event does about it, and why.
    fn execution(
        &self,
        request: &Request,
        entry: &Entry,
        recipient: &str,
    ) -> (&'static str, Option<String>) {
        self.execution_in(request, entry, recipient, None)
    }

    fn execution_in(
        &self,
        request: &Request,
        entry: &Entry,
        recipient: &str,
        root: Option<&std::path::Path>,
    ) -> (&'static str, Option<String>) {
        if let Some(late) = &entry.late {
            let kept = format!("It is kept, but changes nothing, because {late}.");
            return ("none", Some(kept));
        }
        let asks = entry.kind == Kind::Request;
        let settled = if asks {
            request.state.is_answered() || !request.state.is_open()
        } else {
            !request.state.is_answered()
        };
        match entry.kind {
            Kind::Resolve => return ("none", None),
            Kind::Waive => {
                return ("none", self.untold(recipient));
            }
            _ if matches!(request.state, State::Superseded | State::Waived) => {
                return ("none", request.reason.clone());
            }
            _ if settled || entry.round != request.round => return ("finished", None),
            _ if self.phase != Phase::Running => {
                let why = match self.phase {
                    Phase::Interview => "The task awaits approval",
                    _ => "The run has stopped",
                };
                return ("none", Some(format!("{why}, so nobody starts.")));
            }
            _ if request.state == State::Exception => return ("blocked", request.reason.clone()),
            _ if recipient == COORDINATOR && entry.actor == COORDINATOR => {
                let reason = "The coordinator has it now and has to answer it with reply.";
                return ("running", Some(reason.into()));
            }
            _ if recipient == COORDINATOR => {
                let reason = if request.state == State::Pending {
                    "The coordinator has read it and not answered it."
                } else {
                    "The coordinator sees it in its next turn."
                };
                return ("queued", Some(reason.into()));
            }
            _ => {}
        }
        let Some(member) = self.members.get(recipient) else {
            return (
                "blocked",
                Some(format!("{recipient} is no member any more.")),
            );
        };
        let seen = request.seen.is_some();
        match member.status.as_str() {
            "working" if seen => ("running", None),
            "waiting" if seen => {
                let silent = if request.is_reminded() {
                    "It was reminded and ended again without an answer."
                } else {
                    "It ended its run without an answer."
                };
                let waits = || {
                    let own = self.own_question(request);
                    own.map_or_else(String::new, |own| format!(" It waits for {}.", own.id()))
                };
                let why = || {
                    let circle = self.deadlocked(request);
                    circle.unwrap_or_else(|| format!("{silent}{}", waits()))
                };
                ("finished", asks.then(why))
            }
            status => {
                if let Some(circle) = self.blocks(request) {
                    return ("blocked", Some(circle));
                }
                let waiting = self.waiting_in(recipient, member, root);
                let blocked = waiting.refused || matches!(status, "failed" | "killed");
                let execution = if blocked { "blocked" } else { "queued" };
                (execution, waiting.reason)
            }
        }
    }

    /// What the one that asked does not know about a dropped request.
    fn untold(&self, name: &str) -> Option<String> {
        if self.rests(name) {
            let returns = "was not started. Return it if it still has work to do.";
            return self.can_return(name).then(|| format!("{name} {returns}"));
        }
        self.members.get(name)?;
        let tell = match self.mode {
            Mode::Swarm => "post it on the board with swarm_post_message",
            Mode::Teamwork => "tell it with handoff(action=request)",
        };
        Some(format!(
            "{name} still works and does not know that nobody answers any more. If that matters for its work, {tell}."
        ))
    }

    /// The request that needs the coordinator because of the event `seq`, unless
    /// it has seen that request or something newer happened.
    pub(super) fn awaits_coordinator(&self, seq: u64) -> Option<String> {
        let (request, _) = self.requests.entry(|entry| entry.seq == seq)?;
        let latest = request.latest().is_some_and(|entry| entry.seq == seq);
        let awaits = latest
            && request.state.is_open()
            && request.state != State::Pending
            && self.responsible(request) == COORDINATOR;
        awaits.then(|| request.id())
    }

    /// Whether what `name` did last in a request still waits for the coordinator.
    pub(super) fn awaits_answer_to(&self, name: &str) -> bool {
        let mut latest = self.requests.open().filter_map(Request::latest);
        latest.any(|entry| entry.actor == name && self.awaits_coordinator(entry.seq).is_some())
    }

    /// Whether an open request went to the coordinator because `name` ended.
    pub(super) fn leaves_request(&self, name: &str) -> bool {
        self.requests.open().any(|request| {
            let asked = request.to == COORDINATOR && request.state.is_unanswered();
            (request.from == name || request.to == name)
                && !asked
                && self.responsible(request) == COORDINATOR
        })
    }

    /// Ordinary calls that nobody read. They do not block a finish.
    pub(super) fn unread_calls(&self) -> Option<String> {
        let members = self.members.iter().filter(|(_, m)| m.status != "killed");
        let mut unread: Vec<_> = members
            .filter_map(|(name, m)| Some(format!("{name} (#{})", m.pending?)))
            .collect();
        let read = self.read_position(COORDINATOR);
        if let Some(seq) = pending_post(
            &self.post_index,
            &self.channels,
            COORDINATOR,
            read,
            Hears::Calls,
        ) {
            unread.push(format!("{COORDINATOR} (#{seq})"));
        }
        (!unread.is_empty()).then(|| format!("Unread mentions: {}", unread.join(", ")))
    }

    /// A member as the others see it.
    fn card(name: &str, member: &Member) -> Value {
        const FILES: usize = 8;
        let mut files: Vec<Value> = Vec::new();
        for file in member.files.iter().chain(&member.written) {
            let file: String = file.chars().take(120).collect();
            let file = untrusted_json(&file);
            if !files.contains(&file) {
                files.push(file);
            }
        }
        let more = files.len().saturating_sub(FILES);
        files.truncate(FILES);
        let mut card = json!({"name": name, "role": member.role, "files": files});
        if more > 0 {
            card["more_files"] = json!(more);
        }
        card
    }

    /// Workers first, because only they take requests and calls.
    fn by_role(&self) -> impl Iterator<Item = (&String, &Member)> {
        ROLES
            .iter()
            .flat_map(|role| self.members.iter().filter(move |(_, m)| m.role == *role))
    }

    fn list_members(&self, actor: &str, input: &Value) -> Result<String, String> {
        let filter = |key: &str| input[key].as_str().map(str::trim).filter(|s| !s.is_empty());
        let (name, role, file) = (filter("name"), filter("role"), filter("file"));
        let matches = |known: &str, m: &Member| match name {
            Some(name) => known.eq_ignore_ascii_case(name.trim_start_matches('@')),
            None => m.status != "killed",
        };
        let found = self.by_role().filter(|(known, m)| {
            matches(known, m)
                && role.is_none_or(|role| m.role == role)
                && file.is_none_or(|file| m.owns(file))
        });
        let items = found.map(|(name, m)| {
            let mut card = Self::card(name, m);
            card["status"] = json!(self.shown_status(name, m));
            let blocked = (m.role != "worker").then(|| "Checks take no requests.".to_owned());
            let blocked = blocked.or_else(|| self.cannot_answer(name));
            card["takes_requests"] = json!(blocked.is_none() && name != actor);
            // The coordinator can have quoted what the reader may not see.
            let quotes = |reason: &String| {
                reason.starts_with(RETURNED) && self.knows_more(COORDINATOR, actor)
            };
            let waits = self.waits_for(name, m).filter(|reason| !quotes(reason));
            if let Some(reason) = blocked.or(waits) {
                card["reason"] = json!(one_line(&reason));
            }
            card
        });
        let items: Vec<_> = (1..).zip(items).collect();
        let mut page = Page::after(input, "members", &items)?;
        page.head = format!("\"you\":{},", json!(actor));
        Ok(page.text())
    }
}

/// The members in a circle, as text.
fn links(names: &[&str]) -> String {
    let links = names
        .windows(2)
        .map(|pair| format!("{} waits for {}", pair[0], pair[1]));
    one_line(&links.collect::<Vec<_>>().join(", "))
}

/// Whether a check of `paths` judges the worker `m`. Without any it judges
/// everything.
pub(super) fn judges<'a>(paths: &(impl Iterator<Item = &'a String> + Clone), m: &Member) -> bool {
    paths.clone().next().is_none()
        || m.paths()
            .any(|own| paths.clone().any(|path| paths_overlap(own, path)))
}

impl Member {
    /// Whether it still waits for what it depends on.
    fn unstarted(&self) -> bool {
        matches!(self.status.as_str(), "queued" | "blocked")
    }

    fn owns(&self, file: &str) -> bool {
        let key = path_key(file.trim_start_matches("./"));
        let mut files = self.files.iter().chain(&self.written);
        files.any(|own| path_key(own) == key)
    }
}

/// The part of a list that fits into one tool result, without cut items.
struct Page {
    head: String,
    list: &'static str,
    items: Vec<String>,
    /// The number of the last item.
    next: u64,
    remaining: usize,
}

impl Page {
    /// The items behind the number that `input` names.
    fn after(input: &Value, list: &'static str, all: &[(u64, Value)]) -> Result<Self, String> {
        let after = position(input)?;
        let behind: Vec<_> = all.iter().filter(|(number, _)| *number > after).collect();
        let mut page = Self {
            head: String::new(),
            list,
            items: Vec::new(),
            next: after,
            remaining: behind.len(),
        };
        // Room for the fields around the items.
        let mut size = 256;
        for (number, item) in behind {
            // Names and texts are neutral by now. This finds a tag in a reason, or
            // one that begins in a cut text and ends in a later field.
            let item = neutralize_untrusted_markup(&item.to_string());
            size += item.len() + 1;
            if size > PAGE_BYTES {
                break;
            }
            page.items.push(item);
            page.next = *number;
            page.remaining -= 1;
        }
        Ok(page)
    }

    fn text(&self) -> String {
        format!(
            "{{{}\"{}\":[{}],\"next\":{},\"has_more\":{},\"remaining\":{}}}",
            self.head,
            self.list,
            self.items.join(","),
            self.next,
            self.remaining > 0,
            self.remaining
        )
    }
}

fn position(input: &Value) -> Result<u64, String> {
    match input.get("after") {
        None | Some(Value::Null) => Ok(0),
        Some(after) => after
            .as_u64()
            .ok_or_else(|| "Expected after to be a number".into()),
    }
}

/// An item of a page whose texts are still in the record.
struct Item {
    /// Its place in the list.
    number: u64,
    /// The latest event that it shows.
    seq: u64,
    view: Value,
    texts: Vec<Text>,
    files: Vec<(&'static str, Vec<Attachment>)>,
}

/// A field of an [`Item`], the event and the part of it that has the text, and
/// the characters to show.
type Text = (&'static str, EventRef, &'static str, usize);

impl Binding {
    /// Use the requests of the run as the member `pid`, or as the coordinator
    /// without one. `input` has an `action` and its fields:
    ///
    /// - `members`: optional `name`, `role`, `file`, `after`
    /// - `pending`: optional `after`
    /// - `history`: optional `request_id`, `after`
    /// - `request`: `to` and `text`, or `request_id`, `revision` and `text` for
    ///   the next round, then with `to` for another recipient
    /// - `reply`, `reject`: `request_id`, `revision`, `text`
    /// - `resolve`: `request_id`, `revision`, and `text` from the coordinator
    /// - `waive`: `request_id`, `revision`, `text`, from the coordinator, with the
    ///   consent of the user in `ctx`, see [`Binding::waiver`]
    ///
    /// The first three return a page, `{"members" | "requests" | "events": [..],
    /// "next", "has_more", "remaining"}`, and `after` takes its `next`. The
    /// others return a receipt. An error says that nothing changed, unless it
    /// says that the result is unknown.
    pub fn handoff(
        &self,
        pid: Option<&str>,
        input: &Value,
        ctx: &ToolDispatchContext,
    ) -> Result<Handoff, String> {
        let action = field(input, "action");
        // A call that is refused later can be what the final text is about.
        let reads = matches!(action, Ok("members" | "pending" | "history"));
        if let Some(pid) = pid.filter(|_| !reads) {
            self.keep_report(pid)?;
        }
        let kind =
            match action? {
                "members" => {
                    let list = |run: &mut Run| run.list_members(&run.participant(pid)?, input);
                    return self.update(list).map(Handoff::Page);
                }
                "pending" => return self.pending(pid, input).map(Handoff::Page),
                "history" => return self.history(pid, input).map(Handoff::Page),
                "request" => Kind::Request,
                "reply" => Kind::Reply,
                "reject" => Kind::Reject,
                "resolve" => Kind::Resolve,
                "waive" => Kind::Waive,
                _ => return Err(
                    "Expected action members, pending, history, request, reply, reject, resolve or waive"
                        .into(),
                ),
            };
        let call = Call::of(ctx)?;
        let raw_files = attachments::parse_files(input)?;
        if !raw_files.is_empty() && !matches!(kind, Kind::Reply | Kind::Reject | Kind::Request) {
            return Err(
                "Expected `files` only with request, reply, or reject. Nothing was saved.".into(),
            );
        }
        let mut new = Submission::of(kind, input, &call)?;
        if kind == Kind::Waive {
            new.waiver = ctx.waiver.as_deref();
        }
        if !raw_files.is_empty() {
            self.update(|run| run.caller(pid).map(|_| ()))?;
            new.files = attachments::collect(
                self.store.collaboration_fs(),
                self.store.workspace(),
                pid.is_some(),
                self.saved_in().ok().as_deref(),
                &raw_files,
            )?;
        }
        // Nobody can read past a damaged event, so do not write behind one.
        self.check_record()?;
        let accepted = Cell::new(false);
        let root = self.store.workspace();
        let saved = self.update_any(|run| {
            let caller = run.caller(pid)?;
            let key = call.key(self.id, &caller.name);
            if let Some((_, entry)) = run.requests.entry(|entry| entry.call == key) {
                if entry.content != new.digest() {
                    return Err(format!(
                        "Conflict: this call already saved event {} with other content. Nothing changed.",
                        entry.event.id
                    ));
                }
                return Ok((entry.seq, run.receipt_in(entry.seq, root)?, true));
            }
            let seq = run.submit(&caller, self.spec_revision, &new)?;
            if let Some(member) = run.members.get_mut(&caller.name) {
                member.catchup_eligible = false;
            }
            // The receipt has to show what this change does to the members.
            run.settle_requests();
            let receipt = run.receipt_in(seq, root)?;
            accepted.set(true);
            Ok((seq, receipt, false))
        });
        let (event, receipt, repeated) = saved.map_err(|error| {
            // Reasons can quote commands of a member.
            let error = neutralize_untrusted_markup(&error);
            if accepted.get() {
                format!("The result is unknown, because it could not be saved: {error}. Look for it with action=history before you repeat it.")
            } else {
                error
            }
        })?;
        Ok(Handoff::Saved {
            event,
            receipt,
            repeated,
        })
    }

    /// The receipt of a saved event as the run is now, for example after the
    /// recipient was started. `None` if another run took its place.
    pub fn handoff_receipt(&self, event: u64) -> Result<Option<Value>, String> {
        let run = self.store.collaboration()?;
        let run = run.filter(|run| run.id == self.id);
        let root = self.store.workspace();
        run.map(|run| run.receipt_in(event, root)).transpose()
    }

    /// The requests that go on only if the coordinator acts, as a hint for it.
    pub fn waiting_requests(&self) -> Result<String, String> {
        self.update(|run| Ok(run.requests_for_coordinator()))
    }

    /// What the member `pid` has to do about requests, for the prompt that
    /// starts it: `{"requests": [..], "remaining"}` with items as `pending` has
    /// them, or `None` without any. It takes the requests on this page. The
    /// `remaining` ones call it again after this run.
    pub fn requests_for(&self, pid: &str) -> Result<Option<String>, String> {
        let (page, remaining) = self.show_requests(Some(pid), &json!({}), true)?;
        let requests = page.items.join(",");
        Ok((!page.items.is_empty())
            .then(|| format!("{{\"requests\":[{requests}],\"remaining\":{remaining}}}")))
    }

    fn pending(&self, pid: Option<&str>, input: &Value) -> Result<String, String> {
        let (page, _) = self.show_requests(pid, input, false)?;
        Ok(page.text())
    }

    /// A page of the open requests of `pid`. The page of a start has only those
    /// that need `pid`, and first the new ones, which it takes. Also returns how
    /// many remain for another start.
    fn show_requests(
        &self,
        pid: Option<&str>,
        input: &Value,
        starts: bool,
    ) -> Result<(Page, usize), String> {
        let mut listed = Vec::new();
        let root = self.store.workspace();
        let page = self.page_of(pid, input, "requests", |run, name| {
            let new: BTreeSet<u64> = run.unseen(name).map(|request| request.number).collect();
            let generation = run.members.get(name).filter(|_| starts);
            let generation = generation.map(|m| m.generation);
            // The page shows them as its reader has them, but which ones fit is
            // known only with their texts.
            let saved = run.requests.clone();
            for request in &mut run.requests.list {
                request.show(name, generation)?;
            }
            let mut items = run.pending_items(name, root, |request| {
                !starts || request.needs(name) || run.responsible(request) == name
            });
            run.requests = saved;
            if starts {
                items.sort_by_key(|item| !new.contains(&item.number));
                for (place, item) in (1..).zip(&mut items) {
                    item.number = place;
                }
            }
            listed = items.iter().map(|item| (item.number, item.seq)).collect();
            Ok(items)
        })?;
        let on_page = position(input)? + 1..=page.next;
        listed.retain(|(number, _)| on_page.contains(number));
        let remaining = self.update(|run| {
            let name = run.participant(pid)?;
            let generation = run.members.get(&name).filter(|_| starts);
            let generation = generation.map(|m| m.generation);
            for request in &mut run.requests.list {
                // Something newer can have happened since.
                let latest = request.latest().map(|entry| entry.seq);
                if listed.iter().any(|(_, seq)| Some(*seq) == latest) {
                    request.show(&name, generation)?;
                }
            }
            run.call_for_requests(&name);
            if starts {
                let asked = run.sole_request(&name, &listed, page.remaining);
                if let Some(member) = run.members.get_mut(&name) {
                    member.work.asked = asked;
                }
            }
            Ok(run.unseen(&name).count())
        })?;
        Ok((page, remaining))
    }

    fn history(&self, pid: Option<&str>, input: &Value) -> Result<String, String> {
        let page = self.page_of(pid, input, "events", |run, name| {
            let list = match input["request_id"].as_str() {
                Some(id) => {
                    let request = &run.requests.list[run.requests.find(id)?];
                    if !request
                        .entries
                        .iter()
                        .any(|entry| run.shows_entry(request, entry, name))
                    {
                        request.role_of(name)?;
                    }
                    std::slice::from_ref(request)
                }
                None => run.requests.list.as_slice(),
            };
            // Who had it before sees only its own rounds, and unprivileged members
            // never see entries written by someone who knows a restricted channel.
            let entries = list.iter().flat_map(|request| {
                let entries = request.entries.iter();
                let entries = entries.filter(|entry| run.shows_entry(request, entry, name));
                entries.map(move |entry| (request, entry))
            });
            let items = entries.map(|(request, entry)| {
                let mut view = json!({
                    "seq": entry.seq, "request_id": request.id(), "revision": entry.round,
                    "kind": entry.kind.name(), "actor": entry.actor, "event_id": entry.event.id
                });
                if let Some(late) = &entry.late {
                    view["late"] = json!(late);
                }
                if entry.passed_on {
                    view["passed_on"] = json!(true);
                }
                // A waiver also has what the user saw and chose.
                let parts: &[(&str, usize)] = match entry.kind {
                    Kind::Waive => &[
                        ("text", TEXT_BYTES),
                        ("question", 2 * TEXT_BYTES),
                        ("answer", TEXT_BYTES),
                    ],
                    _ => &[("text", TEXT_BYTES)],
                };
                let texts = parts.iter();
                let texts =
                    texts.map(|(part, length)| (*part, entry.event.clone(), *part, *length));
                Item {
                    number: entry.seq,
                    seq: entry.seq,
                    view,
                    texts: texts.collect(),
                    files: if entry.files.is_empty() {
                        Vec::new()
                    } else {
                        vec![("files", entry.files.clone())]
                    },
                }
            });
            Ok(items.collect())
        })?;
        Ok(page.text())
    }

    /// The page that `input` asks for, of the items that `select` finds for the
    /// participant `pid`.
    fn page_of(
        &self,
        pid: Option<&str>,
        input: &Value,
        list: &'static str,
        select: impl FnOnce(&mut Run, &str) -> Result<Vec<Item>, String>,
    ) -> Result<Page, String> {
        let after = position(input)?;
        let (record, items, rest) = self.update(|run| {
            let name = run.participant(pid)?;
            let mut items = select(run, &name)?;
            items.retain(|item| item.number > after);
            items.sort_by_key(|item| item.number);
            let rest = items.len().saturating_sub(PAGE_ITEMS);
            items.truncate(PAGE_ITEMS);
            Ok((run.record.clone(), items, rest))
        })?;
        let mut page = Page::after(input, list, &self.with_texts(&record, &items)?)?;
        page.remaining += rest;
        Ok(page)
    }

    fn with_texts(&self, record: &Record, items: &[Item]) -> Result<Vec<(u64, Value)>, String> {
        let references: Vec<_> = items
            .iter()
            .flat_map(|item| item.texts.iter().map(|(_, event, _, _)| event))
            .collect();
        let mut events = self.store.events(record, &references)?.into_iter();
        let mut verifier = items
            .iter()
            .any(|item| !item.files.is_empty())
            .then(|| Verifier::new(self.store.collaboration_fs(), self.store.workspace()));
        let mut views = Vec::new();
        for item in items {
            let mut view = item.view.clone();
            for (key, _, part, length) in &item.texts {
                let event = events.next().ok_or("Missing event")?;
                let text = event.body[*part].as_str().unwrap_or_default();
                let text: String = text.chars().take(*length).collect();
                view[*key] = untrusted_json(&text);
            }
            if let Some(verifier) = verifier.as_mut() {
                for (key, files) in &item.files {
                    view[*key] = json!(verifier.json_list(files));
                }
            }
            views.push((item.number, view));
        }
        Ok(views)
    }

    /// The other members that are not retired, as bounded JSON for the prompt of
    /// `name`.
    pub fn teammates(&self, name: &str) -> Result<String, String> {
        const BYTES: usize = 4096;
        self.update(|run| {
            let others = run.by_role();
            let others: Vec<_> = others
                .filter(|(other, m)| *other != name && m.status != "killed")
                .collect();
            let mut entries = Vec::new();
            let mut left = BYTES;
            for (other, member) in &others {
                let entry = Run::card(other, member).to_string();
                if entry.len() > left {
                    break;
                }
                left -= entry.len();
                entries.push(entry);
            }
            let mut list = format!("[{}]", entries.join(","));
            if entries.len() < others.len() {
                let _ = write!(list, " and {} more", others.len() - entries.len());
            }
            Ok(neutralize_untrusted_markup(&list))
        })
    }
}

impl Run {
    fn check_attachment_page_fit(
        &self,
        index: Option<usize>,
        new: &Submission<'_>,
    ) -> Result<(), String> {
        let question_files_bytes = index
            .and_then(|idx| self.requests.list.get(idx))
            .and_then(|request| {
                let round = match (new.kind, new.target) {
                    (Kind::Request, Some((_, round))) => round + 1,
                    (_, Some((_, round))) => round,
                    _ => request.round,
                };
                (new.kind != Kind::Request)
                    .then(|| request.question(round))
                    .flatten()
                    .map(|q| attachments::worst_case_json_len(&q.files))
            })
            .unwrap_or(0);
        let own_files_bytes = attachments::worst_case_json_len(&new.files);
        if own_files_bytes == 0 && question_files_bytes == 0 {
            return Ok(());
        }
        // Worst-case pending item size in Page::after (256 base + 1024 fields + EXCERPT*6 + text + files).
        let text_bytes = neutralize_untrusted_markup(&untrusted_json(new.text).to_string()).len();
        let worst_pending =
            256 + 1024 + (240 * 6) + question_files_bytes + own_files_bytes + text_bytes + 1;
        if worst_pending > PAGE_BYTES {
            return Err(format!(
                "Expected message with attached files to fit within the {PAGE_BYTES}-byte handoff page limit. Nothing was saved."
            ));
        }
        Ok(())
    }

    /// Whether `actor` may read `entry` of `request`.
    fn shows_entry(&self, request: &Request, entry: &Entry, actor: &str) -> bool {
        request.shows(actor, entry.round)
            && (actor == COORDINATOR
                || entry.actor == actor
                || request.entry_addressee(entry) == actor
                || !self.knows_more(&entry.actor, actor))
    }

    /// The unfinished requests that `test` selects, as `name` sees them.
    fn pending_items(
        &self,
        name: &str,
        workspace: Option<&std::path::Path>,
        test: impl Fn(&Request) -> bool,
    ) -> Vec<Item> {
        /// An answer comes with the start of its question.
        const EXCERPT: usize = 240;
        let room = Room::of(self);
        let open = self.requests.open().filter(|request| test(request));
        open.filter_map(|request| {
            let latest = request.latest()?;
            request.role_of(name).ok()?;
            let mut view = json!({
                "request_id": request.id(), "revision": request.round,
                "state": request.state.name(), "from": request.from, "to": request.to,
                "responsible": self.responsible(request),
                "you": self.next_step(request, name, &room)
            });
            if let Some(number) = request.replaces {
                view["replaces"] = json!(format!("R{number}"));
            }
            let reason = match request.state {
                State::Exception => request.reason.clone(),
                _ => self.execution_in(request, latest, &request.to, workspace).1,
            };
            if let Some(reason) = reason.filter(|_| !request.state.is_answered()) {
                view["reason"] = json!(one_line(&reason));
            }
            if let Some((field, note)) = request.missed(name) {
                view[field] = json!(note);
            }
            let mut texts = Vec::new();
            let mut files = Vec::new();
            if latest.kind != Kind::Request {
                let question = request.question(request.round)?;
                if self.shows_entry(request, question, name) {
                    texts.push(("question", question.event.clone(), "text", EXCERPT));
                    if !question.files.is_empty() {
                        files.push(("question_files", question.files.clone()));
                    }
                } else {
                    view["question"] = json!("[restricted]");
                }
            }
            let key = if latest.kind == Kind::Request {
                "text"
            } else {
                "answer"
            };
            if self.shows_entry(request, latest, name) {
                texts.push((key, latest.event.clone(), "text", TEXT_BYTES));
                if !latest.files.is_empty() {
                    files.push(("files", latest.files.clone()));
                }
            } else {
                view[key] = json!("[restricted]");
            }
            Some(Item {
                number: request.number,
                seq: latest.seq,
                view,
                texts,
                files,
            })
        })
        .collect()
    }

    /// Question event references for open requests currently addressed to `to`.
    pub(super) fn question_refs_for_recipient(
        &self,
        to: &str,
    ) -> Vec<(u64, String, EventRef, Vec<Attachment>)> {
        self.requests
            .open()
            .filter(|request| request.to == to)
            .filter_map(|request| {
                let question = request.question(request.round).or_else(|| {
                    request
                        .entries
                        .iter()
                        .rev()
                        .find(|e| e.kind == Kind::Request)
                })?;
                Some((
                    request.number,
                    question.actor.clone(),
                    question.event.clone(),
                    question.files.clone(),
                ))
            })
            .collect()
    }

    /// Reassign open requests involving `old` to `new` in the same state change.
    /// Open requests where `old` is `to` advance a round via `former` (or begin a
    /// replacement request after `ROUNDS`) so `old`'s past replies stay `late`.
    /// Open requests where `old` is `from` transfer requester ownership to `new`.
    pub(super) fn transfer_requests_for_successor(
        &mut self,
        old: &str,
        new: &str,
        questions: &[(u64, String, String, Vec<Attachment>)],
    ) -> Result<(), String> {
        let count = self.requests.list.len();
        let mut added = Vec::new();
        for index in 0..count {
            if !self.requests.list[index].state.is_open() {
                continue;
            }
            if self.requests.list[index].from == old {
                new.clone_into(&mut self.requests.list[index].from);
                self.requests.list[index].seen = None;
            }
            if self.requests.list[index].to != old {
                continue;
            }
            let number = self.requests.list[index].number;
            let (actor, text, files) = questions
                .iter()
                .find(|(num, _, _, _)| *num == number)
                .map(|(_, actor, text, files)| (actor.clone(), text.clone(), files.clone()))
                .ok_or_else(|| format!("Missing question event for request R{number}"))?;
            let (target_index, req_id, round, replaces) =
                if self.requests.list[index].round >= ROUNDS {
                    let next_number = self
                        .requests
                        .next_number()
                        .max(added.iter().map(|r: &Request| r.number).max().unwrap_or(0) + 1);
                    let from = {
                        let request = &mut self.requests.list[index];
                        request.state = State::Superseded;
                        request.reason = Some(format!("R{next_number} replaces it."));
                        request.seen = None;
                        request.reminded = None;
                        request.from.clone()
                    };
                    added.push(Request::fresh(
                        next_number,
                        from,
                        new.to_owned(),
                        Some(number),
                        self.specs.len(),
                    ));
                    (
                        count + added.len() - 1,
                        format!("R{next_number}"),
                        1,
                        Some(number),
                    )
                } else {
                    let request = &mut self.requests.list[index];
                    let former = std::mem::replace(&mut request.to, new.to_owned());
                    request.former.push((request.round, former));
                    request.round += 1;
                    request.spec_revision = self.specs.len();
                    request.state = State::Submitted;
                    request.seen = None;
                    request.reminded = None;
                    request.reason = None;
                    (index, request.id(), request.round, None)
                };
            let mut body = json!({
                "request_id": req_id, "revision": round, "to": new, "text": text,
            });
            if let Some(prev) = replaces {
                body["replaces"] = json!(format!("R{prev}"));
            }
            if !files.is_empty() {
                body["files"] = json!(files);
            }
            let call_id = format!("succeed:{old}:{new}:{req_id}:{round}");
            let event = self.event(
                &actor,
                &Call::of_runtime(&call_id),
                Kind::Request.name(),
                body,
            );
            let event = self.record.append(event);
            self.requests.seq += 1;
            let entry = Entry {
                seq: self.requests.seq,
                round,
                kind: Kind::Request,
                actor: actor.clone(),
                call: Call::of_runtime(&call_id).key(self.id, &actor),
                content: short_digest(&json!([Kind::Request, new, (req_id, round), text, files])),
                late: None,
                passed_on: false,
                files,
                event,
            };
            if target_index < count {
                self.requests.list[target_index].entries.push(entry);
            } else {
                added[target_index - count].entries.push(entry);
            }
        }
        if !added.is_empty() {
            self.requests.retired_number = None;
        }
        self.requests.list.extend(added);
        self.call_for_requests(new);
        Ok(())
    }
}
