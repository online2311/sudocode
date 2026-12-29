//! What a verifier has to know about a command at once, because one that proves nothing
//! takes the evidence from its whole check.
use super::{is_executed_check, Assignment, Check, Started};
use runtime::{collaboration::quote_commands, shell_check::expects_failure};
use serde_json::{json, Value};

/// These can come before a test tool, as in `python3 -m pytest` or `timeout 60 npm test`.
const LAUNCHERS: &[&str] = &[
    "-m", "bundle", "env", "exec", "npx", "poetry", "run", "time", "timeout", "uv",
];
const TEST_TOOLS: &[&str] = &[
    "ctest", "jest", "mocha", "phpunit", "pytest", "rspec", "tox", "unittest", "vitest",
];
/// These run the tests of a project with a word such as `test`.
const BUILD_TOOLS: &[&str] = &[
    "bun",
    "cargo",
    "deno",
    "dotnet",
    "go",
    "gradle",
    "gradlew",
    "make",
    "manage.py",
    "mvn",
    "mvnw",
    "node",
    "npm",
    "playwright",
    "pnpm",
    "swift",
    "yarn",
];
/// With these, a test tool runs no test.
const WITHOUT_TESTS: &[&str] = &[
    "--co",
    "--collect-only",
    "--dry-run",
    "--help",
    "--if-present",
    "--list",
    "--listTests",
    "--no-run",
    "--passWithNoTests",
    "--version",
    "-DskipTests",
    "-V",
    "-h",
    "-list",
];

fn base(program: &str) -> &str {
    program.rsplit('/').next().unwrap_or(program)
}

fn names_tests(word: &str) -> bool {
    matches!(word, "test" | "--test" | "nextest") || word.starts_with("test:")
}

/// Whether this command could run tests, also those of a file such as `test_store.py`.
/// Nobody expects those to fail, and a wrong yes costs only another check, so any word
/// counts, except the shell's own `test`.
pub(super) fn may_run_tests(command: &str) -> bool {
    let command = command.replace(['"', '\'', '(', ')', ';', '&', '|', '!'], " ");
    let words: Vec<_> = command.split_whitespace().collect();
    words.iter().enumerate().any(|(at, word)| {
        let own = *word == "test" && (at == 0 || words.get(at + 1) == Some(&"$?"));
        let name = base(word);
        let mut parts = name.split(|c: char| !c.is_ascii_alphanumeric());
        !own && (TEST_TOOLS.contains(&name)
            || parts.any(|part| matches!(part, "test" | "tests" | "nextest")))
    })
}

/// Whether one of these commands, which `&&` joins, runs tests. What this does not know
/// counts as no, because nobody can list every command that only shows something.
fn runs_tests(commands: &str) -> bool {
    // A quoted `&&` joins nothing.
    let is_cut = |part: &str| {
        ['"', '\'']
            .iter()
            .any(|q| part.matches(*q).count() % 2 == 1)
    };
    if commands.split("&&").any(is_cut) {
        return false;
    }
    let launches = |word: &str| {
        LAUNCHERS.contains(&word)
            || base(word).starts_with("python")
            || word.contains('=')
            || word.starts_with(|c: char| c.is_ascii_digit())
    };
    commands.split("&&").any(|command| {
        let words = command.split_whitespace();
        let words: Vec<_> = words.skip_while(|word| launches(word)).collect();
        let tool = base(words.first().copied().unwrap_or_default());
        // Behind `--`, and for a script of `node`, the word is only data.
        let mut own = words.iter().take_while(|word| **word != "--");
        let project = BUILD_TOOLS.contains(&tool)
            && own.any(|word| names_tests(word) && (tool != "node" || *word == "--test"));
        // The end of a pipe can be the check instead.
        let other = |word: &&str| word.starts_with('|') || WITHOUT_TESTS.contains(word);
        (project || TEST_TOOLS.contains(&tool)) && !words.iter().any(other)
    })
}

/// Whether the check in `checks[at]`, which can hide a failure, passed by itself in a
/// later call. Only a call that reported success counts, because the exit code of
/// another one can come from any of its commands.
pub(super) fn repeated(checks: &[Check], at: usize) -> bool {
    let check = &checks[at];
    let Some(alone) = check.alone.as_deref() else {
        return false;
    };
    // `alone; test $? -eq 2` settles it too.
    let fails = |later: &Check| {
        let rest = later.command.strip_prefix(alone);
        later.expected && rest.is_some_and(|rest| rest.starts_with(';'))
    };
    let same = |later: &Check| later.alone.as_deref() == Some(alone) || fails(later);
    let mut later = checks[at + 1..].iter();
    check.hidden.is_some()
        && check.passed()
        && later.any(|l| l.background.is_none() && l.proves() && same(l))
}

/// `command` in the form that proves that it ends with `code`.
fn failing(command: &str, code: i64) -> Option<String> {
    let form = format!("{command}; test $? -eq {code}");
    let usable = form.len() <= 160 && !form.contains('\n') && expects_failure(&form);
    usable.then(|| quote_commands([form.as_str()]))
}

impl Check {
    /// Whether this shows that the work is right also beside a command that was refused
    /// or had to fail.
    pub(super) fn tests(&self) -> bool {
        self.proves() && !self.expected && self.alone.as_deref().is_some_and(runs_tests)
    }

    /// What a failed command means. The verifier could say of every failure that it was
    /// expected, also if a test found a defect, so this check stays without evidence.
    fn failure(&self, has_to_pass: bool) -> String {
        // Another code means that it could not run or was stopped.
        let code = self.exit_code.filter(|code| (1..=125).contains(code));
        let code = code.filter(|_| !has_to_pass && !expects_failure(&self.command));
        let expected = code.map_or_else(String::new, |code| {
            let form = failing(&self.command, code)
                .unwrap_or_else(|| "`command; test $? -eq 2`, with its exact exit code".to_owned());
            format!(" If the command has to fail, name it in your reply with the form that proves this in the next check: {form}. Use that form at once for every other command that has to fail.")
        });
        format!("This command failed. As long as its last foreground run fails, your whole check gives no evidence, and no other command makes up for that. Still run the other checks. If the work is at fault, begin your reply with VERIFICATION_FAILED, also if this command passes later. Otherwise, say what is wrong with the command or its environment.{expected}")
    }
}

impl Assignment {
    /// Add to the result of a command of a verifier what it means for its check.
    pub(in super::super) fn annotate(&self, started: &Started, result: &mut String) {
        let Some(note) = self.note(started) else {
            return;
        };
        // The start of a long result is always shown, and the fields are sorted.
        if let Ok(Value::Object(mut fields)) = serde_json::from_str(result) {
            fields.insert("check_note".into(), json!(note));
            if let Ok(text) = serde_json::to_string_pretty(&fields) {
                *result = text;
            }
        }
    }

    fn note(&self, started: &Started) -> Option<String> {
        let Started::Check(at) = started else {
            return None;
        };
        let checks = self.checks();
        let check = &checks[*at];
        if self.role != "verifier" || check.background.is_some() || !is_executed_check(check) {
            return None;
        }
        if !check.passed() {
            // Nobody expects these to fail.
            let has_to_pass =
                self.required_checks.contains(&check.command) || may_run_tests(&check.command);
            return Some(check.failure(has_to_pass));
        }
        let reason = check.hidden?;
        let mut alone = check.alone.as_deref();
        // Beside the required commands, another one may only show text.
        if !self.required_checks.is_empty() {
            let mut required = self.required_checks.iter();
            let same = required.find(|required| {
                let shown = checks.iter().any(|c| c.command == **required && c.proves());
                alone.is_some()
                    && runtime::shell_check::check_alone(required).as_deref() == alone
                    && !shown
            });
            alone = Some(same?.as_str());
        }
        // The task expects its own commands to pass.
        let form = alone
            .filter(|command| self.required_checks.is_empty() && !may_run_tests(command))
            .and_then(|command| failing(command, 2));
        let fails = form.map_or_else(String::new, |form| {
            format!(" If it has to fail, run only {form} instead, with its exact exit code, which `; echo $?` shows.")
        });
        let again = match alone {
            Some(command) if command.len() <= 160 && !command.contains('\n') => format!(
                "Run the check again by itself, exactly as {}.{fails} Until that passes",
                quote_commands([command])
            ),
            Some(_) => "Run the check again by itself, without what follows it or reads its output. Until that passes".to_owned(),
            None => "Nothing can make up for that in this check, so name the command in your reply and how to run it by itself in the next check. Instead of `source .venv/bin/activate`, run a program by its path, as in `.venv/bin/python -m pytest`. With it".to_owned(),
        };
        Some(format!(
            "This command can hide a failure: {reason}. {again}, your whole check gives no evidence."
        ))
    }
}
