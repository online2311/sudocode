//! What becomes of the requests that a member saw and did not answer before it
//! ended its run.
//!
//! The save that ends the run also passes the final text on as the answer, or
//! reminds the member once, or leaves the request to the coordinator.
use super::super::{Binding, Run};
use super::{
    By, Call, Caller, Entry, Kind, Request, Step, Submission, COORDINATOR, GENERATIONS, TEXT_BYTES,
};

/// What an agent did when it ended.
pub(in super::super) struct Report<'a> {
    pub(in super::super) pid: &'a str,
    /// See [`Work::asked`](super::super::wake::Work::asked).
    pub(in super::super) asked: Option<(u64, u32)>,
    /// Its final text, or nothing if that cannot be an answer.
    pub(in super::super) text: &'a str,
}

impl Request {
    /// Whether the recipient was told that only an answer with the tool counts.
    pub(super) fn is_reminded(&self) -> bool {
        self.state.is_unanswered() && self.reminded == Some(self.round)
    }

    /// The question since which the recipient owes an answer. Another round for it
    /// before it answered does not make the request newer.
    fn owed_since(&self) -> Option<&Entry> {
        let moved = self.former.last().map_or(0, |(round, _)| *round);
        let entries = self.entries.iter().rev();
        let entries = entries.filter(|e| e.late.is_none() && e.round > moved);
        entries.take_while(|e| e.kind == Kind::Request).last()
    }

    /// What `reader` has to know about a missed answer, and in which field.
    pub(super) fn missed(&self, reader: &str) -> Option<(&'static str, String)> {
        let Self { from, to, .. } = self;
        if self.is_reminded() && reader == to {
            return Some((
                "reminder",
                format!("You ended a run without an answer to this. Only reply or reject reaches {from}."),
            ));
        }
        let passed_on = self.state.is_answered() && self.latest().is_some_and(|e| e.passed_on);
        passed_on.then(|| {
            (
                "passed_on",
                format!("{to} ended its run without a reply. The runtime took this from its final report. Check that it answers the question. If not, request another round."),
            )
        })
    }
}

impl Run {
    /// The request and its round that `name` starts for, if it starts for nothing
    /// else. `shown` are the latest events of the requests that it gets, and
    /// `remaining` the number of those that did not fit.
    pub(super) fn sole_request(
        &self,
        name: &str,
        shown: &[(u64, u64)],
        remaining: usize,
    ) -> Option<(u64, u32)> {
        let [(_, seq)] = shown else {
            return None;
        };
        let member = self.members.get(name)?;
        // The first run (including a fresh fork before its first result settles)
        // is for the assignment, a return for the correction.
        let other = !member.has_settled()
            || member.pending.is_some()
            || member.return_scope.is_some()
            || member.pause.is_some()
            // It can still write that it waits for that, also if nobody answers it.
            || self.requests.open().any(|r| r.from == name)
            || remaining > 0;
        let mut list = self.requests.list.iter().filter(|_| !other);
        let request = list.find(|r| r.latest().is_some_and(|entry| entry.seq == *seq))?;
        let owed = request.to == name && request.state.is_unanswered();
        // After a reminder, the text can be about that.
        (owed && !request.is_reminded()).then_some((request.number, request.round))
    }

    /// The question of its own that the recipient of `request` waits for. One that
    /// it asked before `request` came does not count, whoever has to answer it now.
    /// So of members that wait for each other, one always has no such question.
    ///
    /// A question to somebody else counts as well, and can end without an answer
    /// after its member did, for example because the recipient is retired. The
    /// members that then still wait for each other can all be without a reminder.
    /// Nobody makes up for that, because the coordinator gets the whole circle as
    /// the reason why the run stands still.
    pub(super) fn own_question(&self, request: &Request) -> Option<&Request> {
        let came = request.owed_since()?.seq;
        self.requests.list.iter().find(|own| {
            let open = own.from == request.to && own.state.is_unanswered();
            let asked = own.owed_since().filter(|e| e.actor == own.from);
            open && asked.is_some_and(|e| e.seq > came)
        })
    }

    /// `name` ended its run with a saved result. Returns what the coordinator has
    /// to know beside that result.
    pub(in super::super) fn settle_missed(
        &mut self,
        name: &str,
        report: &Report<'_>,
    ) -> Vec<String> {
        let Some((generation, work_generations)) = self
            .members
            .get(name)
            .map(|m| (m.generation, m.work_generations()))
        else {
            return Vec::new();
        };
        let list = &self.requests.list;
        let missed =
            |r: &Request| r.to == name && r.state.is_unanswered() && r.seen == Some(generation);
        let missed: Vec<_> = (0..list.len()).filter(|i| missed(&list[*i])).collect();
        if let Some(note) = self.pass_on(name, report, &missed) {
            return vec![note];
        }
        let mut notes = Vec::new();
        for index in missed {
            let waits = self.own_question(&self.requests.list[index]);
            let waits = waits.map(|own| format!("waits for {} and ", own.id()));
            let request = &mut self.requests.list[index];
            let id = request.id();
            if request.is_reminded() {
                if self.responsible(&self.requests.list[index]) == COORDINATOR {
                    let waits = waits.unwrap_or_default();
                    notes.push(format!(
                        "{name} {waits}ended again without an answer to {id}. That request waits for you now. Read it with handoff(action=pending)."
                    ));
                }
            } else if waits.is_none()
                && work_generations < GENERATIONS
                && request.change(Step::Lose, By::Runtime).is_ok()
            {
                request.seen = None;
                request.reminded = Some(request.round);
                self.call_for_requests(name);
                notes.push(format!("{name} did not answer {id}. It is reminded once."));
            }
        }
        notes
    }

    /// Submit the final text of `name` as its answer to the only one of `missed`,
    /// if it can be about nothing else.
    fn pass_on(&mut self, name: &str, report: &Report<'_>, missed: &[usize]) -> Option<String> {
        let (number, round) = report.asked?;
        let &[index] = missed else {
            return None;
        };
        let text = report.text.trim();
        let request = &self.requests.list[index];
        let same = request.number == number && request.round == round;
        // One that came meanwhile can have changed what it wrote.
        let sole = self.requests.list.iter().filter(|r| r.needs(name)).count() == 1;
        if !same || !sole || text.is_empty() || text.len() > TEXT_BYTES {
            return None;
        }
        let (id, from) = (request.id(), request.from.clone());
        // It wrote this for the coordinator, so it can quote what the other one may
        // not see.
        if self.knows_more(name, &from) {
            return None;
        }
        let call = format!("passed-on:{}", report.pid);
        let caller = Caller {
            name: name.to_owned(),
            past_agent: None,
        };
        let new = Submission {
            kind: Kind::Reply,
            text,
            to: None,
            target: Some((&id, round)),
            call: &Call::of_runtime(&call),
            waiver: None,
            passed_on: Some(report.pid),
            files: Vec::new(),
        };
        self.submit(&caller, self.specs.len(), &new).ok()?;
        // It takes the place of a member that cannot confirm the answer.
        let decides = self.responsible(&self.requests.list[index]) == COORDINATOR;
        Some(if from == COORDINATOR {
            format!("This result counts as the answer to your request {id}. Confirm it with resolve, or request another round.")
        } else if decides {
            format!("This result counts as the answer to {id} of {from}, which cannot act on it now. Confirm it with resolve, or request another round.")
        } else {
            format!("This result was passed on to {from} as the answer to {id}. Do not repeat it.")
        })
    }
}

impl Binding {
    /// The final text of the agent `pid` can be about something else than the
    /// request that it was started for, or be incomplete. So it is no answer.
    pub fn keep_report(&self, pid: &str) -> Result<(), String> {
        self.update_any(|run| {
            let mut members = run.members.values_mut();
            if let Some(member) = members.find(|m| m.agent_id == pid) {
                member.work.asked = None;
            }
            Ok(())
        })
    }
}
