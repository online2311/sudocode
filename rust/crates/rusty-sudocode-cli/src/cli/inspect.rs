//! Inspect the session's own tool records. The picker retains only a page of
//! labels and stable references. Closing it releases even those.
use std::{collections::HashMap, fmt::Write as _, sync::Arc};

use runtime::{ContentBlock, Session};
use serde::Deserialize as _;
use serde_json::Value;

use super::format::{describe_tool_progress, shell_status, split_hook_feedback, ToolKind};
use crate::render::{styled_text::StyledText, text_layout::single_line, BOLD, RESET};
use crate::repl_ui::{QuestionOptionView, QuestionPromptView};
use crate::SessionLifecycle;

const PAGE_SIZE: usize = 48;

#[derive(Debug, PartialEq, Eq)]
struct Key {
    message: Option<String>,
    position: usize,
    block: usize,
    id: String,
}

struct Record<'a> {
    position: usize,
    block: usize,
    message: Option<&'a str>,
    id: &'a str,
    name: &'a str,
    input: &'a str,
    output: &'a str,
    failed: bool,
}

impl Record<'_> {
    fn matches(&self, key: &Key) -> bool {
        self.position == key.position
            && self.block == key.block
            && self.message == key.message.as_deref()
            && self.id == key.id
    }

    fn key(&self) -> Key {
        Key {
            message: self.message.map(str::to_owned),
            position: self.position,
            block: self.block,
            id: self.id.to_owned(),
        }
    }

    fn heading(&self) -> String {
        let name = ToolKind::visible_name(self.name);
        let outcome = if self.failed {
            "Failed · ".into()
        } else if matches!(
            ToolKind::from_name(self.name),
            Some(ToolKind::Bash | ToolKind::PowerShell)
        ) {
            serde_json::from_str(split_hook_feedback(self.output).0)
                .ok()
                .and_then(|output| shell_status(&output))
                .map_or_else(String::new, |status| format!("{} · ", status.label()))
        } else {
            String::new()
        };
        single_line(&format!("{outcome}{name}")).into_owned()
    }

    fn label(&self) -> String {
        let action = describe_tool_progress(self.name, self.input);
        format!("{} · {}", self.heading(), single_line(&action))
    }

    fn details(&self, session: &Session) -> String {
        let mut text = format!("{BOLD}{}{RESET}", self.heading());
        section(&mut text, "Input", self.input);
        let result = session.stored_tool_output(self.output);
        let output = if let Ok(full) = &result {
            full.as_ref()
        } else {
            text.push_str("\nSaved attachment unavailable. Showing the recorded preview.\n");
            self.output
        };
        let (result, feedback) = split_hook_feedback(output);
        section(&mut text, "Output", result);
        if let Some(feedback) = feedback {
            text.push_str(&StyledText::plain_source(feedback));
        }
        text
    }
}

/// Decode string fields so commands, stdout and source are directly readable.
/// Strip terminal instructions from the transcript before styling the view.
fn section(text: &mut String, title: &str, value: &str) {
    let _ = writeln!(text, "\n{BOLD}{title}{RESET}");
    let Ok(Value::Object(fields)) = serde_json::from_str(value) else {
        let _ = writeln!(text, "{}", StyledText::plain_source(value));
        return;
    };
    for (key, value) in fields {
        if value.is_number() || value.is_boolean() || value.is_null() {
            let _ = writeln!(text, "{}  {value}", single_line(&key));
            continue;
        }
        let _ = writeln!(text, "{}", single_line(&key));
        if key == "structuredPatch" {
            if let Ok(patch) = Vec::<runtime::StructuredPatchHunk>::deserialize(&value) {
                for hunk in patch {
                    let _ = writeln!(
                        text,
                        "@@ -{},{} +{},{} @@",
                        hunk.old_start, hunk.old_lines, hunk.new_start, hunk.new_lines
                    );
                    for line in hunk.lines {
                        let _ = writeln!(text, "{}", StyledText::plain_source(&line));
                    }
                }
                continue;
            }
        }
        match value {
            Value::String(s) => {
                let _ = writeln!(text, "{}", StyledText::plain_source(&s));
            }
            Value::Object(mut obj) if key == "file" && obj["content"].is_string() => {
                let content = obj.remove("content").unwrap();
                let _ = writeln!(
                    text,
                    "{}\n{}",
                    Value::Object(obj),
                    StyledText::plain_source(content.as_str().unwrap())
                );
            }
            other => {
                let _ = writeln!(text, "{other:#}");
            }
        }
    }
}

/// An ID is scoped to the originating assistant message. Legacy inputs and
/// results pair in transcript order within a single outstanding batch.
fn records(session: &Session) -> Vec<Record<'_>> {
    let mut inputs = HashMap::new();
    let mut records = Vec::new();
    for (position, message) in session.messages().iter().enumerate() {
        for (block, part) in message.blocks.iter().enumerate() {
            match part {
                ContentBlock::ToolUse { id, input, .. } => {
                    inputs.insert(
                        (runtime::session_history::tool_origin(message, id), id),
                        input,
                    );
                }
                ContentBlock::ToolResult {
                    tool_use_id: id,
                    tool_name,
                    output,
                    is_error,
                } => {
                    let origin = runtime::session_history::tool_origin(message, id);
                    let input = inputs.remove(&(origin, id)).map_or("", String::as_str);
                    records.push(Record {
                        position,
                        block,
                        message: message.history.as_ref().map(|m| m.id.as_str()),
                        id,
                        name: tool_name,
                        input,
                        output,
                        failed: *is_error,
                    });
                }
                _ => {}
            }
        }
    }
    records
}

/// The UI holds one read-only page. It owns neither a session lease nor
/// a pending answer, so reading details cannot hold up the next turn.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Page {
    session_id: String,
    filter: String,
    keys: Vec<Key>,
}

#[derive(Clone, Debug)]
pub(crate) enum View {
    List(Arc<Page>, Box<QuestionPromptView>),
    Detail(String),
}

impl Page {
    pub fn open(
        lifecycle: &dyn SessionLifecycle,
        session_id: &str,
        filter: &str,
    ) -> Result<View, String> {
        Self::page(lifecycle, session_id, filter, None)
    }

    fn page(
        lifecycle: &dyn SessionLifecycle,
        session_id: &str,
        filter: &str,
        before: Option<&Key>,
    ) -> Result<View, String> {
        let mut options = Vec::new();
        let mut keys = Vec::new();
        let mut older = false;
        let filter = filter.to_lowercase();
        lifecycle.inspect_history(session_id, &mut |session| {
            let list = records(session);
            let mut iter = list.iter().rev();
            if let Some(key) = before {
                if !iter.any(|entry| entry.matches(key)) {
                    return;
                }
            }
            for entry in iter {
                let label = entry.label();
                if !filter.is_empty()
                    && !label.to_lowercase().contains(&filter)
                    && !entry.input.to_lowercase().contains(&filter)
                {
                    continue;
                }
                if keys.len() == PAGE_SIZE {
                    older = true;
                    break;
                }
                options.push(option(label, keys.len().to_string()));
                keys.push(entry.key());
            }
        })?;
        if keys.is_empty() {
            return Err("No matching completed tool calls in this session.".into());
        }
        if older {
            options.push(option("Older calls…".into(), "older".into()));
        }
        let page = Arc::new(Self {
            session_id: session_id.to_owned(),
            filter,
            keys,
        });
        Ok(View::List(
            page,
            Box::new(QuestionPromptView {
                question_id: None,
                presentation: runtime::QuestionPresentation::Question,
                title: None,
                description: None,
                index: 0,
                total: 1,
                prompt: "Tool history · filter this page · Enter view · Esc close".into(),
                options,
                allow_custom_input: false,
                custom_input_hint: None,
                force_fuzzy_select: true,
                back_value: None,
                initial_value: None,
                multi_select: false,
            }),
        ))
    }

    pub fn select(&self, lifecycle: &dyn SessionLifecycle, index: usize) -> View {
        let Some(key) = self.keys.get(index) else {
            // Only the final "Older calls" row has no corresponding record.
            return Self::page(lifecycle, &self.session_id, &self.filter, self.keys.last())
                .unwrap_or_else(View::Detail);
        };
        let mut details = None;
        let result = lifecycle.inspect_history(&self.session_id, &mut |session| {
            details = records(session)
                .iter()
                .rev()
                .find(|r| r.matches(key))
                .map(|r| r.details(session));
        });
        View::Detail(
            result
                .err()
                .or(details)
                .unwrap_or_else(|| "Tool history changed. Reopen /inspect.".into()),
        )
    }
}

fn option(label: String, value: String) -> QuestionOptionView {
    QuestionOptionView {
        label,
        value,
        description: None,
        recommended: false,
        is_navigable: false,
    }
}
