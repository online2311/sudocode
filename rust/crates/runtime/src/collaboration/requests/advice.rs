//! What can be done about a request now, in the words that everybody gets.
//!
//! A step is named only if the check of the action itself allows it.
use super::super::{Member, Mode, Phase, Run, ROOM_BYTES};
use super::{one_line, Kind, Request, State, COORDINATOR, EVENT_BYTES, ROUNDS, SHOWN};
use crate::agent_mailbox::neutralize_untrusted_markup;
use std::cell::OnceCell;
use std::fmt::Write as _;

/// The space for more work in a run that does not change meanwhile. Looking
/// for it writes out the whole run, so this happens at most once.
pub(in super::super) struct Room<'a> {
    run: &'a Run,
    bytes: OnceCell<usize>,
}

impl<'a> Room<'a> {
    pub(in super::super) const fn of(run: &'a Run) -> Self {
        Self {
            run,
            bytes: OnceCell::new(),
        }
    }

    /// Whether a request can go on that needs `needed` events and has kept room
    /// for `kept`. Only what is missing has to be free.
    pub(super) fn holds(&self, kept: usize, needed: usize) -> bool {
        let missing = needed.saturating_sub(kept);
        missing == 0 || self.left() / EVENT_BYTES >= missing
    }

    /// Whether another member with a brief of a usual length fits.
    pub(in super::super) fn takes_member(&self) -> bool {
        const BYTES: usize = 4096;
        self.left() >= BYTES
    }

    /// Whether another attempt of the check `member` fits beside this one.
    fn repeats(&self, member: &Member) -> bool {
        serde_json::to_vec(member).is_ok_and(|text| text.len() <= self.left())
    }

    fn left(&self) -> usize {
        *self.bytes.get_or_init(|| {
            let left = self.run.room_beside(self.run.requests.closing_bytes());
            left.ok().flatten().unwrap_or_default()
        })
    }
}

impl Run {
    /// Whether `actor` can ask `to` in another round of `request`.
    fn can_ask(&self, request: &Request, actor: &str, to: &str, room: &Room<'_>) -> bool {
        self.check_limit().is_ok()
            && self
                .asks_as(request, actor, request.moves_to(to))
                .and_then(|by| request.check(Kind::Request.step(), by))
                .is_ok()
            && self.dead_end(request, actor, to, room).is_none()
            && self.cannot_answer(to).is_none()
    }

    /// Whether another worker than now could answer `request`. Those that wait for
    /// each other in `circle` could not.
    fn has_other(
        &self,
        request: &Request,
        actor: &str,
        room: &Room<'_>,
        circle: &[&Request],
    ) -> bool {
        self.members.iter().any(|(name, member)| {
            member.role == "worker"
                && circle.iter().all(|r| r.to != *name)
                && *name != request.to
                && *name != request.from
                && self.can_ask(request, actor, name, room)
                && self.obstacle(name).is_none()
        })
    }

    /// What `actor` can do about a request now.
    pub(super) fn next_step(&self, request: &Request, actor: &str, room: &Room<'_>) -> String {
        self.steps(request, actor, room, true)
    }

    /// Whether to propose that the user drops `request`. A new task can make it
    /// useless, and otherwise it cannot go on with its recipient.
    fn proposes_waiver(&self, request: &Request, room: &Room<'_>) -> bool {
        request.spec_revision != self.specs.len()
            || request.round >= ROUNDS
            || !Self::has_room(request, &request.to, room)
    }

    /// The same as [`Self::next_step`]. Without `waives`, it does not send
    /// anybody to a user who was just asked.
    pub(super) fn steps(
        &self,
        request: &Request,
        actor: &str,
        room: &Room<'_>,
        waives: bool,
    ) -> String {
        let Request { to, state, .. } = request;
        let can = |kind| {
            let by = match kind {
                Kind::Resolve => self.asks_as(request, actor, false),
                _ => request.role_of(actor),
            };
            by.is_ok_and(|by| Self::check_answer(request, by, kind, room).is_ok())
        };
        let asks = |to: &str| self.can_ask(request, actor, to, room);
        if state.is_unanswered() && to == actor {
            return if can(Kind::Reject) {
                "reply or reject".into()
            } else {
                "reply".into()
            };
        }
        if self.responsible(request) != actor {
            return "wait".into();
        }
        if can(Kind::Resolve) {
            return if asks(to) {
                "resolve, or request another round".into()
            } else {
                "resolve".into()
            };
        }
        if self.limit().is_some() {
            return format!(
                "wait until the user continues this run with {} resume",
                self.mode.slash()
            );
        }
        let coordinates = actor == COORDINATOR;
        let mut steps = Vec::new();
        let mut why = String::new();
        let circle = self.deadlock(request).unwrap_or_default();
        if state.is_unanswered() && !self.rests(to) {
            steps.extend(self.way_past(to, room));
        } else if circle.is_empty() && asks(to) {
            steps.push("request another round".into());
        } else if circle.is_empty() {
            let dead_end = self.dead_end(request, actor, to, room);
            if coordinates && self.can_return(to) {
                if state.is_unanswered() {
                    steps.push(format!("return {to}, so that it answers"));
                } else if dead_end.is_none() {
                    steps.push(format!("return {to}, then request another round"));
                }
            }
            why = dead_end.map_or_else(String::new, |why| format!(", because {why}"));
        }
        let other = self.has_other(request, actor, room, &circle);
        if other {
            steps.push("give it to another worker with `to`".into());
        }
        if to != COORDINATOR || !asks(to) || request.round >= ROUNDS {
            steps.extend(asks(COORDINATOR).then(|| {
                if coordinates {
                    "take it with to=coordinator".into()
                } else {
                    "give it to the coordinator with to=coordinator".into()
                }
            }));
        }
        if waives && coordinates && self.proposes_waiver(request, room) {
            steps.push("drop it with waive if it is not needed".into());
        }
        format!("{}{why}", steps.join(", or "))
    }

    /// What the coordinator can do now about the member that keeps `to` from
    /// starting.
    pub(in super::super) fn way_past(&self, to: &str, room: &Room<'_>) -> Option<String> {
        let name = self.obstacle(to)?;
        let member = &self.members[name];
        let step = if member.role == "worker" {
            self.can_return(name).then(|| format!("return {name}"))?
        } else {
            self.repeat(name, room)?
        };
        let when = if member.out_of_quota() {
            " once it can go on"
        } else {
            ""
        };
        let why = if name == to {
            String::new()
        } else {
            format!(", because {to} waits for it")
        };
        Some(format!("{step}{when}{why}"))
    }

    /// Repeat the check `name`, if that is possible now.
    pub(in super::super) fn repeat(&self, name: &str, room: &Room<'_>) -> Option<String> {
        let member = self.members.get(name)?;
        let revised = self.retries(member)?;
        self.check_attempt(member).ok()?;
        // The worker whose request it would wait for can wait for this one.
        self.check_askers(&member.paths()).ok()?;
        room.repeats(member).then_some(())?;
        if self.blocked_by_repeat(name).is_some() {
            return None;
        }
        let brief = if revised { " with a revised brief" } else { "" };
        Some(format!("add the check {name} again{brief}"))
    }

    /// Whether the coordinator can return `name` with all its files.
    pub(in super::super) fn can_return(&self, name: &str) -> bool {
        self.members.get(name).is_some_and(|member| {
            let files: Vec<_> = member.paths().cloned().collect();
            self.check_return(name, &files).is_ok()
        })
    }

    pub(super) fn next(&self, request: &Request, room: &Room<'_>) -> String {
        let responsible = self.responsible(request);
        let step = self.next_step(request, responsible, room);
        format!("The next step is for {responsible}: {step}.")
    }

    /// One line. The way out comes before the reason, which can be long.
    fn describe_request(&self, request: &Request, room: &Room<'_>) -> String {
        let responsible = self.responsible(request);
        let mut line = format!(
            "{} round {} · {} → {} · {} · waiting: {} · responsible: {responsible} · next: {}",
            request.id(),
            request.round,
            request.from,
            request.to,
            request.state.name(),
            request.from,
            self.next_step(request, responsible, room)
        );
        let reason = request.latest().and_then(|entry| match request.state {
            State::Submitted | State::Pending => self.execution(request, entry, &request.to).1,
            State::Exception => request.reason.clone(),
            _ => None,
        });
        if let Some(reason) = reason {
            let _ = write!(line, " · {}", one_line(&reason));
        }
        line
    }

    /// The open request that holds up a run in which nobody works. Members that
    /// wait for each other also hold up whoever waits for them. A recipient that
    /// waits for an answer of its own needs that one first. With `name`, only a
    /// request that this member was called for.
    pub(in super::super) fn first_request(
        &self,
        name: Option<&str>,
        room: &Room<'_>,
    ) -> Option<String> {
        let open = self.requests.open();
        let first = open
            .filter(|request| name.is_none_or(|name| request.needs(name)))
            .min_by_key(|request| {
                let decides = self.responsible(request) == COORDINATOR;
                let circle = self.deadlock(request).is_some();
                let waits = !circle && self.own_question(request).is_some();
                (!decides, !circle, waits)
            });
        first.map(|request| self.describe_request(request, room))
    }

    /// What the advice about the open requests depends on. An event that came too
    /// late changes nothing.
    pub(in super::super) fn requests_state(&self) -> serde_json::Value {
        let open = self.requests.open().map(|request| {
            let latest = request.latest().map(|entry| entry.seq);
            let responsible = self.responsible(request);
            (request.number, latest, request.state, responsible)
        });
        serde_json::json!(open.collect::<Vec<_>>())
    }

    /// Add how much new text a run that goes on can still take to its status.
    pub(in super::super) fn describe_room(&self, status: &mut String) {
        if self.phase != Phase::Running {
            return;
        }
        let new = match self.mode {
            Mode::Teamwork => "new requests and members",
            Mode::Swarm => "new posts, requests and members",
        };
        let left = self.room_beside(self.requests.closing_bytes());
        let _ = match left.ok().flatten().map(|left| left * 100 / ROOM_BYTES) {
            Some(0) => write!(status, "\nRoom left for {new}: less than 1%"),
            Some(percent) => write!(status, "\nRoom left for {new}: {percent}%"),
            None => write!(
                status,
                "\nNo room left for {new}. {}",
                self.goes_on_without_room()
            ),
        };
    }

    /// What still works in a run that takes no new text.
    pub(in super::super) fn goes_on_without_room(&self) -> String {
        format!(
            "Open requests can still be answered and confirmed, and members can still deliver their results. Finish the run if it needs no further check, which would be a new member. Otherwise use {} stop and start a new one.",
            self.mode.slash()
        )
    }

    fn open_requests(&self) -> String {
        let room = Room::of(self);
        let open = self.requests.open();
        let mut lines: Vec<_> = open
            .take(SHOWN)
            .map(|request| self.describe_request(request, &room))
            .collect();
        let count = self.requests.open().count();
        if count > SHOWN {
            lines.push(format!("and {} more requests", count - SHOWN));
        }
        lines.join("\n")
    }

    /// Add the requests to the status of a run that has any.
    pub(in super::super) fn describe_requests(&self, status: &mut String) {
        if self.requests.is_empty() {
            return;
        }
        let count = |state| {
            let list = self.requests.list.iter();
            list.filter(|request| request.state == state).count()
        };
        let open = self.requests.open().count();
        // After a stop nobody can act on them any more.
        let stopped = self.phase == Phase::Stopped;
        let (open, cancelled) = if stopped { (0, open) } else { (open, 0) };
        let resolved = count(State::Resolved);
        let _ = write!(status, "\nRequests: {open} open, {resolved} resolved");
        for (count, name) in [
            (count(State::Waived), "waived"),
            (count(State::Superseded), "replaced"),
            (cancelled, "cancelled"),
        ] {
            if count > 0 {
                let _ = write!(status, ", {count} {name}");
            }
        }
        if open > 0 && self.phase == Phase::Running {
            let _ = write!(
                status,
                "\n  States: submitted {}, read/pending {}, replied {}, rejected {}, blocked/exception {}",
                count(State::Submitted),
                count(State::Pending),
                count(State::Replied),
                count(State::Rejected),
                count(State::Exception),
            );
            let _ = write!(status, "\n{}", self.open_requests());
        }
    }

    /// The requests that go on only if the coordinator acts, for its reminder.
    pub(in super::super) fn requests_for_coordinator(&self) -> String {
        let mine = self.requests.open();
        let mine = mine.filter(|request| self.responsible(request) == COORDINATOR);
        let mine: Vec<_> = mine.map(Request::id).collect();
        if mine.is_empty() {
            return String::new();
        }
        format!(
            " These requests wait for you: {}. Read them with handoff(action=pending) and do for each what `you` says.",
            mine.join(", ")
        )
    }

    pub(in super::super) fn check_requests(&self) -> Result<(), String> {
        if self.requests.open().next().is_none() {
            return Ok(());
        }
        let open = neutralize_untrusted_markup(&self.open_requests());
        Err(format!("Unverified work. Unfinished requests block finish. See the texts with handoff(action=pending).\n{open}"))
    }
}
