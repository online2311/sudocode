//! Dropping a request that is not needed any more. The coordinator proposes it,
//! and only the user can agree.
use super::advice::Room;
use super::{By, Caller, Entry, Kind, Request, State, Step, Submission, COORDINATOR};
use crate::agent_mailbox::neutralize_untrusted_markup;
use crate::collaboration::record::{Call, EventRef};
use crate::collaboration::{exact, Binding, Phase, Run, ENDED};
use crate::{
    QuestionField, QuestionKind, QuestionOption, QuestionPresentation, QuestionPromptAnswer,
    QuestionPromptRequest, ToolDispatchContext,
};
use serde_json::Value;

const FIELD: &str = "waive";
const DROP: &str = "drop";

/// What the user saw of a request: its latest event, and what it says.
type Seen = (Option<u64>, String);

/// The consent of the user to drop one request, for one tool call. Nothing but
/// [`WaiverQuestion::answered`] makes one.
#[derive(Debug, Clone)]
pub struct Waiver {
    call: String,
    content: String,
    seen: Seen,
    pub(super) question: String,
    pub(super) answer: String,
}

/// What the user has to decide before the request is dropped.
pub struct WaiverQuestion {
    id: String,
    waiver: Waiver,
    request: QuestionPromptRequest,
}

impl WaiverQuestion {
    #[must_use]
    pub const fn request(&self) -> &QuestionPromptRequest {
        &self.request
    }

    /// The consent, if the user chose exactly that.
    #[must_use]
    pub fn answered(&self, answers: &[QuestionPromptAnswer]) -> Option<Waiver> {
        let [answer] = answers else {
            return None;
        };
        let options = &self.request.fields[0].options;
        let chosen = options.iter().find(|option| option.value == answer.value)?;
        (answer.id == FIELD && chosen.value == DROP).then(|| Waiver {
            answer: chosen.label.clone(),
            ..self.waiver.clone()
        })
    }
}

/// The characters of a name or a reason that the question shows.
const SHORT: usize = 240;
/// The same for what was asked and answered.
const LONG: usize = 1000;

/// A text of somebody else on one line, in which nothing is hidden or looks like
/// the host's, and the number of characters that are left out.
fn plain(text: &str, limit: usize) -> (String, usize) {
    let line = exact::name(text).replace('"', "'");
    let left_out = line.chars().count().saturating_sub(limit);
    let mut short: String = line.chars().take(limit).collect();
    if left_out > 0 {
        short.push('…');
    }
    (neutralize_untrusted_markup(&short), left_out)
}

fn short(text: &str) -> String {
    plain(text, SHORT).0
}

/// The quotation marks and what follows them are always the host's.
fn quote(text: &str, limit: usize) -> String {
    match plain(text, limit) {
        (text, 0) => format!("\"{text}\""),
        (text, left_out) => format!("\"{text}\" ({left_out} more characters)"),
    }
}

impl Request {
    /// What the user decides about. That somebody read the request makes no
    /// difference.
    fn seen(&self) -> Seen {
        let state = match self.state {
            State::Submitted | State::Pending => "not answered yet".to_owned(),
            State::Replied => "answered, but not confirmed".into(),
            State::Exception => {
                format!("no answer. {}", self.reason.as_deref().unwrap_or_default())
            }
            state => state.name().into(),
        };
        let replaces = self.replaces;
        let replaces = replaces.map_or_else(String::new, |r| format!(", in place of R{r}"));
        let facts = format!(
            "{}, round {}, from {} to {}{replaces}. State: {}.",
            self.id(),
            self.round,
            short(&self.from),
            short(&self.to),
            short(state.trim_end_matches('.'))
        );
        (self.latest().map(|entry| entry.seq), facts)
    }
}

impl Run {
    /// The place of the request that `actor` may propose to drop.
    fn waivable(
        &self,
        actor: &str,
        spec_revision: usize,
        new: &Submission<'_>,
    ) -> Result<usize, String> {
        if actor != COORDINATOR {
            return Err("Only the coordinator can use waive. Ask it with to=coordinator.".into());
        }
        if self.phase != Phase::Running || spec_revision != self.specs.len() {
            return Err(ENDED.into());
        }
        let (id, round) = new.target.ok_or("Expected request_id")?;
        let index = self.requests.find(id)?;
        let request = &self.requests.list[index];
        request.check(Step::Waive, By::User)?;
        if round != request.round {
            return Err(format!(
                "Expected revision {}, the current round of {}",
                request.round,
                request.id()
            ));
        }
        Ok(index)
    }

    /// What was asked and answered, each with a label. The coordinator can begin a
    /// round and answer it itself, or go on in a new request. So this looks at all
    /// rounds, and nothing of the coordinator takes the place of what others said.
    /// Also returns how many answers are left out.
    fn said(&self, request: &Request) -> (Vec<(String, EventRef)>, usize) {
        // Each request took the place of an earlier one.
        let chain: Vec<_> = std::iter::successors(Some(request), |request| {
            let number = request.replaces.filter(|number| *number < request.number)?;
            self.requests.list.iter().find(|r| r.number == number)
        })
        .collect();
        let entries = chain.iter().flat_map(|request| {
            let entries = request.entries.iter();
            entries.map(|entry| (*request, entry))
        });
        let latest = |test: &dyn Fn(&Entry) -> bool| {
            let found = entries.clone().filter(|(_, entry)| test(entry));
            found.max_by_key(|(_, entry)| entry.seq)
        };
        let asks = |entry: &Entry| entry.kind == Kind::Request;
        let answers = |entry: &Entry| matches!(entry.kind, Kind::Reply | Kind::Reject);
        let counted = |entry: &Entry| answers(entry) && entry.late.is_none();
        let mut shown = Vec::new();
        for found in [
            latest(&|entry| asks(entry) && entry.actor == request.from),
            latest(&asks),
            latest(&|entry| counted(entry) && entry.actor != COORDINATOR),
            latest(&counted),
        ] {
            let new = |(_, entry): &(&Request, &Entry)| {
                shown
                    .iter()
                    .all(|(_, known): &(_, &Entry)| known.seq != entry.seq)
            };
            shown.extend(found.filter(new));
        }
        let all = entries.clone().filter(|(_, entry)| answers(entry)).count();
        let left_out = all - shown.iter().filter(|(_, entry)| answers(entry)).count();
        let label = |(of, entry): &(&Request, &Entry)| {
            let actor = short(&entry.actor);
            let current = of.number == request.number && entry.round == request.round;
            let place = if current {
                String::new()
            } else if of.number == request.number {
                format!(" in round {}", entry.round)
            } else {
                format!(" in {}, round {}", of.id(), entry.round)
            };
            match entry.kind {
                Kind::Request if entry.actor == request.from => format!("{actor} asked{place}"),
                Kind::Request => format!("{actor} asked instead"),
                kind => {
                    let did = if entry.passed_on {
                        "answered with its final report"
                    } else if kind == Kind::Reply {
                        "answered"
                    } else {
                        "refused"
                    };
                    let counts = current && request.state.is_answered();
                    let void = if counts {
                        ""
                    } else {
                        ", which no longer counts"
                    };
                    format!("{actor} {did}{place}{void}")
                }
            }
        };
        let said = shown.iter().map(|said| (label(said), said.1.event.clone()));
        (said.collect(), left_out)
    }

    /// The members that can start once the request at `index` is dropped, because
    /// the one that asked is done then.
    fn starts_after(&self, index: usize) -> Vec<String> {
        let request = &self.requests.list[index];
        let done = |run: &Self| {
            let member = run.members.get(&request.from);
            member.is_some_and(|member| run.is_done(&request.from, member, None))
        };
        let mut after = self.clone();
        after.requests.list[index].state = State::Waived;
        after.call_for_requests(&request.from);
        if done(self) || !done(&after) {
            return Vec::new();
        }
        let waiting = self.members.iter();
        let waiting =
            waiting.filter(|(_, m)| m.unstarted() && m.depends_on.contains(&request.from));
        waiting.map(|(name, _)| name.clone()).collect()
    }

    /// Drop a request, if the user agreed to that and saw it as it is now.
    pub(super) fn waive(
        &mut self,
        caller: &Caller<'_>,
        spec_revision: usize,
        new: &Submission<'_>,
    ) -> Result<u64, String> {
        let index = self.waivable(&caller.name, spec_revision, new);
        let key = new.call.key(self.id, &caller.name);
        let waiver = new.waiver.filter(|waiver| waiver.call == key);
        let Some(waiver) = waiver.filter(|waiver| waiver.content == new.digest()) else {
            index?;
            return Err("Nothing changed, because the user was not asked.".into());
        };
        let index = match index {
            Err(error) if error == ENDED => return Err(error),
            index => index
                .ok()
                .filter(|index| self.requests.list[*index].seen() == waiver.seen),
        };
        let index = index.ok_or_else(|| {
            let id = new.target.map_or("The request", |(id, _)| id);
            format!("{id} changed while the user was asked. Nothing changed. Read it with action=pending.")
        })?;
        let request = &mut self.requests.list[index];
        request.change(Step::Waive, By::User)?;
        request.reason = Some("The user agreed to drop it.".into());
        let names = [request.from.clone(), request.to.clone()];
        let seq = self.keep(index, caller, None, new);
        for name in names {
            self.call_for_requests(&name);
        }
        Ok(seq)
    }
}

impl Binding {
    /// What the host has to ask the user before the coordinator can drop the
    /// request that `input` names. `None` if this call is saved already.
    pub fn waiver(
        &self,
        input: &Value,
        ctx: &ToolDispatchContext,
    ) -> Result<Option<WaiverQuestion>, String> {
        let call = Call::of(ctx)?;
        let new = Submission::of(Kind::Waive, input, &call)?;
        self.check_record()?;
        let key = call.key(self.id, COORDINATOR);
        let found = self.update_any(|run| {
            if run.requests.entry(|entry| entry.call == key).is_some() {
                return Ok(None);
            }
            let index = run.waivable(COORDINATOR, self.spec_revision, &new)?;
            let request = &run.requests.list[index];
            Ok(Some((
                request.id(),
                short(&request.from),
                request.seen(),
                run.said(request),
                run.starts_after(index),
                run.record.clone(),
            )))
        });
        let found = found.map_err(|error| neutralize_untrusted_markup(&error))?;
        let Some((id, from, seen, (said, left_out), starts, record)) = found else {
            return Ok(None);
        };
        let references: Vec<_> = said.iter().map(|(_, event)| event).collect();
        let events = self.store.events(&record, &references)?;
        let mut lines = vec![seen.1.clone()];
        for ((label, _), event) in said.iter().zip(&events) {
            let text = event.body["text"].as_str().unwrap_or_default();
            lines.push(format!("{label}: {}", quote(text, LONG)));
        }
        if left_out > 0 {
            lines.push(format!("Answers that are not shown here: {left_out}"));
        }
        lines.push(format!(
            "The coordinator's reason: {}",
            quote(new.text, SHORT)
        ));
        if !starts.is_empty() {
            lines.push(format!(
                "Members that wait for the work of {from} can start then: {}",
                short(&starts.join(", "))
            ));
        }
        lines.push("If you drop it, the run can finish without this answer. Reviews and checks are still required.".into());
        let text = lines.join("\n");
        let title = format!("Drop request {id}?");
        Ok(Some(WaiverQuestion {
            waiver: Waiver {
                call: key,
                content: new.digest(),
                seen,
                question: format!("{title}\n{text}"),
                answer: String::new(),
            },
            request: QuestionPromptRequest {
                presentation: QuestionPresentation::Question,
                title: Some(title),
                description: Some(text.into()),
                fields: vec![QuestionField {
                    id: FIELD.into(),
                    prompt: format!("What should happen to {id}?"),
                    kind: QuestionKind::SingleSelect,
                    required: false,
                    allow_custom_input: false,
                    custom_input_hint: None,
                    options: vec![
                        QuestionOption {
                            label: "Keep it open".into(),
                            value: "keep".into(),
                            recommended: true,
                            description: None,
                        },
                        QuestionOption {
                            label: "Drop it".into(),
                            value: DROP.into(),
                            recommended: false,
                            description: None,
                        },
                    ],
                }],
            },
            id,
        }))
    }

    /// Tell the coordinator that the request stays, and what it can do instead.
    #[must_use]
    pub fn not_waived(
        &self,
        asked: &WaiverQuestion,
        answers: &Result<Vec<QuestionPromptAnswer>, String>,
    ) -> String {
        let id = &asked.id;
        let why = match answers {
            Ok(answers) if answers.is_empty() => "Nobody answered the question.".into(),
            Ok(_) => format!("The user did not agree to drop {id}."),
            Err(reason) => format!("The user could not be asked ({}).", short(reason)),
        };
        let next = self.update(|run| {
            let request = &run.requests.list[run.requests.find(id)?];
            request.check(Step::Waive, By::User)?;
            let responsible = run.responsible(request);
            let step = run.steps(request, responsible, &Room::of(run), false);
            Ok(format!(
                "{id} still blocks finish. The next step is for {responsible}: {step}."
            ))
        });
        let next = next.unwrap_or_else(|error| error);
        neutralize_untrusted_markup(&format!("{why} Nothing changed. {next}"))
    }
}
