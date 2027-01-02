//! Who gets a key while a question can open, close or change under the fingers.
//!
//! Hands need a moment to notice what the screen shows now. So a key belongs to
//! whoever had the last one until no key came for [`QUIET`]:
//!
//! - A question that opened by itself leaves the keys to the input line until
//!   the line is empty and the user paused, or asked to answer.
//! - Enter and Tab act for good. They do nothing when the last key was for
//!   something that is gone, such as the question before this one.
use std::collections::VecDeque;
use std::time::{Duration, Instant};

use iocraft::prelude::*;

use super::{QuestionOwner, QuestionPromptView};

const QUIET: Duration = Duration::from_millis(500);

/// What tells two events apart here.
#[derive(PartialEq)]
pub(super) enum Input {
    Key(KeyCode, KeyEventKind, KeyModifiers),
    Paste,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Target {
    Line,
    Question,
    Nobody,
}

#[derive(Default)]
pub(super) struct PromptKeys {
    /// The last key and who it was for: `Nobody` once that question is gone.
    last: Option<(Instant, Target)>,
    /// Set while the question on screen waits for a pause of that length.
    waits_since: Option<Instant>,
    /// It took the place of another question, so the line has no keys either.
    is_replacement: bool,
    /// What the editor decided. It handles every event before the question
    /// does, so it decides for both.
    decided: VecDeque<(Input, Target)>,
}

impl PromptKeys {
    /// A question opened. `is_replacement` says that it closed another one.
    pub fn open(
        &mut self,
        question: &QuestionPromptView,
        owner: QuestionOwner,
        is_replacement: bool,
        draft: &str,
    ) {
        let now = Instant::now();
        // The user opened it, or answers a later field or a revisited one.
        let is_revisited = question.initial_value.is_some();
        let is_asked_for = owner != QuestionOwner::Turn || question.index > 0 || is_revisited;
        self.waits_since = if is_replacement {
            Some(now)
        } else if is_asked_for {
            None
        } else if question.is_interview() {
            // The user waits for it, unless busy with a message.
            let last = self.last.map(|(at, _)| at);
            let is_busy = !is_blank(draft) || last.is_some_and(|at| now < at + QUIET);
            is_busy.then(|| last.unwrap_or(now))
        } else {
            Some(now)
        };
        self.is_replacement = is_replacement;
        // Enter keeps the answer that a revisited one has already.
        if let Some((_, target @ Target::Question)) = &mut self.last {
            if !is_revisited {
                *target = Target::Nobody;
            }
        }
    }

    pub fn question_waits(&self) -> bool {
        self.waits_since.is_some()
    }

    /// Who gets `event`. `question` is the one on screen, and whether it is a
    /// list that takes text as its filter.
    pub fn decide(
        &mut self,
        event: &TerminalEvent,
        question: Option<(&QuestionPromptView, bool)>,
        draft: &str,
    ) -> Target {
        let now = Instant::now();
        let input = match event {
            TerminalEvent::Key(key) => Input::Key(key.code, key.kind, key.modifiers),
            _ => Input::Paste,
        };
        if question.is_some() && self.question_waits() && is_answer_key(&input) {
            self.waits_since = None;
            self.is_replacement = false;
            self.last = Some((now, Target::Question));
            self.decided.push_back((input, Target::Nobody));
            return Target::Nobody;
        }
        let owner = match question {
            None => Target::Line,
            Some(_) if self.is_replacement => Target::Nobody,
            Some(_) if self.question_waits() => Target::Line,
            Some((question, is_list)) if !is_list && starts_message(event, question) => {
                Target::Line
            }
            Some(_) => Target::Question,
        };
        if question.is_some() && owner != Target::Question {
            self.waits_since = Some(now);
        }
        let late = self
            .last
            .filter(|(at, to)| *to != owner && now < *at + QUIET && acts_for_good(&input));
        // A held Enter stays late until it is released.
        self.last = Some((now, late.map_or(owner, |(_, to)| to)));
        // These keys are for the options, and would call up an old message.
        let is_for_options = question.is_some()
            && owner == Target::Line
            && is_blank(draft)
            && matches!(input, Input::Key(KeyCode::Up | KeyCode::Down, ..));
        let target = if late.is_some() || is_for_options {
            Target::Nobody
        } else {
            owner
        };
        self.decided.push_back((input, target));
        target
    }

    /// Who the editor gave `input` to; `None` if it had no focus.
    pub fn decision(&mut self, input: &Input, is_question: bool) -> Option<Target> {
        let decided = self.decided.pop_front_if(|(decided, _)| decided == input);
        if decided.is_none() {
            let owner = if is_question {
                Target::Question
            } else {
                Target::Line
            };
            self.last = Some((Instant::now(), owner));
        }
        decided.map(|(_, target)| target)
    }

    /// When the pause is over. Never while a message is unfinished.
    pub fn due(&self, draft: &str) -> Option<Instant> {
        self.waits_since
            .filter(|_| self.is_replacement || is_blank(draft))
            .map(|since| since + QUIET)
    }

    /// Pass the keys on if the pause is over.
    pub fn settle(&mut self, draft: &str) -> bool {
        let is_due = self.due(draft).is_some_and(|due| Instant::now() >= due);
        if is_due {
            self.is_replacement = false;
            if is_blank(draft) {
                self.waits_since = None;
            }
        }
        is_due
    }
}

fn is_blank(draft: &str) -> bool {
    draft.trim().is_empty()
}

/// Whether `question` would drop this text.
fn starts_message(event: &TerminalEvent, question: &QuestionPromptView) -> bool {
    match event {
        TerminalEvent::Key(KeyEvent {
            code: KeyCode::Char(ch),
            modifiers,
            ..
        }) => {
            !modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                && !question.takes_char(*ch)
        }
        TerminalEvent::BracketedPaste(text) => !text.is_empty() && !question.allow_custom_input,
        _ => false,
    }
}

/// Enter and Tab send a message; Enter answers a question.
fn acts_for_good(input: &Input) -> bool {
    matches!(input, Input::Key(KeyCode::Enter | KeyCode::Tab, _, modifiers)
        if !modifiers.contains(KeyModifiers::SHIFT))
}

/// The keys that open a waiting request from the input line.
fn is_answer_key(input: &Input) -> bool {
    matches!(
        input,
        Input::Key(KeyCode::Char('q'), _, KeyModifiers::ALT)
            | Input::Key(KeyCode::Left, _, KeyModifiers::SHIFT)
    )
}

/// The last line of a question that does not have the keys.
pub(super) fn waiting_hint(draft: &str) -> &'static str {
    if is_blank(draft) {
        "  …"
    } else {
        "  Enter sends your message · Shift+← / Alt+Q answer here"
    }
}
