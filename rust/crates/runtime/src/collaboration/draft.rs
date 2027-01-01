//! The interview that turns a `/teamwork` request into a task draft. Only the
//! user's approval starts the run.
use super::{exact, stall::one_line, Binding, Mode, Phase, Run};
use crate::agent_mailbox::neutralize_untrusted_markup;
use crate::interview::SKIP_REST;
use crate::session_tasks::{check_required, TaskStore};
use goal::TaskSpec;
use regex::Regex;
use serde_json::Value;
use std::fmt::Write;
use std::sync::LazyLock;

/// What a host that can ask questions shows and runs in place of the approval view.
pub struct InterviewStart {
    pub message: String,
    pub prompt: String,
}

/// These mark the turn, and keep a request such as `/grill-me x` from running as
/// a command.
const INTERVIEW_LEAD: &str = "Clarify this /teamwork task: ";
const CORRECTION_LEAD: &str = "Correct this /teamwork draft: ";

/// Whether this prompt asks for a task draft, and so must never run as an
/// ordinary turn.
pub(crate) fn is_draft_prompt(prompt: &str) -> bool {
    prompt.starts_with(INTERVIEW_LEAD) || prompt.starts_with(CORRECTION_LEAD)
}

const ORIGINAL: &str = "### Original request\nAn agent drafted the rest of this task. Only this section and the corrections after it are the user's own words. Where they differ from the rest of this task, the rest of this task applies.\n\n";

/// A line that looks like the start of the user's own words. That is a heading,
/// also in a list, or nothing but the title and its markup. Code also uses one
/// `#` for a comment and `original_request` for a name. So one `#` needs the
/// capital letter and no further words, and only a heading can do without spaces.
static OWN_WORDS: LazyLock<Regex> = LazyLock::new(|| {
    let title = |o: &str, c: &str, gap: &str| {
        format!(r"(?:{o}riginal{gap}request|{c}orrection[\W_]*\d*[\W_]*by{gap}the{gap}user)")
    };
    let spaced = r"[\W_]*\s[\W_]*";
    let heading = title("o", "c", r"[\W_]+");
    let alone = title("o", "c", spaced);
    let capital = title("(?-i:O)", "(?-i:C)", spaced);
    Regex::new(&format!(
        r"(?ix)^(?:[\s>*_~`+-]|\d+[.)]\s)*
        (?:\#\#[\W_]*{heading}(?:[\W_].*)?
        |\#[\s*_~`]*{capital}(?:[\s_]*|[\s_]*[^\w\s].*)
        |{alone}[\W_]*)$"
    ))
    .expect("constant heading regex")
});

/// Refuse text that would pass for the user's own words.
fn check_own_words(text: &str) -> Result<(), String> {
    match text.lines().find(|line| OWN_WORDS.is_match(line)) {
        Some(line) => Err(format!(
            "Leave out the line \"{}\". Only the engine writes the headings \"Original request\" and \"Correction by the user\", above the user's own words",
            one_line(line)
        )),
        None => Ok(()),
    }
}

const MAX_CORRECTION: usize = 4096;

/// Model text for the terminal and for the prompts of the members.
fn clean(text: &str) -> String {
    neutralize_untrusted_markup(&exact::without_hidden(text))
}

/// A question that the user skips becomes a line of the draft, where the model
/// can no longer correct it.
pub fn check_question(prompt: &str) -> Result<(), String> {
    check_own_words(&exact::line(&clean(prompt)))
}

impl Run {
    /// Whether this is a local assignment that the user has not approved yet.
    fn unapproved(&self) -> bool {
        self.mode == Mode::Teamwork && self.phase == Phase::Interview && self.remote.is_none()
    }

    fn interview_prompt(&self) -> String {
        let Some(correction) = &self.correcting else {
            return format!("{INTERVIEW_LEAD}{}", self.request);
        };
        let (draft, _) = self.current_draft();
        format!(
            "{CORRECTION_LEAD}{correction}\n\nThe draft so far, which an agent wrote:\n{}\n\n{}",
            draft.markdown(),
            self.original_request()
        )
    }

    pub(super) fn interview(&self) -> Option<InterviewStart> {
        let (does, keeps) = if self.correcting.is_some() {
            (
                "The agent applies your correction and shows you a new draft.",
                "the draft as it is",
            )
        } else {
            (
                "The agent clarifies the task and shows you a draft.",
                "your request",
            )
        };
        self.unapproved().then(|| InterviewStart {
            message: format!(
                "{} Interview · {}\n{does} Nobody starts before you approve it. Answer a question with \"{SKIP_REST}\" to see the draft at once, or press Esc to end the interview and keep {keeps}. /teamwork status shows it at any time.\n",
                self.mode.slash(),
                goal::code_span(&self.title)
            ),
            prompt: self.interview_prompt(),
        })
    }

    /// The user's own words, for a spec that a model drafted.
    fn original_request(&self) -> String {
        let request = self.specs.first().map_or("", |spec| &spec.objective);
        let mut text = format!("{ORIGINAL}{request}");
        for (index, correction) in self.corrections.iter().enumerate() {
            let _ = write!(
                text,
                "\n\n### Correction {} by the user\n{correction}",
                index + 1
            );
        }
        text
    }

    /// The spec without the user's own words, and these if it carries them.
    pub(super) fn current_draft(&self) -> (TaskSpec, Option<String>) {
        let mut draft = self.specs.last().cloned().unwrap_or_default();
        let original = self.original_request();
        let context = draft.context.strip_suffix(&original);
        let Some(context) = context.map(|context| context.trim_end().to_owned()) else {
            return (draft, None);
        };
        draft.context = context;
        (draft, Some(original))
    }

    /// Ask for a new draft that follows the user's correction. The spec stays as
    /// it is until that draft is saved.
    pub(super) fn correct(&mut self, text: &str) -> Result<(), String> {
        if !self.unapproved() {
            return Err(not_correctable(text));
        }
        if text.len() > MAX_CORRECTION {
            return Err(format!(
                "Usage: /teamwork revise <text> (1-{MAX_CORRECTION} bytes)"
            ));
        }
        self.check_spec_room()?;
        self.check_room()?;
        self.correcting = Some(exact::without_tags(text));
        Ok(())
    }

    fn save_draft(&mut self, input: &Value, open: &[String]) -> Result<(), String> {
        let draft: TaskSpec = serde_json::from_value(input.clone()).map_err(|e| e.to_string())?;
        let mut draft = TaskSpec::default().overlay(&TaskSpec {
            objective: clean(&draft.objective),
            context: clean(&draft.context),
            constraints: clean(&draft.constraints),
            how_to_verify: clean(&draft.how_to_verify),
        })?;
        if draft.objective.is_empty() {
            return Err("A task needs an objective".into());
        }
        check_own_words(&draft.markdown())?;
        check_required(&draft)?;
        if !open.is_empty() {
            if !draft.context.is_empty() {
                draft.context.push_str("\n\n");
            }
            draft
                .context
                .push_str("Left to the team, because the user skipped the question:");
            for question in open {
                let _ = write!(draft.context, "\n- {}", exact::line(&clean(question)));
            }
        }
        self.corrections.extend(self.correcting.take());
        let original = self.original_request();
        self.propose(draft, Some(&original))
    }
}

/// Why no draft can follow this correction.
pub(super) fn not_correctable(text: &str) -> String {
    let start: String = text.chars().take(80).collect();
    format!(
        "/teamwork revise corrects a local task that awaits your approval, and there is none. To start a run with this task, use /teamwork -- revise {start}"
    )
}

impl TaskStore {
    /// The assignment that a turn with this prompt has to clarify.
    pub(crate) fn interview(&self, prompt: &str) -> Option<Binding> {
        let run = self.collaboration().ok()??;
        (run.unapproved() && run.enabled_in(self.workspace()) && run.interview_prompt() == prompt)
            .then(|| run.bind(self.clone()))
    }

    /// What an ordinary turn has to know about a local task that nobody approved.
    pub(crate) fn unapproved_reminder(&self) -> Option<String> {
        let run = self.collaboration().ok()??;
        (run.unapproved() && run.enabled_in(self.workspace())).then(|| {
            format!(
                "<system-reminder>A /teamwork task awaits the user's approval. It is not approved, so do not start to implement it on your own. Only the user can start it, with /teamwork approve {}, or change it, with /teamwork revise <text>. The user can still ask you for anything else.</system-reminder>",
                run.specs.len()
            )
        })
    }
}

impl Binding {
    fn awaits_draft(&self, run: &Run) -> bool {
        run.id == self.id && run.specs.len() == self.spec_revision && run.unapproved()
    }

    /// Whether a draft can still be saved for the assignment that the interview
    /// began with.
    #[must_use]
    pub fn draftable(&self) -> bool {
        let run = self.store.collaboration().ok().flatten();
        run.is_some_and(|run| self.awaits_draft(&run))
    }

    /// Save what the interview agreed on as the next spec and return the view for
    /// its approval. `None` if the user stopped or changed the assignment. An
    /// error is for the model to correct.
    pub fn draft(&self, input: &Value, open: &[String]) -> Result<Option<String>, String> {
        self.store.update_run(|slot| {
            let owner = self.store.collaboration_owner()?;
            let Some(run) = slot
                .as_mut()
                .filter(|run| self.awaits_draft(run) && run.owner.as_ref() == Some(&owner))
            else {
                return Ok(None);
            };
            run.save_draft(input, open)
                .map_err(|error| format!("{error}. Correct the draft and submit it again."))?;
            Ok(Some(run.approval_view_in(self.store.workspace())))
        })
    }

    /// What the user can do after an interview that saved no draft.
    pub(crate) fn undrafted(&self) -> String {
        match self.store.collaboration() {
            Ok(Some(run)) if self.awaits_draft(&run) => format!(
                "No draft was saved. {} and nobody has started.\n{}",
                if run.correcting.is_some() {
                    "The earlier draft is unchanged"
                } else {
                    "Your request is unchanged"
                },
                run.approval_view_in(self.store.workspace())
            ),
            // The user cancelled after the draft was saved.
            Ok(Some(run)) if run.id == self.id && run.unapproved() => {
                run.approval_view_in(self.store.workspace())
            }
            _ => "The assignment was stopped or changed, so no draft was saved. See /teamwork status."
                .into(),
        }
    }
}
