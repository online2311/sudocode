//! Calls that only look at files, so that a name in them runs nothing.
use super::{alone::parse, named, unquote_script, Shell, FILTERS, QUIET, SEARCHES};
use std::borrow::Cow;
use tree_sitter::Node;

const GIT_READS: &[&str] = &[
    "blame",
    "check-ignore",
    "diff",
    "grep",
    "log",
    "ls-files",
    "rev-parse",
    "show",
    "status",
];
const READERS: &[&str] = &["file", "jq", "sha256sum", "shasum", "stat", "tree"];

/// Python code with one of these can run another program or file, or import from another
/// directory.
const PYTHON_STARTS: &[&str] = &[
    "__import__",
    "$(",
    "`",
    "call_command",
    "chdir",
    "eval(",
    "exec",
    "import_module",
    "popen",
    "runpy",
    "spawn",
    "subprocess",
    "sys.path",
    "system",
];

/// Whether every command in this call only shows text, looks at files, asks for a tool or
/// is Python code in the call itself that runs no tests. Then `test_store.py` in it is only
/// the name of a file. What this does not know counts as no.
#[must_use]
pub fn only_looks(command: &str) -> bool {
    let shell = Shell {
        source: command,
        ..Shell::default()
    };
    parse(command).is_some_and(|tree| shell.looks(tree.root_node()))
}

/// The words of a call that is one command of an installed program. A script of the project
/// could run several.
#[must_use]
pub fn tool_call(command: &str) -> Option<Vec<&str>> {
    let tree = parse(command)?;
    let shell = Shell {
        source: command,
        ..Shell::default()
    };
    let [mut node] = named(tree.root_node())[..] else {
        return None;
    };
    while node.kind() == "redirected_statement" {
        node = node.named_child(0)?;
    }
    let words = shell.words(node)?;
    (is_installed(words.first()?) && !shell.invokes_shell(node)).then_some(words)
}

/// Whether this starts a program from `PATH` or an environment, as in `.venv/bin/pytest`.
fn is_installed(program: &str) -> bool {
    !program.contains('/') || program.contains("/bin/")
}

impl<'a> Shell<'a> {
    fn looks(self, node: Node<'_>) -> bool {
        (node.kind() != "command" || self.command_looks(node))
            && named(node).into_iter().all(|child| self.looks(child))
    }

    fn command_looks(self, node: Node<'_>) -> bool {
        let (words, nodes) = self.unwrapped(node).unwrap_or_default();
        match self.name(node) {
            Some("awk" | "trap") | None => false,
            _ if !self.invokes_shell(node) && asks_version(&words) => true,
            // Its name stays only in `command -v`.
            Some("command" | "pip" | "pip3") => true,
            Some("find") => !words
                .iter()
                .any(|word| word.starts_with("-exec") || word.starts_with("-ok")),
            Some("git") => {
                let mut options = words.windows(2).filter(|pair| pair[0] != "-C");
                options
                    .find(|pair| !pair[1].starts_with('-'))
                    .is_some_and(|pair| GIT_READS.contains(&pair[1]))
            }
            Some(name) if name.starts_with("python") => {
                let flags = words[1..].iter().take_while(|word| is_flag(word)).count();
                let code = match words[1 + flags..] {
                    ["-m", "pip", ..] => return true,
                    ["-c", _, ..] => unquote_script(self.source, nodes[2 + flags]),
                    [] | ["-", ..] => self.heredoc(node),
                    _ => None,
                };
                code.is_some_and(|code| !self.imports_from_tests() && !names_tests(&code))
            }
            // `./test` is a script.
            Some(name) => {
                let mut known = [QUIET, FILTERS, SEARCHES, READERS].into_iter();
                words[0] == name && known.any(|known| known.contains(&name))
            }
        }
    }

    /// The input of this command that the call itself holds. In `a && b <<EOF`, the heredoc
    /// belongs to the list.
    fn heredoc(self, node: Node<'_>) -> Option<Cow<'a, str>> {
        let mut node = node;
        loop {
            node = node.parent()?;
            if !matches!(node.kind(), "list" | "redirected_statement") {
                return None;
            }
            for part in named(node) {
                let text = named(part);
                match part.kind() {
                    "heredoc_redirect" => {
                        let body = text.iter().find(|text| text.kind() == "heredoc_body")?;
                        return Some(self.source[body.byte_range()].into());
                    }
                    "herestring_redirect" => return unquote_script(self.source, *text.last()?),
                    _ => {}
                }
            }
        }
    }

    /// Whether Python finds modules in a directory such as `tests`, so that every import
    /// can run tests.
    fn imports_from_tests(self) -> bool {
        ["cd ", "PYTHONPATH="].iter().any(|start| {
            let mut places = self.source.split(start).skip(1);
            places.any(|rest| {
                let place = rest.split([';', '&', '\n']).next().unwrap_or_default();
                place.to_ascii_lowercase().contains("test")
            })
        })
    }
}

/// Whether this Python code can run tests: a name such as `store.test` or `test_store` is
/// in it, and not only in a string. To import a test tool by itself only shows that it is
/// there.
fn names_tests(code: &str) -> bool {
    let code = code.to_ascii_lowercase();
    if PYTHON_STARTS.iter().any(|start| code.contains(start)) {
        return true;
    }
    let shows = |statement: &str| {
        matches!(
            statement.trim(),
            "import pytest" | "import unittest" | "print(pytest.__version__)"
        )
    };
    without_strings(&code).is_none_or(|code| {
        let mut statements = code.split(['\n', ';']);
        statements.any(|statement| statement.contains("test") && !shows(statement))
    })
}

/// Python code without its comments and strings, except that an f-string can hold code.
/// `None` if a string has no end.
fn without_strings(code: &str) -> Option<String> {
    let mut out = String::new();
    let mut rest = code;
    while let Some(at) = rest.find(['\'', '"', '#']) {
        let (before, found) = rest.split_at(at);
        out.push_str(before);
        if found.starts_with('#') {
            rest = found.find('\n').map_or("", |end| &found[end..]);
            continue;
        }
        let quote = &found[..1];
        let triple = quote.repeat(3);
        let quote = if found.starts_with(&triple) {
            &triple
        } else {
            quote
        };
        let text = &found[quote.len()..];
        let mut end = 0;
        while !text[end..].starts_with(quote) {
            let mut chars = text[end..].chars();
            let char = chars.next()?;
            end += char.len_utf8();
            if char == '\\' {
                end += chars.next()?.len_utf8();
            } else if char == '\n' && quote.len() == 1 {
                return None;
            }
        }
        let mut prefix = before.chars().rev().take_while(char::is_ascii_alphanumeric);
        if prefix.any(|char| char == 'f') {
            out.push_str(&text[..end]);
        }
        out.push(' ');
        rest = &text[end + quote.len()..];
    }
    Some(out + rest)
}

/// Whether this only asks an installed tool for its version. A script could ignore that.
fn asks_version(words: &[&str]) -> bool {
    let [tool, args @ .., "--version"] = words else {
        return false;
    };
    let is_plain = |arg: &&str| {
        !matches!(*arg, "--" | "test") && arg.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    };
    is_installed(tool) && args.iter().all(is_plain)
}

/// An option without a value, such as `-I`. `-m` runs a module.
fn is_flag(word: &str) -> bool {
    matches!(word, "-B" | "-E" | "-I" | "-S" | "-s" | "-u")
}
