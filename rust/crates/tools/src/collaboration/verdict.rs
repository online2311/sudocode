//! What a reviewer decided. Models approve in many words, so only a line of its own
//! counts, and a reviewer whose reply does not end with one is asked for it once.
use super::AgentJob;
use runtime::collaboration::Undecided;
use std::cell::Cell;

const APPROVED: &str = "APPROVED";
const CHANGES: &str = "CHANGES_REQUESTED";

/// What a reviewer has to end its reply with.
pub(super) const INSTRUCTION: &str = "List each unmet condition and all findings. End your reply with a line that is only APPROVED if every condition is met and there are no findings, or only CHANGES_REQUESTED otherwise.";

/// Asks for the verdict in the session of the reviewer.
pub(super) const QUESTION: &str = "Your reply does not end with a verdict that counts. Its last line has to be only the verdict, and no other line may be the opposite one. Reply with one word and nothing else: APPROVED if every condition is met and there are no findings, or CHANGES_REQUESTED otherwise.";

/// What the coordinator has to know if there is still none.
pub(super) fn missing(why: Undecided) -> String {
    format!("This review has no verdict: {why}. Its reply counts neither as an approval nor as findings. Do not return the work for it.")
}

/// What the coordinator does then, unless the run has stopped for the user.
pub(super) const AGAIN: &str = "Add the same check again under its name.";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verdict {
    Approved,
    ChangesRequested,
}

/// What the reviewer of `job` decided in `reply`. If it does not end with a verdict,
/// because elsewhere the word can be about a part of the work or be quoted, `ask` puts
/// the question to the reviewer, and the answer joins the reply. A review that is
/// `unfinished` has no verdict, whatever its last line is.
pub(crate) fn judge(
    job: &AgentJob,
    reply: &mut String,
    unfinished: &Cell<Option<Undecided>>,
    ask: impl FnOnce(String) -> Result<String, String>,
) -> Result<Verdict, Undecided> {
    let judged = |verdict: Option<Verdict>| {
        let verdict = verdict.ok_or(Undecided::Silent);
        unfinished.get().map_or(verdict, Err)
    };
    let verdict = judged(clear(reply, false));
    let member = job.collaboration.as_ref();
    let awaited = member.is_some_and(|member| member.role == "reviewer");
    if verdict != Err(Undecided::Silent) || !awaited || job.abort_signal.is_aborted() {
        return verdict;
    }
    match ask(QUESTION.to_owned()) {
        Ok(answer) => {
            *reply = format!("{reply}\n\n{answer}");
            // It can explain itself behind its verdict.
            judged(clear(&answer, true))
        }
        // What it wrote is still worth reading.
        Err(error) => {
            *reply = format!("{reply}\n\nIt could not be asked for its verdict: {error}");
            verdict
        }
    }
}

/// The verdict in the last line. If the other one is in the text as well, neither is
/// clear. The answer to the question can also begin with it or stand in a fence. In
/// any other text an approval that is marked as code can be a quotation.
fn clear(text: &str, answers: bool) -> Option<Verdict> {
    let fence = |line: &str| answers && line.trim_start().starts_with("```");
    let lines = text.lines().filter(|line| !line.trim().is_empty());
    let lines: Vec<_> = lines.filter(|line| !fence(line)).collect();
    let verdicts: Vec<_> = lines.iter().map(|line| verdict(line)).collect();
    let first = verdicts.first().filter(|_| answers);
    let found = verdicts.last().into_iter().chain(first).flatten().next()?;
    let opposed = verdicts.iter().flatten().any(|other| other != found);
    let code =
        |line: &&str| line.contains('`') || line.starts_with("    ") || line.starts_with('\t');
    let quoted = !answers && *found == Verdict::Approved && lines.last().is_some_and(code);
    (!opposed && !quoted).then_some(*found)
}

/// The verdict that is all of this line, apart from markup and a full stop at its end.
/// A quote keeps its mark, because it can be the verdict of somebody else. Only the
/// refusal has other spellings, because one that is overlooked would be worse.
fn verdict(line: &str) -> Option<Verdict> {
    let markup = |c: char| c.is_whitespace() || matches!(c, '*' | '_' | '`' | '#');
    let line = line.trim_matches(markup);
    let line = line.strip_suffix('.').unwrap_or(line).trim_matches(markup);
    let words = line.replace("\\_", "_").replace(' ', "_");
    if words.eq_ignore_ascii_case(CHANGES) {
        return Some(Verdict::ChangesRequested);
    }
    (line == APPROVED).then_some(Verdict::Approved)
}
