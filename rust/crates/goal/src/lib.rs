//! Session task semantics shared by commands, tools and the runtime.
//! Storage, claim ownership and host scheduling live outside this crate.

mod required_checks;

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;

pub type Revision = Uuid;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TaskSpec {
    pub objective: String,
    pub context: String,
    pub constraints: String,
    #[serde(alias = "acceptance")]
    pub how_to_verify: String,
}

impl TaskSpec {
    pub fn overlay(&self, patch: &Self) -> Result<Self, String> {
        fn field(base: &str, proposed: &str) -> Result<String, String> {
            let value = proposed.trim();
            if value.len() > 16_384 {
                return Err("Task field exceeds 16384 bytes".into());
            }
            Ok(if value.is_empty() { base } else { value }.to_owned())
        }
        Ok(Self {
            objective: field(&self.objective, &patch.objective)?,
            context: field(&self.context, &patch.context)?,
            constraints: field(&self.constraints, &patch.constraints)?,
            how_to_verify: field(&self.how_to_verify, &patch.how_to_verify)?,
        })
    }

    /// The commands that must pass before the task is done: what `how_to_verify`
    /// puts in backticks. The rest of it is for whoever judges the result.
    #[must_use]
    pub fn required_checks(&self) -> Vec<String> {
        required_checks::parse(&self.how_to_verify)
    }

    /// One line that tells a person what is enforced.
    #[must_use]
    pub fn required_checks_line(&self) -> String {
        let checks = self.required_checks();
        if checks.is_empty() {
            return "Required checks · none".into();
        }
        let checks: Vec<_> = checks.iter().map(|check| code_span(check)).collect();
        format!("Required checks · {}", checks.join(", "))
    }

    #[must_use]
    pub fn document(&self, implementation: &str, legacy: bool) -> String {
        if legacy && self.objective.is_empty() {
            return format!(
                "## Context\n{}\n\n## Constraints\n{}\n\n## Acceptance Criteria\n{}\n\n{}\n",
                self.context.trim(),
                self.constraints.trim(),
                self.how_to_verify.trim(),
                implementation.trim()
            );
        }
        format!(
            "{}\n\n## Implementation\n{}\n",
            self.markdown(),
            implementation.trim()
        )
    }

    #[must_use]
    pub fn markdown(&self) -> String {
        [
            ("Objective", &self.objective),
            ("Context", &self.context),
            ("Constraints", &self.constraints),
            ("How to verify", &self.how_to_verify),
        ]
        .into_iter()
        .filter(|(_, value)| !value.is_empty())
        .map(|(label, value)| format!("## {label}\n{value}"))
        .collect::<Vec<_>>()
        .join("\n\n")
    }
}

/// `text` as one Markdown code span, which shows it exactly. No run of backticks
/// in the text is as long as the mark around it, so nothing in it ends the span.
#[must_use]
pub fn code_span(text: &str) -> String {
    let text = text.replace(['\n', '\r'], " ");
    let longest = text.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let mark = "`".repeat(longest + 1);
    // Markdown drops one space on both sides.
    let edge = [' ', '`'];
    let pads = text.is_empty() || text.starts_with(edge) || text.ends_with(edge);
    let pad = if pads { " " } else { "" };
    format!("{mark}{pad}{text}{pad}{mark}")
}

/// Commands as one line for a person, each named once. A long one is cut inside its
/// code span, and the line says how many it leaves out.
pub fn quote_commands<'a>(commands: impl IntoIterator<Item = &'a str>) -> String {
    const LENGTH: usize = 200;
    const NAMED: usize = 8;
    let mut names: Vec<String> = Vec::new();
    for command in commands {
        let name = command.replace(char::is_control, " ").trim().to_owned();
        if !names.contains(&name) {
            names.push(name);
        }
    }
    let quote = |name: &String| match name.char_indices().nth(LENGTH) {
        Some((end, _)) => code_span(&format!("{}…", &name[..end])),
        None => code_span(name),
    };
    let line = names.iter().take(NAMED).map(quote);
    let line = line.collect::<Vec<_>>().join(", ");
    match names.len().saturating_sub(NAMED) {
        0 => line,
        more => format!("{line} and {more} more"),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Active,
    Paused,
    Blocked,
    BudgetExhausted,
    Stalled,
    Complete,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Budget {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_turns: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_elapsed_ms: Option<u64>,
}

impl Budget {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.max_turns.is_none() && self.max_tokens.is_none() && self.max_elapsed_ms.is_none()
    }

    #[must_use]
    pub fn merge_over(&self, defaults: &Self) -> Self {
        Self {
            max_turns: self.max_turns.or(defaults.max_turns),
            max_tokens: self.max_tokens.or(defaults.max_tokens),
            max_elapsed_ms: self.max_elapsed_ms.or(defaults.max_elapsed_ms),
        }
    }

    /// The first limit this usage has reached, with the text shown to the user.
    #[must_use]
    pub fn exceeded(&self, usage: &Usage) -> Option<(Limit, String)> {
        if let Some(limit) = self.max_turns.filter(|&limit| usage.turns >= limit) {
            return Some((
                Limit::Turns,
                format!(
                    "Turn budget exhausted ({}/{limit}). Use /goal resume to extend.",
                    usage.turns
                ),
            ));
        }
        if let Some(limit) = self.max_tokens.filter(|&limit| usage.tokens >= limit) {
            return Some((
                Limit::Tokens,
                format!(
                    "Token budget exhausted ({}/{limit}). Use /goal resume to extend.",
                    usage.tokens
                ),
            ));
        }
        self.max_elapsed_ms
            .filter(|&limit| usage.elapsed_ms >= limit)
            .map(|limit| {
                (
                    Limit::Time,
                    format!(
                        "Time budget exhausted ({}). Use /goal resume to extend.",
                        format_time_budget(usage.elapsed_ms, limit)
                    ),
                )
            })
    }

    #[must_use]
    pub fn format_limits(&self, usage: &Usage) -> Option<String> {
        let mut parts = Vec::new();
        if let Some(limit) = self.max_turns {
            parts.push(format!("turns {}/{limit}", usage.turns));
        }
        if let Some(limit) = self.max_tokens {
            parts.push(format!("tokens {}/{limit}", usage.tokens));
        }
        if let Some(limit) = self.max_elapsed_ms {
            parts.push(format!(
                "time {}",
                format_time_budget(usage.elapsed_ms, limit)
            ));
        }
        (!parts.is_empty()).then(|| parts.join(", "))
    }
}

#[must_use]
pub fn format_duration_ms(ms: u64) -> String {
    if ms == 0 {
        "0s".into()
    } else if ms < 1_000 {
        format!("{ms}ms")
    } else {
        format!("{}s", ms / 1_000)
    }
}

fn format_time_budget(used_ms: u64, limit_ms: u64) -> String {
    if limit_ms < 1_000 || !limit_ms.is_multiple_of(1_000) {
        format!("{used_ms}ms/{limit_ms}ms")
    } else {
        format!("{}/{}s", format_duration_ms(used_ms), limit_ms / 1_000)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Limit {
    Turns,
    Tokens,
    Time,
}

/// Limits given to `/goal resume`: `N` replaces a limit, `+N` extends it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BudgetChange {
    pub set: Budget,
    pub add: Budget,
}

/// The limit after a resume. A reached limit always moves past what was used,
/// by the step the goal started with, or the goal would stop again at once.
fn resumed_limit(
    flag: &str,
    limit: Option<u64>,
    step: Option<u64>,
    used: u64,
    set: Option<u64>,
    add: Option<u64>,
) -> Result<Option<u64>, String> {
    if let Some(value) = set {
        if value <= used {
            let unit = if flag == "--max-time" { "ms" } else { "" };
            return Err(format!(
                "{flag} must exceed what the goal already used ({used}{unit}). Use {flag} +<N> to extend it."
            ));
        }
        return Ok(Some(value));
    }
    if let Some(value) = add {
        return Ok(Some(limit.unwrap_or(0).max(used).saturating_add(value)));
    }
    Ok(limit.map(|limit| {
        if used >= limit {
            used.saturating_add(step.unwrap_or(limit).max(1))
        } else {
            limit
        }
    }))
}

pub fn parse_duration_ms(raw: &str) -> Result<u64, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("Duration must not be empty".into());
    }
    let (digits, scale) = if let Some(v) = raw.strip_suffix("ms") {
        (v, 1_u64)
    } else if let Some(v) = raw.strip_suffix('s') {
        (v, 1_000_u64)
    } else if let Some(v) = raw.strip_suffix('m') {
        (v, 60_000_u64)
    } else if let Some(v) = raw.strip_suffix('h') {
        (v, 3_600_000_u64)
    } else {
        (raw, 1_000_u64)
    };
    let value: u64 = digits
        .parse()
        .map_err(|_| format!("Invalid duration `{raw}` (use e.g. 30s, 15m, 1h, 500ms)"))?;
    if value == 0 {
        return Err("Duration must be greater than zero".into());
    }
    value
        .checked_mul(scale)
        .ok_or_else(|| format!("Duration overflow: `{raw}`"))
}

fn parse_budget_flags(input: &str) -> Result<(BudgetChange, &str), String> {
    fn count(flag: &str, value: &str) -> Result<u64, String> {
        value
            .parse()
            .ok()
            .filter(|&n| n > 0)
            .ok_or_else(|| format!("{flag} must be a whole number of at least 1, not `{value}`"))
    }
    let mut change = BudgetChange::default();
    let mut rest = input.trim_start();
    while rest.starts_with("--max-") {
        let Some((flag, after_flag)) = rest.split_once(char::is_whitespace) else {
            return Err(format!("Missing value for flag `{rest}`"));
        };
        let after_flag = after_flag.trim_start();
        let (value, tail) = after_flag
            .split_once(char::is_whitespace)
            .unwrap_or((after_flag, ""));
        let (budget, value) = match value.strip_prefix('+') {
            Some(value) => (&mut change.add, value),
            None => (&mut change.set, value),
        };
        match flag {
            "--max-turns" => budget.max_turns = Some(count(flag, value)?),
            "--max-tokens" => budget.max_tokens = Some(count(flag, value)?),
            "--max-time" => budget.max_elapsed_ms = Some(parse_duration_ms(value)?),
            other => return Err(format!("Unknown goal flag `{other}`")),
        }
        rest = tail.trim_start();
    }
    Ok((change, rest))
}

/// Flags on a new goal. There is nothing to extend yet, so `+N` is an error.
fn parse_new_goal(input: &str) -> Result<(Budget, &str), String> {
    let (change, objective) = parse_budget_flags(input)?;
    if !change.add.is_empty() {
        return Err("Use +<N> only with /goal resume".into());
    }
    Ok((change.set, objective))
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub turns: u64,
    pub tokens: u64,
    pub elapsed_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Goal {
    pub id: Uuid,
    pub task_spec_ref: Uuid,
    pub status: Status,
    pub usage: Usage,
    #[serde(default, skip_serializing_if = "Budget::is_empty")]
    pub budget: Budget,
    /// The limits the goal started with: how far a plain resume extends one.
    #[serde(default, skip_serializing_if = "Budget::is_empty")]
    pub budget_step: Budget,
    pub reason: Option<String>,
    /// The goal ended with a check that passed on its final files.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub checked: bool,
    pub stalled_turns: u8,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Plan {
    /// Standalone reviews must never reopen or rewrite a previous goal.
    pub goal_id: Option<Uuid>,
    pub task_spec_ref: Uuid,
    pub implementation: String,
    pub legacy: bool,
    pub revision: Uuid,
    pub approval_revision: Option<Uuid>,
}

/// Revisions are immutable. Keep just the versions referenced by the current
/// goal, proposal and plan. History owns any older reviewed documents.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Tasks {
    specs: BTreeMap<Uuid, TaskSpec>,
    pub goal: Option<Goal>,
    pub plan: Option<Plan>,
    pub proposed: Option<Uuid>,
}

impl Goal {
    fn change_budget(&mut self, change: &BudgetChange) -> Result<(), String> {
        let (set, add) = (&change.set, &change.add);
        self.budget = Budget {
            max_turns: resumed_limit(
                "--max-turns",
                self.budget.max_turns,
                self.budget_step.max_turns,
                self.usage.turns,
                set.max_turns,
                add.max_turns,
            )?,
            max_tokens: resumed_limit(
                "--max-tokens",
                self.budget.max_tokens,
                self.budget_step.max_tokens,
                self.usage.tokens,
                set.max_tokens,
                add.max_tokens,
            )?,
            max_elapsed_ms: resumed_limit(
                "--max-time",
                self.budget.max_elapsed_ms,
                self.budget_step.max_elapsed_ms,
                self.usage.elapsed_ms,
                set.max_elapsed_ms,
                add.max_elapsed_ms,
            )?,
        };
        // A limit first set on resume extends by its own size later.
        self.budget_step = self.budget_step.merge_over(set).merge_over(add);
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub enum Command {
    Get,
    Create(TaskSpec, Budget),
    Edit(TaskSpec),
    Propose(TaskSpec),
    Accept,
    Reject,
    Resume(BudgetChange),
    Set(Status, Option<String>),
    /// The model's claim that the goal is done. Only the session's record of
    /// the work can accept it, and then turns it into a `Set`.
    Complete(Completion),
    Clear,
}

/// What the model offers as proof that a goal is done.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Completion {
    pub reason: Option<String>,
    /// Commands that passed.
    pub checks: Vec<String>,
    /// Why no command can check the result.
    pub unverified: Option<String>,
}

impl Command {
    pub fn parse(arg: &str) -> Result<Self, String> {
        let arg = arg.trim();
        let (verb, rest) = arg.split_once(char::is_whitespace).unwrap_or((arg, ""));
        let spec = |v: &str| TaskSpec {
            objective: v.trim().to_string(),
            ..TaskSpec::default()
        };
        match verb {
            "" | "get" if rest.is_empty() => Ok(Self::Get),
            "create" => {
                let (budget, objective) = parse_new_goal(rest)?;
                Ok(Self::Create(spec(objective), budget))
            }
            "edit" if !rest.trim().is_empty() => Ok(Self::Edit(spec(rest))),
            "accept" if rest.is_empty() => Ok(Self::Accept),
            "reject" if rest.is_empty() => Ok(Self::Reject),
            "pause" if rest.is_empty() => Ok(Self::Set(Status::Paused, None)),
            "resume" => {
                let (change, tail) = parse_budget_flags(rest)?;
                if !tail.is_empty() {
                    return Err("Use /goal resume [--max-turns [+]N] [--max-tokens [+]N] [--max-time [+]<duration>]".into());
                }
                Ok(Self::Resume(change))
            }
            "complete" if rest.is_empty() => Ok(Self::Set(Status::Complete, None)),
            "clear" if rest.is_empty() => Ok(Self::Clear),
            "get" | "edit" | "accept" | "reject" | "pause" | "complete" | "clear" =>
                Err("Use /goal [--max-turns N] [--max-tokens M] [--max-time <duration>] <objective> or /goal get|edit <objective>|accept|reject|pause|resume|complete|clear".into()),
            _ => {
                let (budget, objective) = parse_new_goal(arg)?;
                Ok(Self::Create(spec(objective), budget))
            }
        }
    }

    pub fn tool(name: &str, input: &serde_json::Value) -> Result<Self, String> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct CreateInput {
            #[serde(flatten)]
            spec: TaskSpec,
            #[serde(default)]
            budget: Budget,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Update {
            status: Option<Status>,
            reason: Option<String>,
            proposed: Option<TaskSpec>,
            #[serde(default)]
            checks: Vec<String>,
            unverified: Option<String>,
        }
        let invalid = |e: serde_json::Error| e.to_string();
        match name {
            "get_goal" => Ok(Self::Get),
            "create_goal" => {
                let parsed: CreateInput = serde_json::from_value(input.clone()).map_err(invalid)?;
                let Budget {
                    max_turns,
                    max_tokens,
                    max_elapsed_ms,
                } = parsed.budget;
                if [max_turns, max_tokens, max_elapsed_ms].contains(&Some(0)) {
                    return Err("A budget limit must be at least 1".into());
                }
                Ok(Self::Create(parsed.spec, parsed.budget))
            }
            "update_goal" => {
                let update: Update = serde_json::from_value(input.clone()).map_err(invalid)?;
                let unverified = update
                    .unverified
                    .map(|text| text.split_whitespace().collect::<Vec<_>>().join(" "));
                let checks: Vec<_> = update
                    .checks
                    .iter()
                    .map(|check| check.trim().to_owned())
                    .collect();
                if checks.iter().any(String::is_empty)
                    || unverified
                        .as_ref()
                        .is_some_and(|text| text.is_empty() || text.len() > 512)
                {
                    return Err(
                        "Expected nonempty checks, and an unverified reason of 1 to 512 bytes"
                            .into(),
                    );
                }
                let proof = !checks.is_empty() || unverified.is_some();
                if proof && update.status != Some(Status::Complete)
                    || !checks.is_empty() && unverified.is_some()
                {
                    return Err(
                        "Supply either checks or unverified, and only with status complete".into(),
                    );
                }
                match (update.status, update.proposed, update.reason) {
                    (None, Some(spec), None) => Ok(Self::Propose(spec)),
                    (Some(Status::Complete), None, reason) => Ok(Self::Complete(Completion { reason, checks, unverified })),
                    (Some(status @ (Status::Paused | Status::Blocked)), None, reason) =>
                        Ok(Self::Set(status, reason)),
                    _ => Err("Supply either proposed fields for human review or a status of paused, blocked or complete".into()),
                }
            }
            _ => Err("Unknown goal operation".into()),
        }
    }
}

impl Tasks {
    #[must_use]
    pub fn spec(&self) -> Option<&TaskSpec> {
        self.specs.get(&self.goal.as_ref()?.task_spec_ref)
    }

    #[must_use]
    pub fn proposal(&self) -> Option<&TaskSpec> {
        self.specs.get(&self.proposed?)
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.goal.is_some() && self.spec().is_none_or(|s| s.objective.is_empty())
            || self.proposed.is_some() && (self.proposal().is_none() || self.goal.is_none())
            || self.plan.as_ref().is_some_and(|p| {
                !self.specs.contains_key(&p.task_spec_ref)
                    || p.goal_id
                        .is_some_and(|id| self.goal.as_ref().is_none_or(|g| g.id != id))
                    || p.approval_revision.is_some_and(|id| id != p.revision)
            })
        {
            return Err("Invalid session task reference".into());
        }
        Ok(())
    }

    fn intern(&mut self, spec: TaskSpec) -> Uuid {
        if let Some((id, _)) = self.specs.iter().find(|(_, s)| **s == spec) {
            return *id;
        }
        let id = Uuid::new_v4();
        self.specs.insert(id, spec);
        id
    }

    fn prune(&mut self) {
        self.specs.retain(|id, _| {
            self.goal.as_ref().is_some_and(|g| g.task_spec_ref == *id)
                || self.plan.as_ref().is_some_and(|p| p.task_spec_ref == *id)
                || self.proposed == Some(*id)
        });
    }

    pub fn apply(&mut self, command: Command) -> Result<(), String> {
        const MISSING: &str = "No goal. Use /goal <objective> to start one.";
        match command {
            Command::Get => return Ok(()),
            Command::Create(spec, budget) => self.create_goal(&spec, budget)?,
            Command::Resume(change) => {
                let goal = self.goal.as_mut().ok_or(MISSING)?;
                goal.change_budget(&change)?;
                goal.status = Status::Active;
                goal.reason = None;
                goal.checked = false;
                goal.stalled_turns = 0;
            }
            Command::Edit(ref patch) | Command::Propose(ref patch) => {
                if self
                    .goal
                    .as_ref()
                    .is_some_and(|goal| goal.status == Status::Complete)
                {
                    return Err(
                        "The goal is already complete. Use /goal <objective> to start a new goal, or /goal resume to reopen it."
                            .into(),
                    );
                }
                let current = self.spec().ok_or(MISSING)?;
                let spec = current.overlay(patch)?;
                if *current == spec {
                    return Err("The proposed task is unchanged".into());
                }
                let id = self.intern(spec);
                if matches!(command, Command::Propose(_)) {
                    self.proposed = Some(id);
                } else {
                    self.replace_spec(id)?;
                }
            }
            Command::Accept => self.replace_spec(self.proposed.ok_or("No proposed changes")?)?,
            Command::Reject => {
                self.proposed.take().ok_or("No proposed changes")?;
            }
            Command::Set(status, reason) => {
                let goal = self.goal.as_mut().ok_or(MISSING)?;
                if goal.status == Status::Complete {
                    return Err(
                        "The goal is already complete. Use /goal <objective> to start a new goal, or /goal resume to reopen it."
                            .into(),
                    );
                }
                if status == Status::Blocked
                    && reason.as_deref().is_none_or(|s| s.trim().is_empty())
                {
                    return Err("A blocked goal requires a concrete reason".into());
                }
                if status == Status::Complete && self.proposed.is_some() {
                    return Err("Resolve proposed changes before completing the goal".into());
                }
                goal.status = status;
                goal.reason = reason;
                goal.checked = false;
                if status == Status::Active {
                    goal.stalled_turns = 0;
                }
            }
            Command::Complete(_) => {
                return Err("Completing a goal requires the record of its work".into());
            }
            Command::Clear => {
                self.goal = None;
                self.proposed = None;
                self.plan = None;
            }
        }
        self.prune();
        Ok(())
    }

    fn create_goal(&mut self, spec: &TaskSpec, budget: Budget) -> Result<(), String> {
        if self
            .goal
            .as_ref()
            .is_some_and(|g| g.status != Status::Complete)
        {
            return Err("A goal already exists. Use /goal edit <objective> or /goal clear.".into());
        }
        let spec = TaskSpec::default().overlay(spec)?;
        if spec.objective.is_empty() {
            return Err("A goal requires an objective".into());
        }
        self.goal = Some(Goal {
            id: Uuid::new_v4(),
            task_spec_ref: self.intern(spec),
            status: Status::Active,
            usage: Usage::default(),
            budget_step: budget.clone(),
            budget,
            reason: None,
            checked: false,
            stalled_turns: 0,
        });
        self.plan = None;
        self.proposed = None;
        Ok(())
    }

    fn replace_spec(&mut self, id: Uuid) -> Result<(), String> {
        let goal = self.goal.as_mut().ok_or("No goal")?;
        if goal.status == Status::Complete {
            return Err(
                "The goal is already complete. Use /goal <objective> to start a new goal, or /goal resume to reopen it."
                    .into(),
            );
        }
        goal.task_spec_ref = id;
        goal.stalled_turns = 0;
        self.proposed = None;
        self.plan = None;
        Ok(())
    }

    pub fn draft(&mut self, patch: &TaskSpec, body: &str, legacy: bool) -> Result<(), String> {
        let goal_id = self.goal.as_ref().filter(|_| self.ready()).map(|g| g.id);
        let spec = self
            .spec()
            .filter(|_| goal_id.is_some())
            .cloned()
            .unwrap_or_default()
            .overlay(patch)?;
        let task_spec_ref = self.intern(spec);
        self.plan = Some(Plan {
            goal_id,
            task_spec_ref,
            implementation: body.trim().to_owned(),
            legacy,
            revision: Uuid::new_v4(),
            approval_revision: None,
        });
        self.prune();
        Ok(())
    }

    #[must_use]
    pub fn plan_spec(&self) -> Option<&TaskSpec> {
        self.specs.get(&self.plan.as_ref()?.task_spec_ref)
    }

    #[must_use]
    pub fn plan_document(&self) -> Option<String> {
        let plan = self.plan.as_ref()?;
        let spec = self.specs.get(&plan.task_spec_ref)?;
        Some(spec.document(&plan.implementation, plan.legacy))
    }

    #[must_use]
    pub fn approved_implementation(&self) -> Option<&str> {
        let goal = self.goal.as_ref()?;
        let plan = self.plan.as_ref()?;
        (plan.goal_id == Some(goal.id)
            && plan.task_spec_ref == goal.task_spec_ref
            && plan.approval_revision == Some(plan.revision))
        .then_some(plan.implementation.as_str())
    }

    pub fn approve(&mut self, revision: Uuid) -> Result<(), String> {
        let ready = self.ready();
        let plan = self
            .plan
            .as_mut()
            .filter(|p| p.revision == revision)
            .ok_or("Plan revision changed")?;
        if plan.approval_revision == Some(revision) {
            return Ok(());
        }
        if let Some(id) = plan.goal_id {
            let goal = self
                .goal
                .as_mut()
                .filter(|g| ready && g.id == id)
                .ok_or("The goal changed during review. Review the current task first.")?;
            goal.task_spec_ref = plan.task_spec_ref;
        }
        plan.approval_revision = Some(revision);
        self.prune();
        Ok(())
    }

    #[must_use]
    pub fn ready(&self) -> bool {
        self.goal
            .as_ref()
            .is_some_and(|g| g.status == Status::Active)
            && self.proposed.is_none()
    }
}
