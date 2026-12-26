//! What the exit code of a shell call says about the check in it. Models often
//! wrap a check, and some wrappers report success when the check failed.
use std::path::Path;

use tree_sitter::{Node, Parser};

/// Commands that show text or prepare a check. Nobody claims that they passed.
const QUIET: &[&str] = &[
    ".", ":", "awk", "cat", "cd", "column", "cut", "date", "echo", "export", "head", "kill",
    "less", "ls", "mkdir", "mktemp", "pkill", "more", "nl", "printf", "pwd", "rm", "sed", "sleep",
    "sort", "source", "tail", "tee", "touch", "tr", "trap", "true", "uniq", "wait", "wc",
];

/// These match text, such as the word `FAILED`, unless they are told not to show it.
const FILTERS: &[&str] = &["egrep", "fgrep", "grep", "rg"];

const SHELLS: &[&str] = &["bash", "dash", "sh", "zsh"];

type Hidden = Option<&'static str>;
const REPLACED: Hidden = Some("a later command replaces its exit code, so join them with `&&`");
const UNCLEAR: Hidden = Some("its exit code is unclear");
const PIPED: Hidden = Some(
    "the end of the pipe replaces its exit code, unless `grep -q` or `jq -e` there is the check",
);

/// The command without a leading `cd` to the workspace. Every call starts there,
/// so both forms are the same check.
#[must_use]
pub fn bare_command<'a>(command: &'a str, root: Option<&Path>) -> &'a str {
    let command = command.trim();
    let bare = || {
        let rest = command.strip_prefix("cd ")?.trim_start();
        let (path, rest) = match rest.chars().next()? {
            quote @ ('"' | '\'') => rest[1..].split_once(quote)?,
            _ => rest.split_at(rest.find([' ', ';', '&', '\n'])?),
        };
        let rest = rest.trim_start_matches(' ');
        let rest = rest
            .strip_prefix("&&")
            .or_else(|| rest.strip_prefix(';'))
            .or_else(|| rest.strip_prefix('\n'))?
            .trim_start();
        let root = root?.canonicalize().ok()?;
        // Bash and the file system can disagree on what `link/..` is.
        let same = !path.contains("..") && root.join(path).canonicalize().ok()? == root;
        (same && !rest.is_empty()).then_some(rest)
    };
    bare().unwrap_or(command)
}

/// Why exit code 0 does not mean that every command in this Bash call passed.
/// A call that this cannot judge counts as unclear, because the model can run the
/// check by itself instead.
#[must_use]
pub fn hidden_failure(command: &str) -> Option<&'static str> {
    Shell::default().script(command)
}

fn children(node: Node<'_>) -> Vec<Node<'_>> {
    let mut cursor = node.walk();
    node.children(&mut cursor)
        .filter(|child| child.kind() != "comment")
        .collect()
}

fn named(node: Node<'_>) -> Vec<Node<'_>> {
    children(node).into_iter().filter(Node::is_named).collect()
}

fn stages(pipeline: Node<'_>) -> Vec<Node<'_>> {
    named(pipeline)
        .into_iter()
        .flat_map(|stage| match (stage.kind(), stage.named_child(0)) {
            // `a | b 2>&1 | c` holds `a | b` in its first stage.
            ("redirected_statement", Some(inner)) if inner.kind() == "pipeline" => stages(inner),
            _ => vec![stage],
        })
        .collect()
}

/// The only content of a string, as in `"$(a)"`.
fn unquoted(value: Node<'_>) -> Node<'_> {
    match named(value)[..] {
        [only] if value.kind() == "string" => only,
        _ => value,
    }
}

/// Whether another command follows `<<EOF` on its line. The heredoc holds it here.
fn continues(redirected: Node<'_>) -> bool {
    named(redirected)
        .into_iter()
        .filter(|part| part.kind() == "heredoc_redirect")
        .flat_map(named)
        .any(|part| !part.kind().starts_with("heredoc_") && !part.kind().ends_with("_redirect"))
}

/// The options in force at one point of a script.
#[derive(Clone, Copy, Default)]
struct Shell<'a> {
    source: &'a str,
    /// `set -e`
    stops: bool,
    pipefail: bool,
    /// In a group, where `set` can have no effect or a wider one.
    grouped: bool,
}

impl<'a> Shell<'a> {
    fn script(self, source: &str) -> Hidden {
        let mut parser = Parser::new();
        let tree = parser
            .set_language(&tree_sitter_bash::LANGUAGE.into())
            .ok()
            .and_then(|()| parser.parse(source, None))
            .filter(|tree| !tree.root_node().has_error());
        let Some(tree) = tree else { return UNCLEAR };
        Shell { source, ..self }.block(&children(tree.root_node()))
    }

    /// Judge statements that run one after another.
    fn block(mut self, nodes: &[Node<'_>]) -> Hidden {
        if nodes.iter().any(|node| node.kind() == "&") {
            return Some("it runs in the background, so start a server with `run_in_background` and check it in another call");
        }
        let statements: Vec<_> = nodes.iter().filter(|node| node.is_named()).collect();
        let (last, earlier) = statements.split_last()?;
        for node in earlier {
            if self.name(**node) == Some("set") && !self.grouped {
                self.set(self.words(**node));
            } else if !self.quiet(**node) {
                if !self.stops_at(**node) {
                    return REPLACED;
                }
                if let Some(reason) = self.judge(**node) {
                    return Some(reason);
                }
            }
        }
        self.judge(**last)
    }

    fn group(self, node: Node<'_>) -> Hidden {
        let shell = Self {
            grouped: true,
            ..self
        };
        shell.block(&children(node))
    }

    fn set(&mut self, options: Vec<&str>) {
        // `set +e` turns an option off again.
        if options.iter().any(|option| option.starts_with('+')) {
            (self.stops, self.pipefail) = (false, false);
            return;
        }
        for option in options {
            self.pipefail |= option == "pipefail";
            self.stops |= option == "errexit" || is_short(option, 'e');
        }
    }

    /// Why this statement can succeed although a command in it failed.
    fn judge(self, node: Node<'_>) -> Hidden {
        match node.kind() {
            "command" => self.command(node),
            "test_command" => None,
            "negated_command" => self.unstopped().judge(node.named_child(0)?),
            "subshell" | "compound_statement" => self.group(node),
            "redirected_statement" => {
                let body = node.named_child(0)?;
                let script = self.name(body).is_some_and(|name| SHELLS.contains(&name))
                    && named(node)
                        .iter()
                        .any(|part| part.kind() == "heredoc_redirect");
                if script || continues(node) {
                    return UNCLEAR;
                }
                self.judge(body)
            }
            "list" => {
                let (left, right) = (node.named_child(0)?, node.named_child(1)?);
                let either = children(node).iter().any(|child| child.kind() == "||");
                let left = self.unstopped().judge(left);
                if either && self.exits(right) {
                    return left;
                }
                if either && self.shows(right) {
                    return Some("the command after `||` succeeds when it fails");
                }
                left.or_else(|| self.judge(right))
            }
            "pipeline" => {
                let stages = stages(node);
                let (last, earlier) = stages.split_last()?;
                if self.pipefail {
                    return stages.iter().find_map(|stage| self.judge(*stage));
                }
                if earlier.iter().all(|stage| self.quiet(*stage)) || !self.shows(*last) {
                    return self.judge(*last);
                }
                PIPED
            }
            // It passes on the exit code of the one command that it holds.
            "variable_assignment" => match unquoted(node.child_by_field_name("value")?) {
                value if value.kind() == "command_substitution" => self.unstopped().group(value),
                _ if self.quiet(node) => None,
                _ => UNCLEAR,
            },
            // Loops, conditions and functions can skip a check or drop its result.
            _ if self.quiet(node) => None,
            _ => UNCLEAR,
        }
    }

    fn command(self, node: Node<'_>) -> Hidden {
        let words = self.words(node);
        // `bash -c 'a; b'`, also behind a command such as `timeout 60`.
        if let Some(at) = words.iter().position(|word| SHELLS.contains(&base(word))) {
            let options = &words[at + 1..];
            if let Some(flag) = options.iter().position(|word| is_short(word, 'c')) {
                let mut inner = Shell::default();
                inner.set(options[..=flag].to_vec());
                let script = options[flag + 1..]
                    .iter()
                    .find(|word| !word.starts_with('-'));
                return inner.script(script?);
            }
        }
        // Another `exit` can repeat the exit code of a command that shows text.
        if matches!(self.name(node), Some("eval" | "set"))
            || (self.name(node) == Some("exit") && !self.fails(node))
        {
            return UNCLEAR;
        }
        // `echo "$(a)"` shows the result of `a` and drops its exit code.
        let drops = self.name(node).is_some_and(|name| QUIET.contains(&name)) && !self.quiet(node);
        drops.then_some(REPLACED).flatten()
    }

    /// Whether nothing in this statement is a check.
    fn quiet(self, node: Node<'_>) -> bool {
        match node.kind() {
            "command" => {
                self.name(node).is_some_and(|name| QUIET.contains(&name))
                    && self.substitutions_are_quiet(node)
            }
            "variable_assignment"
            | "variable_assignments"
            | "declaration_command"
            | "unset_command" => self.substitutions_are_quiet(node),
            "redirected_statement" => {
                !continues(node) && node.named_child(0).is_some_and(|body| self.quiet(body))
            }
            "list"
            | "pipeline"
            | "subshell"
            | "compound_statement"
            | "do_group"
            | "command_substitution"
            | "process_substitution" => named(node).iter().all(|child| self.quiet(*child)),
            // The condition of `while` and `until` is what the loop waits for.
            "while_statement" => node
                .child_by_field_name("body")
                .is_some_and(|body| self.quiet(body)),
            _ => false,
        }
    }

    /// Whether each `$(…)` in this statement is quiet.
    fn substitutions_are_quiet(self, node: Node<'_>) -> bool {
        named(node).iter().all(|child| match child.kind() {
            "command_substitution" | "process_substitution" => self.quiet(*child),
            _ => self.substitutions_are_quiet(*child),
        })
    }

    /// `set -e` ignores failures on the left of `&&` or `||` and after `!`.
    fn unstopped(self) -> Self {
        Self {
            stops: false,
            ..self
        }
    }

    /// Whether the script ends here when this statement fails.
    fn stops_at(self, node: Node<'_>) -> bool {
        match node.kind() {
            "list" => {
                children(node).iter().any(|child| child.kind() == "||")
                    && node.named_child(1).is_some_and(|right| self.exits(right))
            }
            // `a && b > log` holds the list.
            "redirected_statement" => node.named_child(0).is_some_and(|body| self.stops_at(body)),
            "command" | "pipeline" | "subshell" | "test_command" => self.stops,
            _ => false,
        }
    }

    /// Whether this is `exit` with a number other than 0.
    fn fails(self, node: Node<'_>) -> bool {
        let code = self.words(node).get(1).and_then(|code| code.parse().ok());
        self.name(node) == Some("exit") && code.is_some_and(|code: u8| code != 0)
    }

    /// Whether this ends the script with a failure after another one failed.
    fn exits(self, node: Node<'_>) -> bool {
        match node.kind() {
            "command" => {
                let repeats = matches!(self.words(node)[..], ["exit"] | ["exit", "$?"]);
                repeats || self.fails(node)
            }
            "compound_statement" => named(node).last().is_some_and(|last| self.fails(*last)),
            _ => false,
        }
    }

    /// Whether this only shows text, some of it from the pipe that it reads.
    fn shows(self, node: Node<'_>) -> bool {
        let words = self.words(node);
        let has = |flag: char, long: &[&str]| {
            words
                .iter()
                .any(|word| is_short(word, flag) || long.contains(word))
        };
        match (node.kind(), self.name(node)) {
            ("redirected_statement", _) => node.named_child(0).is_some_and(|body| self.shows(body)),
            ("pipeline", _) => stages(node).iter().all(|stage| self.shows(*stage)),
            (_, Some(name)) if FILTERS.contains(&name) => !has('q', &["--quiet", "--silent"]),
            (_, Some("jq")) => !has('e', &["--exit-status"]),
            _ => self.quiet(node),
        }
    }

    fn name(self, node: Node<'_>) -> Option<&'a str> {
        (node.kind() == "command")
            .then(|| node.child_by_field_name("name"))
            .flatten()
            .map(|name| base(self.source[name.byte_range()].trim_matches(['"', '\''])))
    }

    /// The command name and its arguments, without their quotes.
    fn words(self, node: Node<'_>) -> Vec<&'a str> {
        named(node)
            .into_iter()
            .filter(|word| word.kind() != "variable_assignment")
            .map(|word| self.source[word.byte_range()].trim_matches(['"', '\'']))
            .collect()
    }
}

fn base(name: &str) -> &str {
    name.rsplit('/').next().unwrap_or(name)
}

fn is_short(option: &str, flag: char) -> bool {
    option.starts_with('-') && !option.starts_with("--") && option.contains(flag)
}
