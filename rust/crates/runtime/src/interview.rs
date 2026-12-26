//! Turn-local policy for /grill-me. Only foreground human input can start it.
use crate::{experiments, ContentBlock, RuntimeObserver};

pub const NEEDS_UI: &str =
    "/grill-me requires an interactive terminal or an ACP client supporting questions";
pub const FINISH: &str = "finish_interview";
pub(crate) const INSTRUCTIONS: &str = "<system-reminder>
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
}

impl Phase {
    #[must_use]
    pub fn allows(self, name: &str) -> bool {
        match crate::tool_names::canonicalize_tool_name(name).as_str() {
            // Feedback on a plan can need another question.
            "read_file" | "glob_search" | "grep_search" | "AskUserQuestion" => true,
            FINISH => self == Self::Interview,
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
    skipped: std::collections::HashSet<(String, String)>,
    failures: u8,
}

impl Interview {
    pub fn begin(blocks: &[ContentBlock], observer: Option<&dyn RuntimeObserver>) -> Option<Self> {
        let text = blocks.iter().find_map(|block| match block {
            ContentBlock::Text { text } => Some(text),
            _ => None,
        })?;
        if !is_command(text)
            || !enabled()
            || observer.is_some_and(|o| {
                o.prompt_echoes()
                    .iter()
                    .any(|e| e.source != crate::turn_input::InputSource::Human)
            })
        {
            return None;
        }
        Some(Self {
            phase: Phase::Interview,
            inbox: crate::turn_input::TurnInputInbox::default(),
            skipped: std::collections::HashSet::new(),
            failures: 0,
        })
    }

    pub fn can_finish(&self) -> bool {
        self.skipped.is_empty()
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
                self.skipped.remove(id);
            }
            Some(Outcome::Skipped(id)) => {
                self.failures = 0;
                self.skipped.insert(id.clone());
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
    Plan,
    Implement,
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
