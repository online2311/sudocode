//! Scheduling classification, shared by every tool executor.
//!
//! Concurrency is independent of permission: an approved writer still needs a
//! serial barrier. Unknown commands and syntax remain executable, but serial.

mod commands;
mod flags;

use serde_json::Value;
use tree_sitter::{Node, Parser};

/// Built-in calls whose executions may overlap. Dynamic tools supply their
/// own capability through `ToolExecutor::is_concurrency_safe`.
#[must_use]
pub fn builtin_is_concurrency_safe(name: &str, input: &str) -> bool {
    let Ok(input) = serde_json::from_str::<Value>(input) else {
        return false;
    };
    match crate::tool_names::canonicalize_tool_name(name).as_str() {
        "bash" => input
            .get("command")
            .and_then(Value::as_str)
            .is_some_and(bash_is_read_only),
        "read_file" | "read_tool_output" | "glob_search" | "grep_search" | "ToolSearch"
        | "WebFetch" | "WebSearch" | "pid_status" | "pid_output" | "agent_list" | "agent_spawn"
        | "pid_fork" | "CronList" | "AskUserQuestion" => true,
        _ => false,
    }
}

/// Recognize literal read-only shell commands, including pipes and lists.
/// A real Bash syntax tree prevents quoted operators from being mistaken for
/// shell structure. Expansions, executable substitutions, writes and unknown
/// syntax are serial; classification never evaluates a shell expression.
#[must_use]
pub fn bash_is_read_only(command: &str) -> bool {
    bash_only_reads_or(command, |_| false)
}

/// The same for a call whose other commands `known` accepts by their literal words.
pub fn bash_only_reads_or(command: &str, known: impl Fn(&[String]) -> bool) -> bool {
    let Some(LiteralCall { commands, .. }) = literal_call(command) else {
        return false;
    };
    // Match CC's conservative handling of cwd changes around Git. Each Bash
    // invocation already owns its process cwd; this rule also avoids treating
    // a different repository's command configuration as known read-only input.
    let has_cd = commands.iter().any(|args| args[0] == "cd");
    let has_git = commands.iter().any(|args| args[0] == "git");
    let mut commands = commands.iter();
    !(has_cd && has_git) && commands.all(|args| command_is_read_only(args) || known(args))
}

/// A call that is only pipes and lists of commands in literal words: nothing is
/// expanded or substituted, nothing is written to a file, and no job stays behind.
#[derive(Default)]
pub(crate) struct LiteralCall {
    /// The words of each command, the program first.
    pub(crate) commands: Vec<Vec<String>>,
    /// The files that a `<` reads.
    pub(crate) inputs: Vec<String>,
    /// The words with a pattern that the shell replaces by the names it matches.
    pub(crate) patterns: Vec<String>,
}

pub(crate) fn literal_call(command: &str) -> Option<LiteralCall> {
    if command.is_empty() || command.len() > 64 * 1024 {
        return None;
    }
    // A backslash before a line break joins the two lines for the shell, also in the
    // middle of a word, where the word read here keeps the break. A control character
    // such as a carriage return is a blank for the parser and a character of the word
    // for the shell, so after a backslash the parser joins lines that the shell parts.
    let blank = |c: char| c.is_control() && c != '\n' && c != '\t';
    if command.contains("\\\n") || command.contains(blank) {
        return None;
    }
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_bash::LANGUAGE.into())
        .ok()?;
    let tree = parser.parse(command, None)?;
    let root = tree.root_node();
    let mut call = LiteralCall::default();
    let literal = !root.has_error()
        && reads_all(root, command)
        && backslashes_are_quoted(root, command)
        && collect_commands(root, command, &mut call);
    (literal && !call.commands.is_empty()).then_some(call)
}

/// Whether the parser put every character into the tree. It leaves some out without an
/// error, such as the `-` of `uniq - 2>&1`, and the shell passes them on.
fn reads_all(root: Node<'_>, source: &str) -> bool {
    fn tokens(node: Node<'_>, source: &[u8], read: &mut usize) -> bool {
        if node.child_count() > 0 {
            let mut cursor = node.walk();
            return node
                .children(&mut cursor)
                .all(|child| tokens(child, source, read));
        }
        let between = source.get(*read..node.start_byte());
        *read = node.end_byte();
        between.is_some_and(blank)
    }
    fn blank(bytes: &[u8]) -> bool {
        bytes.iter().all(|byte| b" \t\n".contains(byte))
    }
    let mut read = 0;
    tokens(root, source.as_bytes(), &mut read) && blank(&source.as_bytes()[read..])
}

/// Whether every backslash is between quotes. Outside them the parser does not read
/// what the shell reads: it drops one before a blank together with the blank, and it
/// takes a line that begins with one as more words of the command above, which the
/// shell runs as a command of its own.
fn backslashes_are_quoted(root: Node<'_>, source: &str) -> bool {
    fn quoted(node: Node<'_>, ranges: &mut Vec<std::ops::Range<usize>>) {
        if matches!(node.kind(), "string" | "raw_string") {
            ranges.push(node.byte_range());
            return;
        }
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            quoted(child, ranges);
        }
    }
    let mut ranges = Vec::new();
    quoted(root, &mut ranges);
    let mut backslashes = source.match_indices('\\');
    backslashes.all(|(at, _)| ranges.iter().any(|range| range.contains(&at)))
}

fn collect_commands(node: Node<'_>, source: &str, call: &mut LiteralCall) -> bool {
    match node.kind() {
        "program" | "list" | "pipeline" | "redirected_statement" => {
            let mut cursor = node.walk();
            let valid = node.children(&mut cursor).all(|child| {
                if child.is_named() {
                    collect_commands(child, source, call)
                } else {
                    // Background shell jobs outlive this invocation's barrier.
                    matches!(child.kind(), ";" | "\n" | "&&" | "||" | "|" | "|&")
                }
            });
            valid
        }
        "command" => {
            let mut args = Vec::new();
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                // A `$` before a quote is a token of its own: Bash drops it, and the
                // words read here would not be the words that run.
                if !child.is_named() {
                    return false;
                }
                if child.kind() == "file_redirect" {
                    if !read_only_redirect(child, source, &mut call.inputs) {
                        return false;
                    }
                } else if let Some(word) = literal_word(child, source) {
                    if has_glob(child, source) {
                        call.patterns.push(word.clone());
                    }
                    args.push(word);
                } else {
                    return false;
                }
            }
            if args.is_empty() {
                return false;
            }
            if has_glob(node, source) && !commands::accepts_globs(&args[0]) {
                return false;
            }
            call.commands.push(args);
            true
        }
        "file_redirect" => read_only_redirect(node, source, &mut call.inputs),
        "comment" => true,
        _ => false,
    }
}

fn literal_word(node: Node<'_>, source: &str) -> Option<String> {
    if !literal_syntax(node, source) {
        return None;
    }
    let words = shell_words::split(&source[node.byte_range()]).ok()?;
    (words.len() == 1).then(|| words[0].clone())
}

fn literal_syntax(node: Node<'_>, source: &str) -> bool {
    // Reject expansion recursively, including within double quotes and joined
    // words. Single-quoted text remains literal, as it is to Bash itself.
    match node.kind() {
        "command_name" | "string" | "concatenation" => {
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                // A `$` right before the closing quote is that character. Before
                // anything else it can be a parameter such as `$*`, and before a quote
                // that opens it is `$"..."`, which Bash reads without the `$`.
                let closes = |token: Node<'_>| !token.is_named() && token.kind() == "\"";
                let literal = if child.is_named() {
                    literal_syntax(child, source)
                } else if child.kind() == "$" {
                    node.kind() == "string" && child.next_sibling().is_some_and(closes)
                } else {
                    node.kind() == "string" && closes(child)
                };
                if !literal {
                    return false;
                }
            }
        }
        "raw_string" | "word" | "string_content" | "number" => {
            // A number can hold a substitution after `#` (`0x1#$(...)`).
            if node.child_count() > 0 {
                return false;
            }
            if node.kind() == "word" && source[node.byte_range()].contains(['{', '}', '~']) {
                return false;
            }
        }
        _ => return false,
    }
    true
}

fn has_glob(node: Node<'_>, source: &str) -> bool {
    if matches!(node.kind(), "raw_string" | "string") {
        return false;
    }
    if node.kind() == "word" && source[node.byte_range()].contains(['*', '?', '[', ']']) {
        return true;
    }
    let mut cursor = node.walk();
    let found = node
        .named_children(&mut cursor)
        .any(|child| has_glob(child, source));
    found
}

fn read_only_redirect(node: Node<'_>, source: &str, inputs: &mut Vec<String>) -> bool {
    // Digits right before a redirection are its file descriptor for the shell, and a
    // word of the command for the parser.
    let before = source.as_bytes()[..node.start_byte()].last();
    if before.is_some_and(u8::is_ascii_digit) {
        return false;
    }
    // The parser takes the words after the destination into the redirection too, and
    // the shell takes them as words of the command: `>/d ev/null` writes `/d`.
    let mut cursor = node.walk();
    let words = node.named_children(&mut cursor);
    if words
        .filter(|word| word.kind() != "file_descriptor")
        .count()
        != 1
    {
        return false;
    }
    // Only a space and a tab part words for the shell. Any other blank character is a
    // character of the name: `>&2` followed by one writes a file with that name.
    let blank = [' ', '\t'];
    let raw = source[node.byte_range()].trim_matches(blank);
    if let Some(path) = raw
        .strip_prefix('<')
        .filter(|p| !p.starts_with(['<', '>', '&']))
    {
        let Ok(words) = shell_words::split(path.trim_matches(blank)) else {
            return false;
        };
        if words.len() != 1
            || words[0].starts_with("/dev/tcp/")
            || words[0].starts_with("/dev/udp/")
        {
            return false;
        }
        let mut cursor = node.walk();
        let literal = node.children(&mut cursor).all(|child| {
            if child.is_named() {
                literal_syntax(child, source)
            } else {
                child.kind() == "<"
            }
        });
        inputs.extend(words);
        return literal;
    }
    let text = raw.replace(blank, "");
    // Descriptor routing and the null device do not mutate a shared file.
    matches!(
        text.as_str(),
        "2>&1" | "1>&2" | ">&2" | ">/dev/null" | "1>/dev/null" | "2>/dev/null"
    )
}

pub(crate) fn command_is_read_only(args: &[String]) -> bool {
    let command = args[0].as_str();
    let args = &args[1..];
    match command {
        "cat" | "head" | "tail" | "ls" | "pwd" | "wc" | "cut" | "tr" | "comm" | "basename"
        | "dirname" | "readlink" | "realpath" | "stat" | "du" | "df" | "uname" | "whoami"
        | "id" | "true" | "false" | "echo" | "sleep" | "cd" | "grep" => true,
        "printf" => !args.iter().any(|arg| arg.starts_with("-v")),
        "sort" => !args.iter().any(|arg| {
            let flag = arg.split('=').next().unwrap_or(arg);
            (flag.starts_with("--")
                && ("--output".starts_with(flag) || "--compress-program".starts_with(flag)))
                || (flag.starts_with('-') && !flag.starts_with("--") && flag.contains('o'))
        }),
        "rg" => !args
            .iter()
            .any(|arg| arg.starts_with("--pre") || arg.starts_with("--hostname-bin")),
        "find" => !args.iter().any(|arg| {
            matches!(
                arg.as_str(),
                "-delete"
                    | "-exec"
                    | "-execdir"
                    | "-ok"
                    | "-okdir"
                    | "-fprint"
                    | "-fprint0"
                    | "-fprintf"
                    | "-fls"
            )
        }),
        // sed has executable and file-writing expressions. The common line
        // preview is recognized explicitly; arbitrary scripts remain serial.
        "sed" => {
            args.first().is_some_and(|arg| arg == "-n")
                && args.get(1).is_some_and(|script| {
                    script.strip_suffix('p').is_some_and(|range| {
                        !range.is_empty()
                            && range
                                .chars()
                                .all(|c| c.is_ascii_digit() || matches!(c, ',' | '$'))
                    })
                })
                && args.iter().skip(2).all(|arg| !arg.starts_with('-'))
        }
        "git" => git_is_read_only(args),
        "fd" | "fdfind" => commands::fd(args),
        "diff" => commands::diff(args),
        "gh" => commands::gh(args),
        _ => false,
    }
}

fn git_is_read_only(args: &[String]) -> bool {
    let Some((subcommand, args)) = args.split_first() else {
        return false;
    };
    if subcommand == "branch" {
        return commands::branch(args);
    }
    // No -c/-C, external helpers, arbitrary aliases, output files or mutation
    // subcommands. A permission grant does not change this scheduling rule.
    matches!(
        subcommand.as_str(),
        "status"
            | "diff"
            | "log"
            | "show"
            | "blame"
            | "ls-files"
            | "ls-tree"
            | "rev-parse"
            | "describe"
            | "shortlog"
    ) && !args.iter().any(|arg| {
        let flag = arg.split('=').next().unwrap_or(arg);
        flag.starts_with("--")
            && flag != "--"
            && [
                "--output",
                "--ext-diff",
                "--textconv",
                "--open-files-in-pager",
                "--exec",
            ]
            .iter()
            .any(|unsafe_flag| unsafe_flag.starts_with(flag))
            || (flag.starts_with('-') && !flag.starts_with("--") && flag.contains('o'))
    })
}
