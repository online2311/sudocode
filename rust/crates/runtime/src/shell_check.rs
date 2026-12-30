//! What the exit code of a shell call says about the check in it. Models often
//! wrap a check, and some wrappers report success when the check failed.
use std::path::Path;

use tree_sitter::{Node, Parser};

mod alone;
mod reads;
pub use alone::{check_alone, expects_failure, joined_checks};
pub use reads::{only_looks, tool_call};

/// Commands that show text or prepare a check. Nobody claims that they passed.
const QUIET: &[&str] = &[
    ":", "awk", "cat", "cd", "column", "cut", "date", "echo", "export", "head", "kill", "less",
    "ls", "mkdir", "mktemp", "pkill", "more", "nl", "printf", "pwd", "rm", "sed", "sleep", "sort",
    "tail", "tee", "touch", "tr", "trap", "true", "uniq", "wait", "wc",
];

/// These match text, such as the word `FAILED`, unless they are told not to show it.
const FILTERS: &[&str] = &["egrep", "fgrep", "grep", "rg"];

const SHELLS: &[&str] = &["bash", "dash", "sh", "zsh"];
const POWERSHELLS: &[&str] = &["powershell", "powershell.exe", "pwsh", "pwsh.exe"];
const EXEC_WRAPPERS: &[&str] = &[
    "doas", "nice", "nohup", "setsid", "stdbuf", "sudo", "time", "timeout", "watch", "xargs",
];
const LITERAL_PRODUCERS: &[&str] = &[":", "date", "echo", "printf", "pwd", "true"];

/// Their failure means that something is absent or different, so `!` can check that.
const SEARCHES: &[&str] = &["[", "cmp", "diff", "pgrep", "test", "type", "which"];

type Hidden = Option<&'static str>;
const REPLACED: Hidden = Some("a later command replaces its exit code, so join them with `&&`");
const UNCLEAR: Hidden = Some("its exit code is unclear");
const TRAPPED: Hidden = Some("its `trap` can replace the exit code");
const NEGATED: Hidden = Some("`!` makes a failed command succeed");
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

fn is_stdin_redirect(part: Node<'_>) -> bool {
    match part.kind() {
        "heredoc_redirect" | "herestring_redirect" => true,
        "file_redirect" => children(part)
            .iter()
            .any(|child| !child.is_named() && child.kind().starts_with('<')),
        _ => false,
    }
}

fn is_powershell(name: &str) -> bool {
    POWERSHELLS.iter().any(|ps| name.eq_ignore_ascii_case(ps))
}

fn is_stdin_path(path: &str) -> bool {
    matches!(path, "-" | "/dev/stdin" | "/dev/fd/0" | "/proc/self/fd/0")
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
            if self.is_plain_set(**node) && !self.grouped && self.substitutions_are_quiet(**node) {
                self.set(&self.raw_words(**node));
            } else if self.traps_exit(**node) {
                return TRAPPED;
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

    fn set(&mut self, options: &[&str]) {
        let options = options.strip_prefix(&["set"]).unwrap_or(options);
        let end = options
            .iter()
            .position(|option| matches!(*option, "--" | "-"))
            .unwrap_or(options.len());
        let options = &options[..end];
        // `set +e` turns an option off again.
        if options.iter().any(|option| option.starts_with('+')) {
            (self.stops, self.pipefail) = (false, false);
            return;
        }
        let mut iter = options.iter().copied();
        while let Some(option) = iter.next() {
            if !option.starts_with('-') {
                break;
            }
            if is_short(option, 'e') {
                self.stops = true;
            }
            if is_short(option, 'o') {
                if let Some(name) = iter.next() {
                    self.pipefail |= name == "pipefail";
                    self.stops |= name == "errexit";
                }
            }
        }
    }

    /// Why this statement can succeed although a command in it failed.
    fn judge(self, node: Node<'_>) -> Hidden {
        match node.kind() {
            "command" => self.command(node),
            "test_command" => {
                if self.substitutions_are_quiet(node) {
                    None
                } else {
                    REPLACED
                }
            }
            "negated_command" => {
                let inner = node.named_child(0)?;
                if !self.searches(inner) {
                    return NEGATED;
                }
                self.unstopped().judge(inner)
            }
            "subshell" | "compound_statement" => self.group(node),
            "redirected_statement" => {
                let body = node.named_child(0)?;
                let script = self.invokes_shell(body)
                    && named(node).into_iter().skip(1).any(is_stdin_redirect);
                if script || continues(node) {
                    return UNCLEAR;
                }
                if !named(node)
                    .iter()
                    .skip(1)
                    .all(|part| self.substitutions_are_quiet(*part))
                {
                    return REPLACED;
                }
                self.judge(body)
            }
            "list" => self.list(node),
            "pipeline" => self.pipeline(node),
            // It passes on the exit code of the one command that it holds.
            "variable_assignment" => match unquoted(node.child_by_field_name("value")?) {
                value if value.kind() == "command_substitution" => self.unstopped().group(value),
                _ if self.quiet(node) => None,
                _ => UNCLEAR,
            },
            "while_statement" => UNCLEAR,
            // Loops, conditions and functions can skip a check or drop its result.
            _ if self.quiet(node) => None,
            _ => UNCLEAR,
        }
    }

    fn invokes_shell(self, node: Node<'_>) -> bool {
        if node.kind() != "command" {
            return false;
        }
        let Some((words, _)) = self.unwrapped(node) else {
            return true;
        };
        let Some(&first) = words.first() else {
            return false;
        };
        let head = base(first);
        if SHELLS.contains(&head) || is_powershell(head) {
            return true;
        }
        !(QUIET.contains(&head) || FILTERS.contains(&head) || SEARCHES.contains(&head))
            && words[1..]
                .iter()
                .any(|w| SHELLS.contains(&base(w)) || is_powershell(base(w)))
    }

    fn list(self, node: Node<'_>) -> Hidden {
        let (left, right) = (node.named_child(0)?, node.named_child(1)?);
        let either = children(node).iter().any(|child| child.kind() == "||");
        if either {
            let left = self.unstopped().judge(left);
            if self.exits(right) {
                return left;
            }
            if self.shows(right) {
                return Some("the command after `||` succeeds when it fails");
            }
            return left.or_else(|| self.judge(right));
        }
        let mut chain = Vec::new();
        and_stages(node, &mut chain);
        let (last, earlier) = chain.split_last()?;
        let (shell, reason) = self.apply_and_prefix(earlier);
        reason.or_else(|| shell.judge(*last))
    }

    fn apply_and_prefix(mut self, earlier: &[Node<'_>]) -> (Self, Hidden) {
        for stage in earlier {
            if self.is_plain_set(*stage) && !self.grouped && self.substitutions_are_quiet(*stage) {
                self.set(&self.raw_words(*stage));
            } else if let Some(reason) = self.unstopped().judge(*stage) {
                return (self, Some(reason));
            }
        }
        (self, None)
    }

    fn pipeline(self, node: Node<'_>) -> Hidden {
        let all_stages = stages(node);
        if let Some((first, rest)) = all_stages.split_first() {
            if first.kind() == "redirected_statement" {
                if let Some(list) = first.named_child(0).filter(|n| n.kind() == "list") {
                    return self.redirected_list_pipeline(*first, list, rest);
                }
            }
        }
        self.judge_pipeline(&all_stages)
    }

    fn redirected_list_pipeline(
        self,
        first: Node<'_>,
        list: Node<'_>,
        rest: &[Node<'_>],
    ) -> Hidden {
        if continues(first) {
            return UNCLEAR;
        }
        let redirects: Vec<_> = named(first).into_iter().skip(1).collect();
        if !redirects
            .iter()
            .all(|part| self.substitutions_are_quiet(*part))
        {
            return REPLACED;
        }
        let has_stdin = redirects.iter().copied().any(is_stdin_redirect);
        if children(list).iter().any(|child| child.kind() == "||") {
            let (left, right) = (list.named_child(0)?, list.named_child(1)?);
            if self.invokes_shell(right) && has_stdin {
                return UNCLEAR;
            }
            let mut pipe_stages = Vec::with_capacity(1 + rest.len());
            pipe_stages.push(right);
            pipe_stages.extend_from_slice(rest);
            let left = self.unstopped().judge(left);
            if self.shows_stages(&pipe_stages) {
                return Some("the command after `||` succeeds when it fails");
            }
            return left.or_else(|| self.judge_pipeline(&pipe_stages));
        }
        let mut chain = Vec::new();
        and_stages(list, &mut chain);
        let (pipe_head, and_earlier) = chain.split_last()?;
        let (shell, reason) = self.apply_and_prefix(and_earlier);
        if let Some(reason) = reason {
            return Some(reason);
        }
        if shell.invokes_shell(*pipe_head) && has_stdin {
            return UNCLEAR;
        }
        let mut pipe_stages = Vec::with_capacity(1 + rest.len());
        pipe_stages.push(*pipe_head);
        pipe_stages.extend_from_slice(rest);
        shell.judge_pipeline(&pipe_stages)
    }

    fn judge_pipeline(self, stages: &[Node<'_>]) -> Hidden {
        let (last, earlier) = stages.split_last()?;
        if self.pipefail {
            return stages.iter().find_map(|stage| self.judge(*stage));
        }
        if earlier.iter().all(|stage| self.quiet(*stage)) {
            return self.judge(*last);
        }
        if self.is_pipe_check(*last)
            && earlier[..earlier.len().saturating_sub(1)]
                .iter()
                .all(|stage| self.quiet(*stage))
        {
            return stages.iter().find_map(|stage| self.judge(*stage));
        }
        PIPED
    }

    fn command(self, node: Node<'_>) -> Hidden {
        // `echo "$(a)"` or `basename "$(a)"` uses the output of `a` and drops its exit code.
        if !self.substitutions_are_quiet(node) {
            return REPLACED;
        }
        let Some((words, word_nodes)) = self.unwrapped(node) else {
            return UNCLEAR;
        };
        let &first = words.first()?;
        let name = base(first);
        if is_powershell(name) {
            return UNCLEAR;
        }
        if self.invokes_shell(node) && named(node).into_iter().any(is_stdin_redirect) {
            return UNCLEAR;
        }
        if self.traps_exit(node) {
            return TRAPPED;
        }
        if SHELLS.contains(&name) {
            return self
                .shell_c(&words[1..], &word_nodes[1..], true)
                .unwrap_or(None);
        }
        // `bash -c 'a; b'`, also behind a command such as `timeout 60` or `sudo`.
        // The arguments of `echo` and `grep` are text.
        let text = |name| QUIET.contains(&name) || FILTERS.contains(&name);
        if !text(name) {
            if words[1..].iter().any(|w| is_powershell(base(w))) {
                return UNCLEAR;
            }
            let direct = EXEC_WRAPPERS.contains(&name);
            let script = (1..words.len())
                .filter(|at| SHELLS.contains(&base(words[*at])))
                .find_map(|at| self.shell_c(&words[at + 1..], &word_nodes[at + 1..], direct));
            if let Some(result) = script {
                return result;
            }
        }
        // Another `exit` can repeat the exit code of a command that shows text.
        if matches!(name, "." | "eval" | "set" | "shopt" | "source")
            || (name == "exit" && !self.fails(node))
        {
            return UNCLEAR;
        }
        None
    }

    fn shell_c(
        self,
        args: &[&'a str],
        arg_nodes: &[Node<'_>],
        direct_shell: bool,
    ) -> Option<Hidden> {
        let mut set_opts = Vec::new();
        let mut has_c = false;
        let mut has_s = false;
        let mut operand_idx = None;
        let mut i = 0;
        while i < args.len() {
            let arg = args[i];
            if has_c && (arg == "-" || (!arg.starts_with('-') && !arg.starts_with('+'))) {
                operand_idx = Some(i);
                break;
            }
            let Some(arg) = plain_word(self.source, arg_nodes[i]) else {
                return Some(UNCLEAR);
            };
            if arg == "--" {
                if i + 1 < args.len() {
                    operand_idx = Some(i + 1);
                }
                break;
            }
            if arg == "-" || (!arg.starts_with('-') && !arg.starts_with('+')) {
                operand_idx = Some(i);
                break;
            }
            if is_short(arg, 'c') {
                has_c = true;
            }
            if is_short(arg, 's') {
                has_s = true;
            }
            let takes_opt = is_short(arg, 'o') || is_plus(arg, 'o');
            let takes_shopt = is_short(arg, 'O')
                || is_plus(arg, 'O')
                || matches!(arg, "--rcfile" | "--init-file");
            let plus_set = arg.starts_with('+') && arg != "+O";
            if takes_opt || takes_shopt {
                let next_idx = i + 1 + usize::from(takes_opt && takes_shopt);
                for slot in (i + 1)..=next_idx {
                    if arg_nodes
                        .get(slot)
                        .and_then(|node| plain_word(self.source, *node))
                        .is_none()
                    {
                        return Some(UNCLEAR);
                    }
                }
            }
            if plus_set || is_short(arg, 'e') || takes_opt {
                set_opts.push(arg);
                if takes_opt {
                    if let Some(&name) = args.get(i + 1) {
                        set_opts.push(name);
                    }
                }
            }
            i += 1 + usize::from(takes_opt) + usize::from(takes_shopt);
        }
        if !has_c {
            if has_s {
                return Some(UNCLEAR);
            }
            let stdin_operand = operand_idx
                .and_then(|idx| plain_word(self.source, arg_nodes[idx]))
                .is_some_and(is_stdin_path);
            if stdin_operand {
                return Some(UNCLEAR);
            }
            if direct_shell {
                let Some(idx) = operand_idx else {
                    return Some(UNCLEAR);
                };
                if plain_word(self.source, arg_nodes[idx]).is_none() {
                    return Some(UNCLEAR);
                }
            }
            return None;
        }
        let Some(idx) = operand_idx else {
            return Some(UNCLEAR);
        };
        let Some(script) = unquote_script(self.source, arg_nodes[idx]) else {
            return Some(UNCLEAR);
        };
        let mut inner = Shell::default();
        inner.set(&set_opts);
        Some(inner.script(&script))
    }

    /// Whether nothing in this statement is a check.
    fn quiet(self, node: Node<'_>) -> bool {
        match node.kind() {
            "command" => {
                let has_cmd = !command_word_nodes(node).is_empty();
                (!has_cmd || self.name(node).is_some_and(|name| QUIET.contains(&name)))
                    && !self.traps_exit(node)
                    && self.substitutions_are_quiet(node)
            }
            "variable_assignment"
            | "variable_assignments"
            | "declaration_command"
            | "unset_command" => self.substitutions_are_quiet(node),
            "redirected_statement" => {
                !continues(node)
                    && self.substitutions_are_quiet(node)
                    && node.named_child(0).is_some_and(|body| self.quiet(body))
            }
            "list"
            | "pipeline"
            | "subshell"
            | "compound_statement"
            | "do_group"
            | "command_substitution"
            | "process_substitution" => named(node).iter().all(|child| self.quiet(*child)),
            // `until` waits for its condition to succeed; `while` exits 0 only when
            // its condition fails, so only a quiet or negated test condition is quiet.
            "while_statement" => {
                let kind = children(node).first().map(Node::kind);
                let parts = named(node);
                let [condition, body] = parts.as_slice() else {
                    return false;
                };
                body.kind() == "do_group"
                    && self.quiet(*body)
                    && self.substitutions_are_quiet(node)
                    && match kind {
                        Some("until") => self.judge(*condition).is_none(),
                        Some("while") => {
                            self.quiet(*condition)
                                || (condition.kind() == "negated_command"
                                    && condition.named_child(0).is_some_and(|inner| {
                                        inner.kind() == "test_command" || self.quiet(inner)
                                    }))
                        }
                        _ => false,
                    }
            }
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

    /// Whether this is a `trap` whose action can end the script with success.
    fn traps_exit(self, node: Node<'_>) -> bool {
        if node.kind() == "redirected_statement" {
            return node
                .named_child(0)
                .is_some_and(|body| self.traps_exit(body));
        }
        let Some((words, word_nodes)) = self.unwrapped(node) else {
            return false;
        };
        if words.first().copied().map(base) != Some("trap") {
            return false;
        }
        let mut idx = 1;
        while idx < words.len() {
            let Some(arg) = plain_word(self.source, word_nodes[idx]) else {
                return true;
            };
            if arg == "--" {
                idx += 1;
                break;
            }
            if arg.starts_with('-') && arg.len() > 1 {
                if is_short(arg, 'p') || is_short(arg, 'l') {
                    return false;
                }
                idx += 1;
                continue;
            }
            break;
        }
        let Some(&action_node) = word_nodes.get(idx) else {
            return false;
        };
        let Some(action) = unquote_script(self.source, action_node) else {
            return true;
        };
        let trimmed = action.trim();
        if trimmed.is_empty() || trimmed == "-" {
            return false;
        }
        trap_action_can_mask_exit(&action)
    }

    /// Whether this is a test or a search, whose failure is a result by itself.
    fn searches(self, node: Node<'_>) -> bool {
        match node.kind() {
            "test_command" => true,
            "redirected_statement" => node.named_child(0).is_some_and(|body| self.searches(body)),
            "pipeline" => stages(node).split_last().is_some_and(|(last, earlier)| {
                self.searches(*last) && earlier.iter().all(|stage| self.quiet(*stage))
            }),
            _ => match self.words(node).as_deref() {
                Some(["git", "diff" | "grep", ..] | ["kill", "-0", ..]) => true,
                Some(["command", opt, ..]) if is_short(opt, 'v') || is_short(opt, 'V') => true,
                Some([name, ..]) => SEARCHES.contains(&base(name)) || FILTERS.contains(&base(name)),
                _ => false,
            },
        }
    }

    /// Whether this is `exit` with a number other than 0.
    fn fails(self, node: Node<'_>) -> bool {
        let Some(words) = self.words(node) else {
            return false;
        };
        let code = words.get(1).and_then(|code| code.parse().ok());
        words.first().copied().map(base) == Some("exit") && code.is_some_and(|code: u8| code != 0)
    }

    /// Whether this ends the script with a failure after another one failed.
    fn exits(self, node: Node<'_>) -> bool {
        match node.kind() {
            "command" => {
                let repeats =
                    matches!(self.words(node).as_deref(), Some(["exit"] | ["exit", "$?"]));
                repeats || self.fails(node)
            }
            "compound_statement" => {
                !children(node).iter().any(|child| child.kind() == "&")
                    && named(node).split_last().is_some_and(|(last, earlier)| {
                        self.fails(*last) && earlier.iter().all(|stmt| self.quiet(*stmt))
                    })
            }
            _ => false,
        }
    }

    /// Whether this stage at the end of a pipe checks the piped output with its
    /// exit code (`grep -q` or `jq -e`).
    fn is_pipe_check(self, node: Node<'_>) -> bool {
        if node.kind() == "redirected_statement" {
            return node
                .named_child(0)
                .is_some_and(|body| self.is_pipe_check(body));
        }
        if node.kind() != "command" {
            return false;
        }
        let Some(words) = self.words(node) else {
            return false;
        };
        let has = |flag: char, long: &[&str]| {
            words
                .iter()
                .skip(1)
                .take_while(|word| **word != "--")
                .any(|word| is_short(word, flag) || long.contains(word))
        };
        match self.name(node) {
            Some(name) if FILTERS.contains(&name) => has('q', &["--quiet", "--silent"]),
            Some("jq") => has('e', &["--exit-status"]),
            _ => false,
        }
    }

    /// Whether this only shows text, some of it from the pipe that it reads.
    fn shows(self, node: Node<'_>) -> bool {
        let words = self.words(node).unwrap_or_default();
        let has = |flag: char, long: &[&str]| {
            words
                .iter()
                .any(|word| is_short(word, flag) || long.contains(word))
        };
        match (node.kind(), self.name(node)) {
            ("redirected_statement", _) => node.named_child(0).is_some_and(|body| self.shows(body)),
            ("pipeline", _) => self.shows_stages(&stages(node)),
            (_, Some(name)) if FILTERS.contains(&name) => !has('q', &["--quiet", "--silent"]),
            (_, Some("jq")) => !has('e', &["--exit-status"]),
            _ => self.quiet(node),
        }
    }

    fn shows_stages(self, stages: &[Node<'_>]) -> bool {
        stages.iter().all(|stage| self.shows(*stage))
            || stages.split_last().is_some_and(|(last, earlier)| {
                !earlier.is_empty()
                    && self.is_pipe_check(*last)
                    && earlier.iter().all(|stage| self.is_literal_producer(*stage))
            })
    }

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

    /// Whether `node` is an unwrapped, plain `set` builtin call.
    fn is_plain_set(self, node: Node<'_>) -> bool {
        if node.kind() != "command" {
            return false;
        }
        let word_nodes = command_word_nodes(node);
        word_nodes
            .first()
            .and_then(|first| plain_word(self.source, *first))
            == Some("set")
            && word_nodes[1..]
                .iter()
                .all(|word| plain_word(self.source, *word).is_some())
    }

    fn raw_words(self, node: Node<'_>) -> Vec<&'a str> {
        command_word_nodes(node)
            .into_iter()
            .map(|word| unquote(&self.source[word.byte_range()]))
            .collect()
    }

    fn name(self, node: Node<'_>) -> Option<&'a str> {
        let (words, _) = self.unwrapped(node)?;
        words.first().copied().map(base)
    }

    /// The unwrapped command name and its arguments, or `None` when obfuscated.
    fn words(self, node: Node<'_>) -> Option<Vec<&'a str>> {
        self.unwrapped(node).map(|(words, _)| words)
    }

    /// Strip `command`, `builtin` and `env` execution wrappers, rejecting
    /// partially quoted or backslash-escaped command names (`\eval`, `e"val"`).
    fn unwrapped<'b>(self, node: Node<'b>) -> Option<(Vec<&'a str>, Vec<Node<'b>>)> {
        if node.kind() != "command" {
            return None;
        }
        let word_nodes = command_word_nodes(node);
        if word_nodes.is_empty() {
            return Some((Vec::new(), Vec::new()));
        }
        let mut start = 0;
        loop {
            let head = plain_word(self.source, *word_nodes.get(start)?)?;
            match base(head) {
                "command" => {
                    let mut i = start + 1;
                    let mut lookup = false;
                    while i < word_nodes.len() {
                        let arg = plain_word(self.source, word_nodes[i])?;
                        if arg == "--" {
                            i += 1;
                            break;
                        }
                        if arg == "-" || !arg.starts_with('-') {
                            break;
                        }
                        if is_short(arg, 'v') || is_short(arg, 'V') {
                            lookup = true;
                        } else if arg.chars().skip(1).any(|ch| ch != 'p') {
                            return None;
                        }
                        i += 1;
                    }
                    if lookup {
                        break;
                    }
                    if i >= word_nodes.len() {
                        return None;
                    }
                    start = i;
                }
                "builtin" => {
                    let mut i = start + 1;
                    if i < word_nodes.len() && plain_word(self.source, word_nodes[i])? == "--" {
                        i += 1;
                    }
                    let next = plain_word(self.source, *word_nodes.get(i)?)?;
                    if next.starts_with('-') {
                        return None;
                    }
                    start = i;
                }
                "env" => start = self.unwrap_env(&word_nodes, start)?,
                _ => break,
            }
        }
        let head = plain_word(self.source, word_nodes[start])?;
        let mut words = Vec::with_capacity(word_nodes.len() - start);
        words.push(head);
        for word in &word_nodes[start + 1..] {
            words.push(unquote(&self.source[word.byte_range()]));
        }
        Some((words, word_nodes[start..].to_vec()))
    }

    fn unwrap_env(self, word_nodes: &[Node<'_>], start: usize) -> Option<usize> {
        let mut i = start + 1;
        let mut end_opts = false;
        while i < word_nodes.len() {
            let raw = &self.source[word_nodes[i].byte_range()];
            if !end_opts {
                if let Some(arg) = plain_word(self.source, word_nodes[i]) {
                    if arg == "--" {
                        end_opts = true;
                        i += 1;
                        continue;
                    }
                    if matches!(arg, "-" | "-i" | "--ignore-environment" | "-0" | "--null") {
                        i += 1;
                        continue;
                    }
                    if matches!(arg, "-u" | "--unset" | "-C" | "--chdir") {
                        plain_word(self.source, *word_nodes.get(i + 1)?)?;
                        i += 2;
                        continue;
                    }
                    if (arg.starts_with("-u") && arg.len() > 2)
                        || arg.starts_with("--unset=")
                        || (arg.starts_with("-C") && arg.len() > 2)
                        || arg.starts_with("--chdir=")
                    {
                        i += 1;
                        continue;
                    }
                    if arg.starts_with('-') {
                        return None;
                    }
                } else if raw.starts_with('-') {
                    return None;
                }
            }
            if is_env_assignment(raw) {
                i += 1;
                continue;
            }
            break;
        }
        (i < word_nodes.len()).then_some(i)
    }
}

fn command_word_nodes(node: Node<'_>) -> Vec<Node<'_>> {
    named(node)
        .into_iter()
        .filter(|word| word.kind() != "variable_assignment" && !word.kind().ends_with("_redirect"))
        .collect()
}

fn plain_word<'a>(source: &'a str, node: Node<'_>) -> Option<&'a str> {
    let node = if node.kind() == "command_name" {
        node.named_child(0)?
    } else {
        node
    };
    let raw = &source[node.byte_range()];
    match node.kind() {
        "word" | "number" => (!raw.contains(['\\', '\'', '"'])).then_some(raw),
        "raw_string" => (raw.len() >= 2 && raw.starts_with('\'') && raw.ends_with('\''))
            .then(|| &raw[1..raw.len() - 1]),
        "string" => (raw.len() >= 2
            && raw.starts_with('"')
            && raw.ends_with('"')
            && !raw.contains('\\')
            && named(node).is_empty())
        .then(|| &raw[1..raw.len() - 1]),
        _ => None,
    }
}

fn is_env_assignment(raw: &str) -> bool {
    let Some((name, _)) = raw.split_once('=') else {
        return false;
    };
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|ch| ch.is_ascii_alphabetic() || ch == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn unquote(raw: &str) -> &str {
    if raw.len() >= 2
        && ((raw.starts_with('\'') && raw.ends_with('\''))
            || (raw.starts_with('"') && raw.ends_with('"')))
    {
        &raw[1..raw.len() - 1]
    } else {
        raw
    }
}

fn unquote_script<'a>(source: &'a str, node: Node<'_>) -> Option<std::borrow::Cow<'a, str>> {
    if !matches!(node.kind(), "raw_string" | "string" | "word" | "number")
        || named(node)
            .iter()
            .any(|child| matches!(child.kind(), "simple_expansion" | "expansion"))
    {
        return None;
    }
    let raw = &source[node.byte_range()];
    if raw.len() >= 2 && raw.starts_with('\'') && raw.ends_with('\'') {
        return Some(std::borrow::Cow::Borrowed(&raw[1..raw.len() - 1]));
    }
    if raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"') {
        let inner = &raw[1..raw.len() - 1];
        if !inner.contains('\\') {
            return Some(std::borrow::Cow::Borrowed(inner));
        }
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some(escaped @ ('"' | '\\' | '$' | '`')) => out.push(escaped),
                    Some('\n') => {}
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => out.push('\\'),
                }
            } else {
                out.push(ch);
            }
        }
        return Some(std::borrow::Cow::Owned(out));
    }
    Some(std::borrow::Cow::Borrowed(raw))
}

fn base(name: &str) -> &str {
    name.rsplit('/').next().unwrap_or(name)
}

fn is_short(option: &str, flag: char) -> bool {
    option.starts_with('-') && !option.starts_with("--") && option.contains(flag)
}

fn is_plus(option: &str, flag: char) -> bool {
    option.starts_with('+') && option.contains(flag)
}

fn trap_action_can_mask_exit(action: &str) -> bool {
    let mut parser = Parser::new();
    let tree = parser
        .set_language(&tree_sitter_bash::LANGUAGE.into())
        .ok()
        .and_then(|()| parser.parse(action, None))
        .filter(|tree| !tree.root_node().has_error());
    let Some(tree) = tree else {
        return true;
    };
    let shell = Shell {
        source: action,
        ..Shell::default()
    };
    node_can_mask_trap_exit(shell, tree.root_node())
}

fn node_can_mask_trap_exit(shell: Shell<'_>, node: Node<'_>) -> bool {
    if node.kind() == "command" {
        let Some((words, _)) = shell.unwrapped(node) else {
            return true;
        };
        if let Some(&first) = words.first() {
            let name = base(first);
            if (name == "exit" && !shell.fails(node))
                || matches!(
                    name,
                    "." | "eval" | "exec" | "return" | "set" | "shopt" | "source" | "trap"
                )
                || SHELLS.contains(&name)
                || is_powershell(name)
            {
                return true;
            }
        }
    }
    named(node)
        .into_iter()
        .any(|child| node_can_mask_trap_exit(shell, child))
}
