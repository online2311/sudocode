//! Turn-local policy for /grill-me and for the questions before /teamwork. Only
//! foreground human input can start it.
use crate::collaboration::{is_draft_prompt, Binding};
use crate::session_tasks::TaskStore;
use crate::{experiments, ContentBlock, ConversationMessage, RuntimeObserver, Session};

pub const NEEDS_UI: &str =
    "/grill-me requires an interactive terminal or an ACP client supporting questions";
pub const FINISH: &str = "finish_interview";
const INSTRUCTIONS: &str = "<system-reminder>
For this turn, interview the user until you share an understanding of their task.
Explore the repository first for facts you can discover. Walk the design tree in dependency order.
Ask only material unresolved decisions, one at a time, using AskUserQuestion alone in a response.
Use one single_select or multi_select question, a unique id and at least two meaningful options.
Mark exactly one option recommended and explain why in its description. Allow custom input.
Wait for each answer, adapt to corrections, and record skipped items as unresolved.
If the task is absent, use the current conversation only if its objective is clear. Otherwise show /grill-me <task> and stop.
Summarize the objective, constraints, agreements, unresolved decisions and acceptance criteria in the user's language.
For alignment alone or unresolved blockers, end with that summary. Only if the original user explicitly requested
planning or implementation, call finish_interview alone with a summary and next=plan or implement.
The user chooses whether to proceed. Revisit skipped decisions with the same id and question text before handoff. For plan, use write_plan after confirmation.
</system-reminder>";

/// Ends the questions before /teamwork.
pub const DRAFT: &str = "submit_task_draft";
/// The answer that skips this question and all later ones before /teamwork. The
/// engine offers it in these words, whatever language the interview uses.
pub const SKIP_REST: &str = "skip the rest";
pub const NO_MORE_QUESTIONS: &str = "The user skipped all remaining questions. Ask nothing more and call submit_task_draft now. The engine adds the skipped questions to the draft.";
const DRAFT_INSTRUCTIONS: &str = "<system-reminder>
For this turn, turn the user's /teamwork request into a task draft for a team. Do not work on the task. Nobody starts before the user approves the draft.
Explore the repository first for facts you can discover. Then ask only questions whose answers change the scope or the acceptance. If the request is already clear, ask nothing.
Ask one question at a time, using AskUserQuestion alone in a response. Let earlier answers shape later questions.
Use one single_select or multi_select question, a unique id and at least two meaningful options. An option offers only a choice that the user's words leave open.
Mark exactly one option recommended and explain why in its description. Allow custom input.
The user can skip a question, or all remaining ones. After that, ask nothing more and submit the draft at once.
If the user's message corrects a draft, apply the correction, keep everything else and submit the whole new draft. Ask only what the correction itself leaves open.
End with submit_task_draft, alone in a response. Follow these rules in the draft.
- Say what, not how. Name files, libraries or algorithms only if the user did.
- Add no requirement, deliverable or quality bar that the user did not ask for. \"May\" never becomes \"must\".
- Prefer acceptance that a command can prove. Put such commands in backticks in how_to_verify, because each command in backticks becomes a required check. Name only commands that exist in the repository, each by itself. Put other conditions in plain words for the reviewer.
- List open points in context as left to the team. The engine adds the skipped questions and the user's original request.
- Write in the user's language.
</system-reminder>";

#[must_use]
pub fn enabled() -> bool {
    experiments::is_enabled(experiments::Experiment::GrillMe)
}

#[must_use]
pub fn is_command(text: &str) -> bool {
    text.split_whitespace().next() == Some("/grill-me")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Interview,
    Plan,
    /// The questions before /teamwork, which end with a draft.
    Draft,
}

impl Phase {
    pub(crate) fn instructions(self) -> &'static str {
        match self {
            Self::Interview | Self::Plan => INSTRUCTIONS,
            Self::Draft => DRAFT_INSTRUCTIONS,
        }
    }

    #[must_use]
    pub fn allows(self, name: &str) -> bool {
        match crate::tool_names::canonicalize_tool_name(name).as_str() {
            // Feedback on a plan can need another question.
            "read_file" | "glob_search" | "grep_search" | "AskUserQuestion" => true,
            FINISH => self == Self::Interview,
            DRAFT => self == Self::Draft,
            "write_plan" => self == Self::Plan,
            _ => false,
        }
    }
}

pub(crate) enum Transition {
    Continue,
    Release,
    Stop(String),
}

pub(crate) struct Interview {
    pub phase: Phase,
    pub inbox: crate::turn_input::TurnInputInbox,
    /// The assignment that waits for a draft.
    pub assignment: Option<Binding>,
    skipped: Vec<(String, String)>,
    /// Whether the user skipped all remaining questions.
    skips_rest: bool,
    failures: u8,
}

/// What a tool call needs to save the draft.
#[derive(Debug, Clone)]
pub struct TaskDraft {
    pub assignment: Binding,
    /// The questions that the user skipped.
    pub open: Vec<String>,
}

/// Whether this turn has to end with a task draft.
pub(crate) fn asks_for_draft(blocks: &[ContentBlock]) -> bool {
    blocks.iter().any(|block| match block {
        ContentBlock::Text { text } => is_draft_prompt(text),
        _ => false,
    })
}

fn prompt_text(blocks: &[ContentBlock]) -> Option<&str> {
    blocks.iter().find_map(|block| match block {
        ContentBlock::Text { text } => Some(text.as_str()),
        _ => None,
    })
}

/// Whether `answer` is [`SKIP_REST`], however the user typed it.
#[must_use]
pub fn skips_rest(answer: &str) -> bool {
    let words = answer.trim_matches(|ch: char| !ch.is_alphanumeric());
    words.eq_ignore_ascii_case(SKIP_REST)
}

/// What the user can still do when a turn for a task draft ended before its
/// interview began. `None` for every other turn.
#[must_use]
pub fn undrafted(blocks: &[ContentBlock], tasks: &TaskStore) -> Option<String> {
    let text = prompt_text(blocks).filter(|text| is_draft_prompt(text))?;
    Some(tasks.interview(text)?.undrafted())
}

/// What goes between the text of a turn and the view of its draft. A client can
/// append both to one Markdown document. There a comment or another HTML block
/// that the model left open hides everything up to its own end mark.
pub(crate) fn separator(turn: &[ConversationMessage]) -> String {
    const HTML: [(&str, &str); 8] = [
        ("<!--", "-->"),
        ("<![cdata[", "]]>"),
        ("<?", "?>"),
        ("<pre", "</pre>"),
        ("<script", "</script>"),
        ("<style", "</style>"),
        ("<textarea", "</textarea>"),
        ("<!", ">"),
    ];
    let blocks = turn.iter().flat_map(|message| &message.blocks);
    let texts = blocks.filter_map(|block| match block {
        ContentBlock::Text { text } => Some(text.as_str()),
        _ => None,
    });
    let text = texts.collect::<String>().to_ascii_lowercase();
    let mut open = None;
    for line in text.lines() {
        open = open.or_else(|| {
            let mut html = HTML.iter();
            html.find(|(start, _)| line.trim_start().starts_with(start))
        });
        open = open.filter(|(_, end)| !line.contains(end));
    }
    match open {
        Some((_, end)) => format!("\n\n{end}\n\n"),
        None => "\n\n".into(),
    }
}

impl Interview {
    /// An error means that the assignment no longer waits. Its prompt must not
    /// run as an ordinary turn, which could use every tool.
    pub fn begin(
        blocks: &[ContentBlock],
        observer: Option<&dyn RuntimeObserver>,
        session: &Session,
    ) -> Result<Option<Self>, String> {
        let Some(text) = prompt_text(blocks) else {
            return Ok(None);
        };
        if observer.is_some_and(|o| {
            o.prompt_echoes()
                .iter()
                .any(|e| e.source != crate::turn_input::InputSource::Human)
        }) {
            return Ok(None);
        }
        let (phase, assignment) = if is_command(text) && enabled() {
            (Phase::Interview, None)
        } else if is_draft_prompt(text) {
            let assignment = session
                .task_store_if_present()?
                .and_then(|tasks| tasks.interview(text))
                .ok_or("No /teamwork assignment waits for this interview. See /teamwork status.")?;
            (Phase::Draft, Some(assignment))
        } else {
            return Ok(None);
        };
        Ok(Some(Self {
            phase,
            inbox: crate::turn_input::TurnInputInbox::default(),
            assignment,
            skipped: Vec::new(),
            skips_rest: false,
            failures: 0,
        }))
    }

    pub fn can_finish(&self) -> bool {
        self.skipped.is_empty()
    }

    pub fn can_ask(&self) -> bool {
        !self.skips_rest
    }

    pub fn task_draft(&self) -> Option<TaskDraft> {
        Some(TaskDraft {
            assignment: self.assignment.clone()?,
            open: self.skipped.iter().map(|(_, text)| text.clone()).collect(),
        })
    }

    pub fn advance(&mut self, event: Option<&Outcome>) -> Transition {
        match event {
            Some(Outcome::Rejected) => {
                self.failures += 1;
                if self.failures >= 3 {
                    return Transition::Stop("Interview stopped after three invalid requests. Previous answers are in the conversation.".into());
                }
            }
            Some(Outcome::Answered(id)) => {
                self.failures = 0;
                self.skipped.retain(|skipped| skipped != id);
            }
            Some(event @ (Outcome::Skipped(id) | Outcome::SkippedRest(id))) => {
                self.failures = 0;
                self.skips_rest |= matches!(event, Outcome::SkippedRest(_));
                if !self.skipped.contains(id) {
                    self.skipped.push(id.clone());
                }
            }
            Some(Outcome::Drafted(view)) => {
                self.assignment = None;
                return Transition::Stop(view.clone());
            }
            Some(Outcome::Plan) => {
                self.failures = 0;
                self.phase = Phase::Plan;
            }
            Some(Outcome::Implement) => return Transition::Release,
            Some(Outcome::Stop(message)) => return Transition::Stop(message.clone()),
            None => {}
        }
        Transition::Continue
    }
}

/// Renderer decisions travel separately from hook-decorated tool text.
#[derive(Clone, Debug)]
pub enum Outcome {
    Rejected,
    Answered((String, String)),
    Skipped((String, String)),
    /// This question and all later ones.
    SkippedRest((String, String)),
    Plan,
    Implement,
    /// The saved task draft, as the user has to see it.
    Drafted(String),
    Stop(String),
}

fn timeout() -> std::time::Duration {
    let timeout = std::env::var("SUDOCODE_GRILL_ME_TIMEOUT_SECONDS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|n| (1..=86400).contains(n))
        .unwrap_or(300);
    std::time::Duration::from_secs(timeout)
}

/// Limit how long the user has to answer. A prompt can queue behind another
/// one, such as a team member's permission request, so time it once shown.
pub async fn answer_in_time<T>(
    reply: crate::PromptReply<T>,
    shown: tokio::sync::oneshot::Receiver<()>,
) -> Option<T> {
    tokio::select! {
        biased;
        answer = reply => Some(answer),
        () = async {
            let _ = shown.await;
            tokio::time::sleep(timeout()).await;
        } => None,
    }
}

/// Apply stricter presentation rules only after parsing the shared question schema.
pub fn prepare_question(request: &mut crate::QuestionPromptRequest) -> Result<(), &'static str> {
    let [field] = request.fields.as_mut_slice() else {
        return Err("Ask exactly one question at a time");
    };
    if field.id.trim().is_empty()
        || field.prompt.trim().is_empty()
        || !matches!(
            field.kind,
            crate::QuestionKind::SingleSelect | crate::QuestionKind::MultiSelect
        )
    {
        return Err("Use a nonempty id and prompt with single_select or multi_select");
    }
    let mut values = std::collections::HashSet::new();
    let mut labels = std::collections::HashSet::new();
    if field.options.len() < 2
        || field.options.iter().any(|o| {
            o.label.trim().is_empty()
                || o.value.trim().is_empty()
                || !values.insert(o.value.trim())
                || !labels.insert(o.label.trim())
        })
    {
        return Err("Provide at least two options with distinct nonempty labels and values");
    }
    let mut recommended = field.options.iter().filter(|o| o.recommended);
    if recommended
        .next()
        .and_then(|o| o.description.as_deref())
        .is_none_or(|s| s.trim().is_empty())
        || recommended.next().is_some()
    {
        return Err("Mark exactly one option recommended and explain why in its description");
    }
    field.required = false;
    field.allow_custom_input = true;
    request.presentation = crate::QuestionPresentation::Interview;
    Ok(())
}
