//! Commands of a check that the user or a rule refused. They never ran, so they say
//! nothing about the work, but the coordinator has to know them.
use super::{is_executed_check, Assignment};
use runtime::{
    agent_mailbox::neutralize_untrusted_markup,
    collaboration::{quote_commands, shown_name},
    session_history::tool_failure_kind,
    shell_check::bare_command,
    ContentBlock, Session, ToolFailureKind, CALL_NOT_APPROVED,
};
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Default)]
pub(super) struct Refused {
    /// Each command with the reason that its result gave.
    commands: Vec<(String, String)>,
    /// Another shell call failed in a way that does not tell what it did.
    pub(super) unclear: bool,
}

/// What became of the shell calls of `a` that have no result of their own. The
/// transcript only adds those that were refused before they reached the executor.
pub(super) fn of(a: &Assignment, session: &Session, root: Option<&Path>) -> Refused {
    let checks = a.checks();
    let mut refused = Refused::default();
    let mut calls = BTreeMap::new();
    let messages = session.messages().iter().skip(a.prior);
    for (message, block) in messages.flat_map(|m| m.blocks.iter().map(move |block| (m, block))) {
        match block {
            ContentBlock::ToolUse { id, input, .. } => {
                let input = serde_json::from_str::<serde_json::Value>(input).unwrap_or_default();
                let command = input["command"].as_str();
                calls.insert(id, command.map(|c| bare_command(c, root).to_owned()));
            }
            ContentBlock::ToolResult {
                tool_use_id,
                tool_name,
                output,
                is_error: true,
            } if matches!(
                super::super::canonicalize_tool_name(tool_name).as_str(),
                "bash" | "PowerShell"
            ) =>
            {
                let command = calls.get(tool_use_id).cloned().flatten();
                match (tool_failure_kind(message, tool_use_id), command) {
                    (Some(ToolFailureKind::InvalidInput), _) => {}
                    (Some(ToolFailureKind::PolicyDenied), Some(command)) => {
                        if !refused.contains(&command) {
                            refused.commands.push((command, first_line(output)));
                        }
                    }
                    _ => refused.unclear = true,
                }
            }
            _ => {}
        }
    }
    // The shell tool itself refuses some without an error.
    for check in checks.iter() {
        if let Some(reason) = check.refusal.as_deref().map(first_line) {
            if !refused.contains(&check.command) {
                refused.commands.push((check.command.clone(), reason));
            }
        }
    }
    // The same command can have been allowed at another time.
    let ran = checks.iter().filter(|check| is_executed_check(check));
    refused
        .commands
        .retain(|(command, _)| !ran.clone().any(|check| check.command == *command));
    refused
}

/// Who refused, without the advice for the agent. A reason can quote others, such as
/// the title of a commit.
fn first_line(reason: &str) -> String {
    if reason.starts_with(CALL_NOT_APPROVED) {
        return "the user did not approve it".to_owned();
    }
    let line = shown_name(reason.lines().next().unwrap_or_default());
    let line: String = line.trim_end_matches('.').chars().take(240).collect();
    neutralize_untrusted_markup(&line)
}

impl Refused {
    pub(super) fn is_empty(&self) -> bool {
        self.commands.is_empty()
    }

    pub(super) fn contains(&self, command: &str) -> bool {
        self.commands.iter().any(|(refused, _)| refused == command)
    }

    /// Which commands were refused, and by whom. `None` if there are none.
    pub(super) fn describe(&self) -> Option<String> {
        const NAMED: usize = 8;
        let named = &self.commands[..self.commands.len().min(NAMED)];
        let mut reasons: Vec<&str> = Vec::new();
        for (_, reason) in named {
            if !reasons.contains(&reason.as_str()) {
                reasons.push(reason);
            }
        }
        let parts: Vec<_> = reasons
            .iter()
            .map(|why| {
                let same = named.iter().filter(|(_, reason)| reason == why);
                let commands = quote_commands(same.map(|(command, _)| command.as_str()));
                format!("{commands} ({why})")
            })
            .collect();
        let more = match self.commands.len() - named.len() {
            0 => String::new(),
            more => format!(" and {more} more"),
        };
        (!parts.is_empty()).then(|| parts.join(", ") + &more)
    }
}
