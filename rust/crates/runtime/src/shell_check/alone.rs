//! The check in a Bash call without what only shows its result, and commands that
//! pass because another one failed.
use super::{
    base, children, command_word_nodes, continues, hidden_failure, is_stdin_redirect, named,
    unquote, Shell,
};
use tree_sitter::{Node, Parser, Tree};

const LITERAL_PRODUCERS: &[&str] = &[":", "date", "echo", "printf", "pwd", "true"];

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

fn and_stages<'a>(node: Node<'a>, out: &mut Vec<Node<'a>>) {
    if node.kind() == "list" && !children(node).iter().any(|child| child.kind() == "||") {
        if let (Some(left), Some(right)) = (node.named_child(0), node.named_child(1)) {
            and_stages(left, out);
            and_stages(right, out);
            return;
        }
    }
    out.push(node);
}

/// How to run the checks of this call so that the exit code proves them: the same
/// commands in the same order, joined with `&&`. Two calls with the same answer run the
/// same checks. `None` if the call has none or cannot be judged.
#[must_use]
pub fn check_alone(command: &str) -> Option<String> {
    let tree = parse(command)?;
    let nodes = children(tree.root_node());
    if nodes.iter().any(|node| node.kind() == "&") {
        return None;
    }
    let shell = Shell {
        source: command,
        ..Shell::default()
    };
    let checks = |node: &Node<'_>| !shell.quiet(*node) && !shell.is_plain_set(*node);
    let nodes: Vec<_> = nodes.into_iter().filter(Node::is_named).collect();
    if !nodes.iter().any(checks) {
        return None;
    }
    let mut parts = Vec::new();
    for node in nodes {
        shell.collect(node, &mut parts);
    }
    // `exit $?` or `test $? -eq 0` at the end only repeats what `&&` proves.
    if let [.., (before, _), (last, _)] = parts[..] {
        let last = match before.strip_suffix("=$?") {
            Some(saved) => last.replace(&format!("${saved}"), "$?"),
            None => last.to_owned(),
        };
        if matches!(last.as_str(), "exit $?" | "exit \"$?\"") || asserted_code(&last) == Some(0) {
            parts.pop();
        }
    }
    // What comes after the last check cannot change its result.
    while parts.last().is_some_and(|(_, quiet)| *quiet) {
        parts.pop();
    }
    let texts: Vec<_> = parts.into_iter().map(|(text, _)| text).collect();
    // After `&&`, the exit code of the command before is always 0.
    if texts.iter().any(|text| text.contains("$?")) {
        return None;
    }
    // Nothing can follow on the last line of a heredoc, and `a && b || c` also runs `c`
    // if `a` fails.
    let joins = |text: &&str| !text.contains("<<") && !text.contains("||");
    if texts.is_empty() || (texts.len() > 1 && !texts.iter().all(joins)) {
        return None;
    }
    let joined = texts.join(" && ");
    // The end of a pipe can be a check, so it stays.
    let piped = format!("set -o pipefail; {joined}");
    [joined, piped]
        .into_iter()
        .find(|command| hidden_failure(command).is_none() || expects_failure(command))
}

/// The commands of `command` if only `&&` joins them and the exit code of each proves
/// it when it runs by itself. `None` for anything else: a single command, `;`, `||`,
/// or a part that is no check, as `cd` or `export`. A part can still prepare the next
/// one in a way that this does not know, as `pushd` does, so the caller decides which
/// parts say the same when they run one after the other in shells of their own.
#[must_use]
pub fn joined_checks(command: &str) -> Option<Vec<&str>> {
    let tree = parse(command)?;
    let [list] = children(tree.root_node())[..] else {
        return None;
    };
    let mut stages = Vec::new();
    and_stages(list, &mut stages);
    let part = |stage: &Node<'_>| {
        let text = command[stage.byte_range()].trim();
        // A list that is left whole has `||`.
        let alone = stage.kind() != "list" && check_alone(text).as_deref() == Some(text);
        alone.then_some(text)
    };
    let parts = stages.iter().map(part).collect::<Option<Vec<_>>>()?;
    (parts.len() > 1).then_some(parts)
}

/// Whether this call passes only if one command in it fails: `! a`, or `a` and then
/// `test $? -eq 2` with the exact code. Only text can follow. Such a call says nothing
/// about work that fails, because `! a` also passes if `a` cannot even start. If `a`
/// were more than one command, the wrong one could fail.
#[must_use]
pub fn expects_failure(command: &str) -> bool {
    let Some(tree) = parse(command) else {
        return false;
    };
    let shell = Shell {
        source: command,
        ..Shell::default()
    };
    let nodes = children(tree.root_node());
    let Some(at) = nodes.iter().rposition(Node::is_named) else {
        return false;
    };
    let earlier = &nodes[..at];
    let mut parts = Vec::new();
    and_stages(nodes[at], &mut parts);
    let text_follows = parts[1..].iter().all(|stage| shell.quiet(*stage));
    if !text_follows || nodes[at..].iter().any(|node| node.kind() == "&") {
        return false;
    }
    // Above 125, the command could not run or was stopped.
    let code = asserted_code(&command[parts[0].byte_range()]);
    if code.is_some_and(|code| (1..=125).contains(&code)) {
        let asserted = earlier.iter().rfind(|node| node.is_named());
        return asserted.is_some_and(|node| shell.is_one_command(*node))
            && shell.block(earlier).is_none();
    }
    let negated = match parts[0].named_child(0) {
        Some(body) if parts[0].kind() == "redirected_statement" && shell.only_output(parts[0]) => {
            body
        }
        _ => parts[0],
    };
    earlier.is_empty()
        && negated.kind() == "negated_command"
        && negated
            .named_child(0)
            .is_some_and(|node| shell.is_one_command(node) && shell.judge(node).is_none())
}

/// The code in `test $? -eq 2` in one of its forms.
fn asserted_code(test: &str) -> Option<u8> {
    let within = |open: &str, close| test.strip_prefix(open)?.strip_suffix(close);
    let inner = within("[[ ", " ]]")
        .or_else(|| within("[ ", " ]"))
        .or_else(|| within("test ", ""));
    let words: Vec<_> = inner.unwrap_or_default().split_whitespace().collect();
    match words[..] {
        ["$?" | "\"$?\"", "-eq" | "=" | "==", code] => code.parse().ok(),
        _ => None,
    }
}

pub(super) fn parse(command: &str) -> Option<Tree> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_bash::LANGUAGE.into())
        .ok()?;
    let tree = parser.parse(command, None)?;
    (!tree.root_node().has_error()).then_some(tree)
}

impl<'a> Shell<'a> {
    fn is_literal_producer(self, node: Node<'_>) -> bool {
        match node.kind() {
            "command" => {
                self.name(node)
                    .is_some_and(|name| LITERAL_PRODUCERS.contains(&name))
                    && !self.traps_exit(node)
                    && self.substitutions_are_quiet(node)
            }
            "redirected_statement" => {
                !continues(node)
                    && self.substitutions_are_quiet(node)
                    && node
                        .named_child(0)
                        .is_some_and(|body| self.is_literal_producer(body))
            }
            "subshell" | "compound_statement" => named(node)
                .iter()
                .all(|child| self.is_literal_producer(*child)),
            _ => false,
        }
    }

    fn raw_words(self, node: Node<'_>) -> Vec<&'a str> {
        command_word_nodes(node)
            .into_iter()
            .map(|word| unquote(&self.source[word.byte_range()]))
            .collect()
    }

    pub(super) fn name(self, node: Node<'_>) -> Option<&'a str> {
        let (words, _) = self.unwrapped(node)?;
        words.first().copied().map(base)
    }

    /// The unwrapped command name and its arguments, or `None` when obfuscated.
    pub(super) fn words(self, node: Node<'_>) -> Option<Vec<&'a str>> {
        self.unwrapped(node).map(|(words, _)| words)
    }

    /// Add the commands of this statement in their order, each with whether it only
    /// prepares or cleans up. Those that only show text are left out, and what this
    /// does not know stays whole.
    fn collect(self, node: Node<'_>, parts: &mut Vec<(&'a str, bool)>) {
        if self.only_sets_flags(node) || self.only_reads(node) {
            return;
        }
        let quiet = self.is_plain_set(node) || self.quiet(node) && !self.can_exit(node);
        let whole = (self.source[node.byte_range()].trim(), quiet);
        match (node.kind(), node.named_child(0), node.named_child(1)) {
            ("list", Some(left), Some(right)) => {
                if children(node).iter().any(|child| child.kind() == "&&") {
                    self.collect(left, parts);
                    self.collect(right, parts);
                } else if self.only_reads(right) {
                    self.collect(left, parts);
                } else {
                    parts.push(whole);
                }
            }
            ("pipeline", ..) if !whole.1 => {
                let stages = named(node);
                let shown = stages.iter().rev();
                let shown = shown.take_while(|stage| self.only_reads(**stage)).count();
                match &stages[..stages.len() - shown] {
                    [only] => self.collect(*only, parts),
                    [first, .., last] => {
                        let text = &self.source[first.start_byte()..last.end_byte()];
                        parts.push((text, false));
                    }
                    [] => parts.push(whole),
                }
            }
            // A later command can read what goes to a file, so only the rest is dropped.
            ("redirected_statement", Some(body), _) if !whole.1 && self.only_discards(node) => {
                self.collect(body, parts);
            }
            _ => parts.push(whole),
        }
    }

    /// Whether no other command decides the exit code, as in `a && b` or `sh -c`. In a
    /// pipe the last one decides it, or with `pipefail` any of them, so the others may
    /// only print text of their own, as in `printf x | a`.
    fn is_one_command(self, node: Node<'_>) -> bool {
        match (node.kind(), node.named_child(0)) {
            ("redirected_statement", Some(body)) => self.is_one_command(body),
            ("pipeline", _) => {
                let stages = stages(node);
                let Some((last, input)) = stages.split_last() else {
                    return false;
                };
                let prints = |stage: &Node<'_>| {
                    stage.kind() == "command" && self.is_literal_producer(*stage)
                };
                self.is_one_command(*last) && input.iter().all(prints)
            }
            (kind, _) => kind == "command" && !self.invokes_shell(node),
        }
    }

    fn only_output(self, redirected: Node<'_>) -> bool {
        named(redirected).into_iter().skip(1).all(|part| {
            part.kind() == "file_redirect"
                && !is_stdin_redirect(part)
                && self.substitutions_are_quiet(part)
        })
    }

    /// Whether this writes no file and reads none, as in `2>&1` or `>/dev/null`.
    fn only_discards(self, redirected: Node<'_>) -> bool {
        named(redirected).into_iter().skip(1).all(|part| {
            let target = self.source[part.byte_range()].trim_start_matches(char::is_numeric);
            matches!(target, ">&1" | ">&2")
                || target.trim_start_matches(['&', '>']).trim() == "/dev/null"
        })
    }

    /// Whether this only sets how the script handles failures, which `&&` replaces.
    fn only_sets_flags(self, node: Node<'_>) -> bool {
        self.is_plain_set(node)
            && self.raw_words(node)[1..]
                .join(" ")
                .replace("o pipefail", "")
                .split_whitespace()
                .all(|word| {
                    let flags = word.strip_prefix(['-', '+']);
                    flags.is_some_and(|flags| flags.chars().all(|flag| "eux".contains(flag)))
                })
    }

    /// Whether this fails if a file is missing, as `ls dist/index.html` does.
    fn names_file_to_list(self, node: Node<'_>) -> bool {
        node.kind() == "command"
            && self.name(node) == Some("ls")
            && self.raw_words(node)[1..]
                .iter()
                .any(|word| !word.starts_with('-'))
    }

    /// Whether a program in this can choose its exit code, as in `awk 'END {exit !ok}'`.
    fn can_exit(self, node: Node<'_>) -> bool {
        matches!(self.name(node), Some("awk" | "sed"))
            || self.names_file_to_list(node)
            || named(node).into_iter().any(|child| self.can_exit(child))
    }

    /// Whether this only shows text and leaves the shell and all files as they are.
    fn only_reads(self, node: Node<'_>) -> bool {
        match node.kind() {
            "command" => {
                let text = &self.source[node.byte_range()];
                let words = self.words(node).unwrap_or_default();
                let shows = self.name(node).is_some_and(|name| {
                    LITERAL_PRODUCERS.contains(&name)
                        || matches!(name, "cat" | "head" | "ls" | "tail" | "wc")
                });
                // `printf -v name` and `${name:=text}` set a variable.
                shows
                    && !self.names_file_to_list(node)
                    && !words.iter().any(|word| word.starts_with("-v"))
                    && !["`", "$(", "<(", ">("].iter().any(|run| text.contains(run))
                    && !text
                        .split("${")
                        .skip(1)
                        .any(|rest| rest.split('}').next().is_some_and(|it| it.contains('=')))
            }
            "pipeline" => named(node).into_iter().all(|stage| self.only_reads(stage)),
            "redirected_statement" => {
                self.only_discards(node)
                    && node
                        .named_child(0)
                        .is_some_and(|body| self.only_reads(body))
            }
            _ => false,
        }
    }
}
