//! Which commands of a check run tests, and what a verifier has to know about one at once,
//! because tests that prove nothing take the evidence from the whole check.
use super::{is_executed_check, shown, Assignment, Check, Started};
use runtime::{
    collaboration::quote_commands,
    shell_check::{check_alone, expects_failure, joined_checks, only_looks, tool_call},
    tool_concurrency::bash_only_reads_or,
};
use serde_json::{json, Value};
use std::path::Path;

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
/// In a word, these name tests, as in `tests/run_all.py` or `testDebugUnitTest`.
const TEST_WORDS: &[&str] = &["cypress", "test"];
/// With these, a test tool runs no test.
const WITHOUT_TESTS: &[&str] = &[
    "--co",
    "--collect-only",
    "--dry-run",
    "--fixtures",
    "--fixtures-per-test",
    "--help",
    "--if-present",
    "--just-print",
    "--list",
    "--list-tests",
    "--listTests",
    "--markers",
    "--no-run",
    "--passWithNoTests",
    "--recon",
    "--setup-only",
    "--setup-plan",
    "--show-only",
    "--version",
    "-Dmaven.test.skip",
    "-DskipTests",
    "-N",
    "-V",
    "-h",
    "-list",
];
/// These run tests themselves with the word `test`. What `npm test`, `make test` or
/// `tox` run is up to the project, so those are no runs of tests that change nothing.
const TEST_RUNNERS: &[&str] = &["cargo", "deno", "dotnet", "go", "playwright", "swift"];
/// A tool at one of these places was installed, and is no script of the project.
const INSTALLED: &[&str] = &[
    ".venv/bin",
    "venv/bin",
    "node_modules/.bin",
    "/bin",
    "/usr/bin",
    "/usr/local/bin",
    "/opt/homebrew/bin",
];
/// These only choose the tests, or how they run and are shown. Another option can write,
/// as `-u` updates the snapshots of `jest`.
const TEST_OPTIONS: &[&str] = &[
    "--all",
    "--all-features",
    "--all-targets",
    "--bail",
    "--ci",
    "--color",
    "--durations",
    "--exact",
    "--exitfirst",
    "--failfast",
    "--features",
    "--frozen",
    "--grep",
    "--ignored",
    "--lib",
    "--locked",
    "--maxfail",
    "--no-capture",
    "--no-fail-fast",
    "--no-header",
    "--nocapture",
    "--offline",
    "--output-on-failure",
    "--package",
    "--quiet",
    "--release",
    "--runInBand",
    "--show-output",
    "--silent",
    "--tb",
    "--test",
    "--test-threads",
    "--testNamePattern",
    "--tests",
    "--timeout",
    "--verbose",
    "--workspace",
    "-count",
    "-j",
    "-k",
    "-m",
    "-n",
    "-p",
    "-race",
    "-run",
    "-short",
    "-timeout",
];

fn base(program: &str) -> &str {
    program.rsplit('/').next().unwrap_or(program)
}

fn launches(word: &str) -> bool {
    LAUNCHERS.contains(&word)
        || base(word).starts_with("python")
        || word.contains('=')
        || word.starts_with(|c: char| c.is_ascii_digit())
}

fn names_tests(word: &str) -> bool {
    matches!(word, "test" | "--test" | "nextest") || word.starts_with("test:")
}

/// Whether these words of a test or build tool only list tests, build them or say what
/// would run.
fn runs_none(tool: &str, words: &[&str]) -> bool {
    let has = |flag| words.contains(&flag);
    let mut flags = words.iter().filter_map(|word| word.split('=').next());
    flags.any(|flag| WITHOUT_TESTS.contains(&flag))
        || words.get(1) == Some(&"help")
        || match tool {
            "cargo" => has("nextest") && has("list"),
            "go" => has("-c") || has("-n"),
            "gradle" | "gradlew" => {
                let mut pairs = words.windows(2);
                has("-m")
                    || pairs
                        .any(|pair| pair[0] == "-x" && pair[1].rsplit(':').next() == Some("test"))
            }
            "make" => words.iter().any(|word| {
                word.starts_with('-') && !word.starts_with("--") && word.contains(['n', 'q', 't'])
            }),
            "swift" | "tox" | "vitest" => has("list"),
            _ => false,
        }
}

/// `command` with `.` for the path `root`, but not for a part of another path.
fn without_root(command: &str, root: &Path) -> String {
    let root = root.to_string_lossy();
    let in_path = |c: char| c.is_alphanumeric() || matches!(c, '.' | '_' | '-' | '/');
    let mut out = String::new();
    let mut rest = command;
    // The path `/` names nothing.
    while let Some(at) = rest.find(&*root).filter(|_| root.len() > 1) {
        let (before, found) = rest.split_at(at);
        let after = &found[root.len()..];
        out.push_str(before);
        let starts = !out.ends_with(in_path);
        let ends = after.starts_with('/') || !after.starts_with(in_path);
        out.push_str(if starts && ends { "." } else { &root });
        rest = after;
    }
    out + rest
}

/// Whether this command could run tests, also those of a file such as `test_store.py`.
/// Nobody expects those to fail, and a wrong yes, as for `contest`, costs only another
/// check, so any word counts, except the shell's own `test`, what a call only looks at and
/// the path of the workspace `root`, which can be called `my-test`.
pub(super) fn may_run_tests(command: &str, root: Option<&Path>) -> bool {
    let command = &root.map_or_else(|| command.to_owned(), |root| without_root(command, root));
    if only_looks(command) {
        return false;
    }
    let command = command.replace(['"', '\'', '`', '(', ')', ';', '&', '|', '!', '>'], " ");
    let words: Vec<_> = command.split_whitespace().collect();
    words.iter().enumerate().any(|(at, word)| {
        let own = *word == "test" && (at == 0 || words.get(at + 1) == Some(&"$?"));
        let lower = word.to_ascii_lowercase().replace("latest", "");
        let mut parts = lower.split(|c: char| !c.is_ascii_alphanumeric());
        let spec = parts.any(|part| matches!(part, "spec" | "specs"));
        let mut names = TEST_TOOLS.iter().chain(TEST_WORDS);
        // `npm t`, `make check` or `gradle :app:check`
        let mut tasks = word.split(':');
        let mut before = words[..at].iter();
        let task = tasks.any(|task| matches!(task, "check" | "t" | "verify"))
            && before.any(|word| BUILD_TOOLS.contains(&base(word)));
        !own && (task || spec || names.any(|name| lower.contains(name)))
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
    commands.split("&&").any(|command| {
        let words = command.split_whitespace();
        let words: Vec<_> = words.skip_while(|word| launches(word)).collect();
        let tool = base(words.first().copied().unwrap_or_default());
        // Behind `--`, and for a script of `node`, the word is only data.
        let mut own = words.iter().take_while(|word| **word != "--");
        let project = BUILD_TOOLS.contains(&tool)
            && own.any(|word| names_tests(word) && (tool != "node" || *word == "--test"));
        // The end of a pipe can be the check instead.
        let piped = words.iter().any(|word| word.starts_with('|'));
        (project || TEST_TOOLS.contains(&tool)) && !piped && !runs_none(tool, &words)
    })
}

/// Whether this call only reads and runs tests, as every check does without harm to
/// itself. What this does not know counts as no.
pub(super) fn only_tests(tool: &str, input: &Value) -> bool {
    let command = input["command"].as_str().unwrap_or_default();
    tool == "bash" && input["run_in_background"] != true && bash_only_reads_or(command, is_test_run)
}

/// Whether these are the words of a test tool with nothing that could write beside the tests.
fn is_test_run(words: &[String]) -> bool {
    let words: Vec<_> = words.iter().map(String::as_str).collect();
    let launches = |word: &&&str| launches(word) && !word.contains('=');
    let at = words.iter().take_while(launches).count();
    let Some((program, args)) = words[at..].split_first() else {
        return false;
    };
    // In `python3 fix.py pytest` the word is only data for a script, and in
    // `python3 -m run pytest` for the module `run`.
    let is_module = |pair: &[&str]| {
        let python = base(pair[0]).starts_with("python");
        (!python || pair[1] == "-m") && (pair[0] != "-m" || pair[1] == *program)
    };
    // A script of the project can have the name of a tool.
    let installed = |program: &&str| {
        let folder = program.rsplit_once('/').map(|(folder, _)| folder);
        let folder = folder.map(|folder| folder.strip_prefix("./").unwrap_or(folder));
        folder.is_none_or(|folder| {
            let within = |place: &&str| {
                folder
                    .strip_suffix(place)
                    .is_some_and(|rest| rest.ends_with('/'))
            };
            let mut places = INSTALLED.iter();
            places.any(|place| folder == *place || (!place.starts_with('/') && within(place)))
        })
    };
    let harmless = |option: &&&str| {
        let name = option.split('=').next().unwrap_or_default();
        let name = name.trim_end_matches(|c: char| c.is_ascii_digit());
        let mut flags = name.chars().skip(1);
        **option == "--" || TEST_OPTIONS.contains(&name) || flags.all(|c| "bfqsvx".contains(c))
    };
    let (options, named): (Vec<_>, Vec<_>) = args.iter().partition(|word| word.starts_with('-'));
    let tool = base(program);
    let tests = match (tool, &named[..]) {
        // In `node fix.js --test` the option is for the script.
        ("node", _) => args.first() == Some(&"--test") && options == ["--test"],
        ("vitest", named) => named.first() != Some(&"init"),
        ("cargo", ["nextest", "run", ..]) => true,
        (tool, named) if TEST_RUNNERS.contains(&tool) => named.first() == Some(&"test"),
        (tool, _) => tool != "tox" && TEST_TOOLS.contains(&tool),
    };
    tests
        && words[..=at].windows(2).all(is_module)
        && words[..=at].iter().all(installed)
        && options.iter().all(|option| harmless(&option))
        && !runs_none(tool, &words[at..])
}

/// Whether this command, one part of a check, is a run of tests by a test tool.
fn is_one_test_run(part: &str) -> bool {
    let runs = std::cell::Cell::new(false);
    let known = |words: &[String]| {
        let tests = is_test_run(words);
        runs.set(runs.get() || tests);
        tests
    };
    bash_only_reads_or(part, known) && runs.get()
}

/// The commands of the check `alone` if `&&` joins only runs of tests, so that each of
/// them by itself proves what it proved in the call that joined them. Any other
/// command can prepare the next one in ways that end with its shell, as `pushd` or
/// `conda activate` do, and nobody can list those. Then only the whole check proves it.
fn joined_tests(alone: &str) -> Option<Vec<&str>> {
    joined_checks(alone).filter(|parts| parts.iter().all(|part| is_one_test_run(part)))
}

/// Whether the check in `checks[at]`, which can hide a failure, passed by itself in a
/// later call, or each of the test runs that `&&` joins in it did. Only a call that
/// reported success counts, because the exit code of another one can come from any of
/// its commands.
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
    let later = |same: &dyn Fn(&Check) -> bool| {
        let mut later = checks[at + 1..].iter();
        later.any(|l| l.background.is_none() && l.proves() && same(l))
    };
    let passed = |command: &str| later(&|l| l.alone.as_deref() == Some(command));
    let each = || joined_tests(alone).is_some_and(|parts| parts.into_iter().all(passed));
    check.hidden.is_some() && check.passed() && (passed(alone) || later(&fails) || each())
}

/// `command`, which runs no tests, in the form that proves that it ends with `code`.
fn failing(command: &str, code: i64) -> Option<String> {
    let form = format!("{command}; test $? -eq {code}");
    let usable = form.len() <= 160 && !form.contains('\n') && expects_failure(&form);
    usable.then(|| quote_commands([form.as_str()]))
}

impl Check {
    /// Whether this shows that the work is right also beside a command that failed or was
    /// refused.
    pub(super) fn tests(&self) -> bool {
        self.proves() && !self.expected && self.alone.as_deref().is_some_and(runs_tests)
    }

    /// Whether the test tool is not installed, so that this command tested nothing.
    /// `output` is its result.
    pub(super) fn finds_no_tool(&self, output: &Value) -> bool {
        let Some(words) = tool_call(self.alone.as_deref().unwrap_or(&self.command)) else {
            return false;
        };
        let mut pairs = words.windows(2);
        let module = pairs.find(|pair| pair[0] == "-m" && TEST_TOOLS.contains(&pair[1]));
        let says = match module {
            Some(pair) => vec![format!(": No module named {}", pair[1])],
            // As `bash` and `dash` say it.
            None => [
                "command not found",
                "not found",
                "No such file or directory",
            ]
            .map(|reason| format!(": {}: {reason}", words[0]))
            .to_vec(),
        };
        // A test can print this too, but not before its tool prints anything.
        let starts = |stream| {
            let text = output[stream].as_str().unwrap_or_default();
            let line = text.trim_start().lines().next().unwrap_or_default();
            says.iter().any(|end| line.ends_with(end))
        };
        starts("stderr") || starts("stdout")
    }

    /// What a failed command means. `cost` is what it does to the check.
    fn failure(&self, has_to_pass: bool, cost: &str) -> String {
        // Another code means that it could not run or was stopped.
        let code = self.exit_code.filter(|code| (1..=125).contains(code));
        let code =
            code.filter(|_| !has_to_pass && !self.may_test && !expects_failure(&self.command));
        let expected = code
            .and_then(|code| failing(&self.command, code))
            .map_or_else(String::new, |form| {
                format!(" If it has to fail, show that with {form}.")
            });
        let seen = if has_to_pass {
            ""
        } else {
            ", because the user sees that it failed"
        };
        format!("This command failed. If the work is at fault, begin your reply with VERIFICATION_FAILED, also if this command passes later. Otherwise, say what is wrong with the command or its environment{seen}.{expected} As long as its last foreground run fails, {cost}.")
    }
}

impl Assignment {
    /// Whether nobody expects this command to fail. To look at the output of a required
    /// check again, as in `check | head`, does no harm if that runs no tests.
    pub(super) fn has_to_pass(&self, check: &Check) -> bool {
        self.required_checks.contains(&check.command)
            || check.failed() && self.required(check).is_some()
            || !check.lacks_tool && check.may_test
    }

    /// The required check that this one is, maybe in another form such as `check 2>&1`.
    fn required(&self, check: &Check) -> Option<&str> {
        let mut required = self.required_checks.iter().map(String::as_str);
        required.find(|required| {
            *required == check.command
                || check.alone.is_some() && check_alone(required) == check.alone
        })
    }

    /// Whether the required checks, or tests if there are none, passed by themselves.
    pub(super) fn proven(&self, checks: &[&Check]) -> bool {
        if self.required_checks.is_empty() {
            return checks.iter().any(|check| check.tests());
        }
        let mut required = self.required_checks.iter();
        required.all(|required| shown(checks, required))
    }

    /// Whether this command takes the evidence from its check.
    pub(super) fn spoils(&self, check: &Check, proven: bool) -> bool {
        (check.failed() || check.hides()) && (!proven || self.has_to_pass(check))
    }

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
        let required = &self.required_checks;
        let has_to_pass = self.has_to_pass(check);
        let cost = |has_to_pass| match (has_to_pass, required.is_empty()) {
            (true, _) => "your whole check gives no evidence",
            (_, true) => {
                "your check gives evidence only if tests of the project pass by themselves"
            }
            _ => "your check gives evidence only if the required checks pass by themselves",
        };
        if !check.passed() {
            return Some(check.failure(has_to_pass, cost(has_to_pass)));
        }
        let reason = check.hidden?;
        let own = self.required(check);
        // Beside the required commands, another one may only show text.
        let settled = own.is_none_or(|own| shown(&checks.iter().collect::<Vec<_>>(), own));
        if !required.is_empty() && !has_to_pass && settled {
            return None;
        }
        let alone = own.or(check.alone.as_deref());
        // The task expects its own commands to pass.
        let form = alone
            .filter(|_| !has_to_pass && !check.may_test && own.is_none())
            .and_then(|command| failing(command, 2));
        let fails = form.map_or_else(String::new, |form| {
            format!(" If it has to fail, run only {form} instead, with its exact exit code, which `; echo $?` shows.")
        });
        let again = match alone {
            Some(command) if command.len() <= 160 && !command.contains('\n') => {
                // As the brief says: each command by itself. A required one counts only
                // as it is written.
                let parts = joined_tests(command).filter(|_| own.is_none());
                let each = parts.map_or_else(String::new, |parts| {
                    format!(", or each of its commands by itself: {}", quote_commands(parts))
                });
                format!(
                    "Run the check again by itself, exactly as {}{each}.{fails} Until that passes",
                    quote_commands([command])
                )
            }
            Some(_) => "Run the check again by itself, without what follows it or reads its output. Until that passes".to_owned(),
            None if check.command.contains("activate") => "Nothing can settle that in this check. Run a program of a virtual environment by its path, as in `.venv/bin/python -m pytest`. With this command".to_owned(),
            None => "Nothing can settle that in this check. With this command".to_owned(),
        };
        Some(format!(
            "This command can hide a failure: {reason}. {again}, {}.",
            cost(has_to_pass)
        ))
    }
}
