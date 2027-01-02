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
    ":", "cat", "cd", "column", "cut", "date", "echo", "head", "kill", "ls", "mkdir", "mktemp",
    "more", "nl", "pkill", "printf", "pwd", "rm", "sleep", "sort", "tail", "tee", "touch", "tr",
    "trap", "true", "uniq", "wait", "wc",
];

/// These match text, such as the word `FAILED`, unless they are told not to show it.
const FILTERS: &[&str] = &["egrep", "fgrep", "grep", "rg"];

const POSIX_SHELLS: &[&str] = &[
    "bash", "bash.exe", "dash", "dash.exe", "sh", "sh.exe", "zsh", "zsh.exe",
];
const OPAQUE_SHELLS: &[&str] = &[
    "ash",
    "ash.exe",
    "cmd",
    "cmd.exe",
    "csh",
    "csh.exe",
    "elvish",
    "elvish.exe",
    "fish",
    "fish.exe",
    "ksh",
    "ksh.exe",
    "ksh93",
    "lksh",
    "loksh",
    "mksh",
    "nu",
    "nu.exe",
    "nushell",
    "oksh",
    "pdksh",
    "powershell",
    "powershell.exe",
    "pwsh",
    "pwsh.exe",
    "rbash",
    "rbash.exe",
    "tcsh",
    "tcsh.exe",
    "wsl",
    "wsl.exe",
    "xonsh",
    "xonsh.exe",
    "yash",
];

/// Safe `set -o` / `set +o` option names in POSIX/Bash (excluding `allexport`,
/// `histexpand`, `history`, `keyword`, `noclobber`, `noexec`, and `onecmd`,
/// which are only permitted when being disabled with `+o`).
const SAFE_SET_O_OPTIONS: &[&str] = &[
    "braceexpand",
    "emacs",
    "errexit",
    "errtrace",
    "functrace",
    "hashall",
    "ignoreeof",
    "interactive-comments",
    "monitor",
    "noglob",
    "nolog",
    "notify",
    "nounset",
    "physical",
    "pipefail",
    "posix",
    "privileged",
    "verbose",
    "vi",
    "xtrace",
];

/// Safe GNU Bash `shopt` names allowed with `bash -O` / `bash +O`
/// (explicitly excludes `cdable_vars`, `expand_aliases`, `extdebug`,
/// `failglob`, `login_shell`, `nocasematch`, `nullglob`, `patsub_replacement`,
/// `restricted_shell`, and `xpg_echo`).
const SAFE_BASH_SHOPT_OPTIONS: &[&str] = &[
    "assoc_expand_once",
    "autocd",
    "cdspell",
    "checkhash",
    "checkjobs",
    "checkwinsize",
    "cmdhist",
    "compat31",
    "compat32",
    "compat40",
    "compat41",
    "compat42",
    "compat43",
    "compat44",
    "complete_fullquote",
    "direxpand",
    "dirspell",
    "dotglob",
    "execfail",
    "extglob",
    "extquote",
    "force_fignore",
    "globasciiranges",
    "globskipdots",
    "globstar",
    "gnu_errfmt",
    "histappend",
    "histreedit",
    "histverify",
    "hostcomplete",
    "huponexit",
    "inherit_errexit",
    "interactive_comments",
    "lastpipe",
    "lithist",
    "localvar_inherit",
    "localvar_unset",
    "mailwarn",
    "no_empty_cmd_completion",
    "nocaseglob",
    "noexpand_translation",
    "progcomp",
    "progcomp_alias",
    "promptvars",
    "shift_verbose",
    "sourcepath",
    "varredir_close",
];

/// Their failure means that something is absent or different, so `!` can check that.
const SEARCHES: &[&str] = &["[", "cmp", "diff", "pgrep", "test", "type", "which"];

type Hidden = Option<&'static str>;
const REPLACED: Hidden = Some("a later command replaces its exit code, so join them with `&&`");
const UNCLEAR: Hidden = Some("its exit code is unclear");
const TRAPPED: Hidden = Some("its `trap` can replace the exit code");
const NEGATED: Hidden = Some("`!` makes a failed command succeed");
const PIPED: Hidden = Some(
    "the end of the pipe replaces its exit code, so run with `set -o pipefail` or run the check by itself",
);
const NO_COMMAND: Hidden = Some("no command ran");
const BACKGROUND: Hidden = Some(
    "it runs in the background, so start a server with `run_in_background` and check it in another call",
);
const FALLBACK: Hidden = Some("the command after `||` succeeds when it fails");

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

/// Detect mid-token `\<newline>` splices that `tree-sitter-bash` treats as extras
/// (splitting e.g. `b\\\nash` or `ev\\\nal` into two plain words), folds inside
/// `_multiline_variable_name` (`BASH_\\\nENV=...`), or leaves unstripped inside
/// `"..."` / `$"..."` / unquoted heredocs (`"$\<LF>(...)"`, `"\\<LF>-n"`).
fn has_mid_token_line_continuation(source: &str, node: Node<'_>) -> bool {
    if node.kind() == "variable_name" && source[node.byte_range()].contains('\\') {
        return true;
    }
    if matches!(node.kind(), "string_content" | "word" | "translated_string")
        && has_unescaped_line_continuation(&source[node.byte_range()])
    {
        return true;
    }
    if matches!(node.kind(), "raw_string" | "ansi_c_string") {
        return node_in_double_quotes(node)
            && has_unescaped_line_continuation(&source[node.byte_range()]);
    }
    if node.kind() == "heredoc_redirect" {
        let parts = named(node);
        let unquoted = parts
            .iter()
            .find(|child| child.kind() == "heredoc_start")
            .is_none_or(|start| !source[start.byte_range()].contains(['\'', '"', '\\']));
        if unquoted {
            let mut saw_body = false;
            for child in &parts {
                if child.kind() == "heredoc_body" {
                    saw_body = true;
                    if has_unescaped_line_continuation(&source[child.byte_range()]) {
                        return true;
                    }
                }
            }
            if !saw_body {
                let full = &source[node.byte_range()];
                if let Some(nl) = full.find('\n') {
                    if has_unescaped_line_continuation(&full[nl + 1..]) {
                        return true;
                    }
                }
            }
        }
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if child.kind() == "heredoc_body" && !unquoted {
                continue;
            }
            if has_mid_token_line_continuation(source, child) {
                return true;
            }
        }
        return false;
    }
    let mut cursor = node.walk();
    let mut prev_end: Option<usize> = None;
    for child in node.children(&mut cursor) {
        if let Some(end) = prev_end {
            if source
                .get(end..child.start_byte())
                .is_some_and(is_only_line_continuations)
            {
                return true;
            }
        }
        if has_mid_token_line_continuation(source, child) {
            return true;
        }
        prev_end = Some(child.end_byte());
    }
    false
}

fn has_unescaped_line_continuation(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            let start = i;
            while i < bytes.len() && bytes[i] == b'\\' {
                i += 1;
            }
            if (i - start) % 2 == 1
                && (bytes.get(i) == Some(&b'\n')
                    || (bytes.get(i) == Some(&b'\r') && bytes.get(i + 1) == Some(&b'\n')))
            {
                return true;
            }
            continue;
        }
        i += 1;
    }
    false
}

fn is_only_line_continuations(mut gap: &str) -> bool {
    if gap.is_empty() {
        return false;
    }
    while let Some(rest) = gap
        .strip_prefix("\\\n")
        .or_else(|| gap.strip_prefix("\\\r\n"))
    {
        gap = rest;
    }
    gap.is_empty()
}

type PipelineParts<'a> = (Vec<(Node<'a>, bool)>, Vec<(Node<'a>, Option<Node<'a>>)>);

fn pipeline_parts(pipeline: Node<'_>) -> PipelineParts<'_> {
    let mut flat_stages = Vec::new();
    let mut lifted_redirects = Vec::new();
    collect_pipeline_parts(pipeline, &mut flat_stages, &mut lifted_redirects);
    (flat_stages, lifted_redirects)
}

fn collect_pipeline_parts<'a>(
    pipeline: Node<'a>,
    flat_stages: &mut Vec<(Node<'a>, bool)>,
    lifted_redirects: &mut Vec<(Node<'a>, Option<Node<'a>>)>,
) {
    for child in children(pipeline) {
        if !child.is_named() {
            if child.kind() == "|&" {
                if let Some(last) = flat_stages.last_mut() {
                    last.1 = true;
                }
            }
            continue;
        }
        collect_stage(child, flat_stages, lifted_redirects);
    }
}

fn collect_stage<'a>(
    stage: Node<'a>,
    flat_stages: &mut Vec<(Node<'a>, bool)>,
    lifted_redirects: &mut Vec<(Node<'a>, Option<Node<'a>>)>,
) {
    if stage.kind() == "redirected_statement" {
        if let Some(body) = stage.child_by_field_name("body") {
            if body.kind() == "pipeline" {
                collect_pipeline_parts(body, flat_stages, lifted_redirects);
                lifted_redirects.push((stage, flat_stages.last().map(|(node, _)| *node)));
                return;
            }
            if body.kind() == "redirected_statement" {
                collect_stage(body, flat_stages, lifted_redirects);
                lifted_redirects.push((stage, flat_stages.last().map(|(node, _)| *node)));
                return;
            }
        }
    }
    flat_stages.push((stage, false));
}

fn redirect_parts(redirected: Node<'_>) -> Vec<Node<'_>> {
    let body_id = redirected.child_by_field_name("body").map(|body| body.id());
    named(redirected)
        .into_iter()
        .filter(|child| Some(child.id()) != body_id)
        .collect()
}

fn redirects_owned_by_target(mut node: Node<'_>) -> bool {
    loop {
        match node.kind() {
            "command" | "negated_command" => return true,
            "redirected_statement" => {
                let Some(body) = node.child_by_field_name("body") else {
                    return false;
                };
                node = body;
            }
            "list" => {
                let Some(right) = node.named_child(1) else {
                    return false;
                };
                node = right;
            }
            "pipeline" => {
                let Some(last) = named(node).into_iter().last() else {
                    return false;
                };
                node = last;
            }
            _ => return false,
        }
    }
}

fn push_lifted_redirects<'a>(mut node: Node<'a>, redirs: &mut Vec<Node<'a>>) {
    while let Some(parent) = node.parent() {
        let is_target = match parent.kind() {
            "redirected_statement"
                if parent
                    .child_by_field_name("body")
                    .is_some_and(|b| b.id() == node.id()) =>
            {
                redirs.extend(
                    redirect_parts(parent)
                        .into_iter()
                        .filter(|p| p.kind() == "file_redirect"),
                );
                true
            }
            "negated_command" => parent.named_child(0).is_some_and(|c| c.id() == node.id()),
            "list" => parent.named_child(1).is_some_and(|c| c.id() == node.id()),
            "pipeline" => named(parent).last().is_some_and(|c| c.id() == node.id()),
            _ => false,
        };
        if !is_target {
            break;
        }
        node = parent;
    }
}

fn collect_stdio_redirects<'a>(mut node: Node<'a>) -> Vec<Node<'a>> {
    let mut redirs = Vec::new();
    push_lifted_redirects(node, &mut redirs);
    let mut push = |nodes: Vec<Node<'a>>| {
        redirs.extend(nodes.into_iter().filter(|n| n.kind() == "file_redirect"));
    };
    loop {
        match node.kind() {
            "redirected_statement" => {
                push(redirect_parts(node));
                let Some(body) = node.child_by_field_name("body") else {
                    break;
                };
                node = body;
            }
            "pipeline" => {
                let (stages, lifted) = pipeline_parts(node);
                for (outer, _) in lifted {
                    push(redirect_parts(outer));
                }
                let Some(&(last, _)) = stages.last() else {
                    break;
                };
                node = last;
            }
            "command" => {
                push(named(node));
                break;
            }
            _ => break,
        }
    }
    redirs.sort_by_key(Node::start_byte);
    redirs.dedup_by_key(|n| n.id());
    redirs
}

fn is_single_command_body(mut node: Node<'_>) -> bool {
    while node.kind() == "redirected_statement" {
        let Some(inner) = node.child_by_field_name("body") else {
            return false;
        };
        node = inner;
    }
    node.kind() == "command"
}

fn body_is_or_list(mut node: Node<'_>) -> bool {
    while node.kind() == "redirected_statement" {
        let Some(inner) = node.child_by_field_name("body") else {
            return false;
        };
        node = inner;
    }
    node.kind() == "list" && children(node).iter().any(|child| child.kind() == "||")
}

/// Whether a pipeline stage is a `negated_command` (possibly wrapped in
/// `redirected_statement`). In POSIX/Bash `! A | B` negates the entire pipeline,
/// whereas `tree-sitter-bash` attaches `!` only to stage 0.
fn is_negated_stage(mut node: Node<'_>) -> bool {
    while node.kind() == "redirected_statement" {
        let Some(body) = node.child_by_field_name("body") else {
            return false;
        };
        node = body;
    }
    node.kind() == "negated_command"
}

/// Whether `tree-sitter-bash` lifted trailing redirects onto a `redirected_statement`
/// wrapping a `negated_command` (including `A && ! cmd <redir>`).
fn body_ends_with_negated(mut node: Node<'_>) -> bool {
    loop {
        match node.kind() {
            "negated_command" => return true,
            "redirected_statement" => {
                let Some(inner) = node.child_by_field_name("body") else {
                    return false;
                };
                node = inner;
            }
            "list" => {
                if children(node).iter().any(|child| child.kind() == "||") {
                    return false;
                }
                let Some(right) = node.named_child(1) else {
                    return false;
                };
                node = right;
            }
            _ => return false,
        }
    }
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

fn is_posix_shell(name: &str) -> bool {
    POSIX_SHELLS
        .iter()
        .any(|shell| name.eq_ignore_ascii_case(shell))
}

fn is_bash_shell(name: &str) -> bool {
    name.eq_ignore_ascii_case("bash") || name.eq_ignore_ascii_case("bash.exe")
}

fn is_opaque_shell(name: &str) -> bool {
    OPAQUE_SHELLS
        .iter()
        .any(|shell| name.eq_ignore_ascii_case(shell))
}

fn is_awk(name: &str) -> bool {
    [
        "awk", "awk.exe", "gawk", "gawk.exe", "mawk", "mawk.exe", "nawk", "nawk.exe",
    ]
    .iter()
    .any(|cmd| name.eq_ignore_ascii_case(cmd))
}

fn is_mawk(name: &str) -> bool {
    name.eq_ignore_ascii_case("mawk") || name.eq_ignore_ascii_case("mawk.exe")
}

fn is_sed(name: &str) -> bool {
    ["sed", "sed.exe", "gsed", "gsed.exe"]
        .iter()
        .any(|cmd| name.eq_ignore_ascii_case(cmd))
}

fn is_find(name: &str) -> bool {
    name.eq_ignore_ascii_case("find") || name.eq_ignore_ascii_case("find.exe")
}

fn is_rg(name: &str) -> bool {
    name.eq_ignore_ascii_case("rg") || name.eq_ignore_ascii_case("rg.exe")
}

fn is_sort(name: &str) -> bool {
    name.eq_ignore_ascii_case("sort") || name.eq_ignore_ascii_case("sort.exe")
}

fn is_split(name: &str) -> bool {
    name.eq_ignore_ascii_case("split") || name.eq_ignore_ascii_case("split.exe")
}

fn is_cargo(name: &str) -> bool {
    name.eq_ignore_ascii_case("cargo") || name.eq_ignore_ascii_case("cargo.exe")
}

fn is_rejected_builtin(name: &str) -> bool {
    matches!(
        name,
        "." | "aa-exec"
            | "alias"
            | "bind"
            | "busybox"
            | "bwrap"
            | "capsh"
            | "choom"
            | "chronic"
            | "chroot"
            | "compgen"
            | "complete"
            | "compopt"
            | "dbus-run-session"
            | "declare"
            | "eatmydata"
            | "enable"
            | "eval"
            | "exec"
            | "expect"
            | "export"
            | "fakechroot"
            | "fakeroot"
            | "fc"
            | "firejail"
            | "gdb"
            | "getopts"
            | "hash"
            | "history"
            | "ifne"
            | "ld.so"
            | "less"
            | "let"
            | "lldb"
            | "local"
            | "ltrace"
            | "mapfile"
            | "mispipe"
            | "newgrp"
            | "nsenter"
            | "numactl"
            | "perf"
            | "pkexec"
            | "proot"
            | "read"
            | "readarray"
            | "readonly"
            | "rlwrap"
            | "run-parts"
            | "runcon"
            | "runuser"
            | "screen"
            | "script"
            | "scriptlive"
            | "scriptreplay"
            | "sensible-browser"
            | "sensible-editor"
            | "sensible-pager"
            | "sensible-terminal"
            | "set"
            | "setpriv"
            | "sg"
            | "shopt"
            | "source"
            | "ssh-agent"
            | "start-stop-daemon"
            | "strace"
            | "su"
            | "systemd-run"
            | "time"
            | "tmux"
            | "typeset"
            | "uclampset"
            | "unalias"
            | "unset"
            | "unshare"
            | "valgrind"
            | "valgrind.bin"
            | "watch"
            | "xvfb-run"
    ) || name.starts_with("ld-linux")
        || name.starts_with("ld-musl")
}

fn is_valid_set_o_option(name: &str, enable: bool) -> bool {
    SAFE_SET_O_OPTIONS.contains(&name)
        || (!enable
            && matches!(
                name,
                "allexport"
                    | "histexpand"
                    | "history"
                    | "keyword"
                    | "noclobber"
                    | "noexec"
                    | "onecmd"
            ))
}

fn is_safe_bash_shopt(name: &str) -> bool {
    SAFE_BASH_SHOPT_OPTIONS.contains(&name)
}

fn has_substitution(source: &str, node: Node<'_>) -> bool {
    match node.kind() {
        "command_substitution" | "process_substitution" | "arithmetic_expansion" => true,
        "subscript" if subscript_can_exec(source, node) => true,
        "expansion" if expansion_can_exec(source, node) => true,
        "array" if array_has_non_literal_subscript(source, node) => true,
        "heredoc_redirect" => {
            heredoc_has_unparsed_substitution(source, node)
                || named(node)
                    .into_iter()
                    .any(|child| has_substitution(source, child))
        }
        _ => named(node)
            .into_iter()
            .any(|child| has_substitution(source, child)),
    }
}

/// Whether an array subscript (e.g. `${b[x]}`, `${b['$(false)']}`) can evaluate Bash
/// arithmetic expressions (only pure integer literals, `@`, and `*` are safe).
fn subscript_can_exec(source: &str, node: Node<'_>) -> bool {
    let Some(index) = node.child_by_field_name("index") else {
        return true;
    };
    if is_pure_integer_literal(source, index) {
        return false;
    }
    !(index.kind() == "word" && matches!(&source[index.byte_range()], "@" | "*"))
}

/// Whether raw text contains an unescaped obsolete Bash `$[...]` arithmetic expansion.
fn has_unescaped_obsolete_arith(text: &str) -> bool {
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            chars.next();
            continue;
        }
        if ch == '$' && chars.peek() == Some(&'[') {
            return true;
        }
    }
    false
}

enum ExpansionAssign<'a> {
    None,
    Var(&'a str),
    Other,
}

fn expansion_assign_target<'a>(source: &'a str, node: Node<'_>) -> ExpansionAssign<'a> {
    let items = children(node);
    let Some(op_idx) = items
        .iter()
        .position(|child| !child.is_named() && matches!(child.kind(), "=" | ":="))
    else {
        return ExpansionAssign::None;
    };
    if op_idx == 2
        && items
            .first()
            .is_some_and(|first| !first.is_named() && first.kind() == "${")
        && items[1].is_named()
        && items[1].kind() == "variable_name"
    {
        return ExpansionAssign::Var(&source[items[1].byte_range()]);
    }
    ExpansionAssign::Other
}

/// Whether `node` lies inside a double-quoted `"..."` / `$"..."` string or an
/// unquoted here-document body (without crossing an inner `$(...)`, `<(...)`,
/// subshell, or program boundary).
fn node_in_double_quotes(mut node: Node<'_>) -> bool {
    while let Some(parent) = node.parent() {
        match parent.kind() {
            "string" | "translated_string" | "heredoc_body" => return true,
            "command_substitution" | "process_substitution" | "subshell" | "program" => {
                return false;
            }
            _ => node = parent,
        }
    }
    false
}

/// Inside double-quoted `"${...}"`, Bash treats `'...'` and `$'...'` as literal
/// characters and still evaluates substitutions/expansions inside them, even though
/// `tree-sitter-bash` parses them as opaque `raw_string`/`ansi_c_string` nodes.
fn descendant_quotes_have_subst(source: &str, node: Node<'_>) -> bool {
    if matches!(node.kind(), "raw_string" | "ansi_c_string") {
        return has_unescaped_heredoc_subst(&source[node.byte_range()]);
    }
    if matches!(
        node.kind(),
        "command_substitution" | "process_substitution" | "subshell"
    ) {
        return false;
    }
    let mut cursor = node.walk();
    let found = node
        .children(&mut cursor)
        .any(|child| descendant_quotes_have_subst(source, child));
    found
}

/// Whether a `${...}` parameter expansion can execute code via Bash indirect
/// expansion (`${!x}`), prompt expansion (`${var@P}`), non-literal substring
/// slice arithmetic (`${var:offset:len}`), unparsed obsolete arithmetic (`$[x]`),
/// substitutions inside double-quoted `'...'`/`$'...'`, or parameter-expansion
/// assignment to a shell-hook variable (`${PS4=...}`).
fn expansion_can_exec(source: &str, node: Node<'_>) -> bool {
    if has_unescaped_obsolete_arith(&source[node.byte_range()])
        || (node_in_double_quotes(node) && descendant_quotes_have_subst(source, node))
    {
        return true;
    }
    match expansion_assign_target(source, node) {
        ExpansionAssign::Other => return true,
        ExpansionAssign::Var(var) if var.contains('\\') || is_shell_hook_env(var) => return true,
        ExpansionAssign::None | ExpansionAssign::Var(_) => {}
    }
    let items = children(node);
    if items
        .first()
        .is_some_and(|first| !first.is_named() && first.kind() == "${")
        && items
            .get(1)
            .is_some_and(|bang| !bang.is_named() && bang.kind() == "!")
    {
        let closed = items
            .last()
            .is_some_and(|last| !last.is_named() && last.kind() == "}");
        let is_safe_array_keys = closed
            && items.len() == 4
            && items[2].is_named()
            && items[2].kind() == "subscript"
            && items[2].child_by_field_name("index").is_some_and(|idx| {
                idx.kind() == "word" && matches!(&source[idx.byte_range()], "@" | "*")
            });
        let is_safe_prefix_list = closed
            && items.len() == 5
            && items[2].is_named()
            && items[2].kind() == "variable_name"
            && !items[3].is_named()
            && matches!(items[3].kind(), "*" | "@");
        if !is_safe_array_keys && !is_safe_prefix_list {
            return true;
        }
    }
    let mut after_slice_colon = false;
    for (idx, &child) in items.iter().enumerate() {
        if !child.is_named() {
            match child.kind() {
                "@" => {
                    if items
                        .get(idx + 1)
                        .is_some_and(|next| &source[next.byte_range()] == "P")
                    {
                        return true;
                    }
                }
                ":" => {
                    after_slice_colon = true;
                }
                _ => {}
            }
            continue;
        }
        if after_slice_colon && !is_pure_integer_literal(source, child) {
            return true;
        }
        if child.kind() == "expansion" && expansion_can_exec(source, child) {
            return true;
        }
    }
    false
}

/// Whether a compound array literal (`a=(...)` / `a+=(...)`) contains any keyed
/// `[index]=value` element whose index is not a pure integer literal.
fn array_has_non_literal_subscript(source: &str, array_node: Node<'_>) -> bool {
    for child in named(array_node) {
        if child.kind() == "raw_string"
            || (child.kind() == "string"
                && named(child)
                    .iter()
                    .all(|part| part.kind() == "string_content"))
        {
            continue;
        }
        let raw = &source[child.byte_range()];
        let looks_subscripted = raw.starts_with('[')
            || raw
                .split_once('=')
                .is_some_and(|(lhs, _)| lhs.contains('['));
        if looks_subscripted && !is_safe_array_subscript_element(raw) {
            return true;
        }
    }
    false
}

fn is_safe_array_subscript_element(raw: &str) -> bool {
    let Some(rest) = raw.strip_prefix('[') else {
        return false;
    };
    let Some((idx, after)) = rest.split_once(']') else {
        return false;
    };
    let digits = idx.strip_prefix(['+', '-']).unwrap_or(idx);
    !digits.is_empty()
        && digits.bytes().all(|b| b.is_ascii_digit())
        && (after.starts_with('=') || after.starts_with("+="))
}

/// Detect command/arithmetic/parameter expansions inside unquoted heredocs that
/// `tree-sitter-bash` fails to parse into AST nodes (both `$[...]` in `<<EOF` and
/// unparsed `$(...)`/`${...}` in tab-indented `<<-EOF` bodies).
fn heredoc_has_unparsed_substitution(source: &str, heredoc: Node<'_>) -> bool {
    let parts = named(heredoc);
    let Some(start) = parts.iter().find(|child| child.kind() == "heredoc_start") else {
        return true;
    };
    let start_raw = &source[start.byte_range()];
    if start_raw.contains(['\'', '"', '\\']) {
        return false;
    }
    let is_indented = children(heredoc)
        .iter()
        .any(|child| !child.is_named() && child.kind() == "<<-");
    let bodies: Vec<_> = parts
        .iter()
        .copied()
        .filter(|child| child.kind() == "heredoc_body")
        .collect();
    for body in &bodies {
        if heredoc_body_has_unparsed_subst(source, *body) {
            return true;
        }
    }
    if is_indented && bodies.is_empty() {
        let full = &source[heredoc.byte_range()];
        if let Some(nl) = full.find('\n') {
            if has_unescaped_heredoc_subst(&full[nl + 1..]) {
                return true;
            }
        }
    }
    false
}

fn heredoc_body_has_unparsed_subst(source: &str, body: Node<'_>) -> bool {
    let mut cursor = body.walk();
    let mut pos = body.start_byte();
    let mut saw_parsed_child = false;
    for child in body.children(&mut cursor) {
        if child.kind() == "heredoc_content" {
            if has_unescaped_heredoc_subst(&source[child.byte_range()]) {
                return true;
            }
            pos = child.end_byte();
            continue;
        }
        if child.is_named() {
            saw_parsed_child = true;
            if source
                .get(pos..child.start_byte())
                .is_some_and(has_unescaped_heredoc_subst)
            {
                return true;
            }
            pos = child.end_byte();
        }
    }
    if !saw_parsed_child {
        return has_unescaped_heredoc_subst(&source[body.byte_range()]);
    }
    source
        .get(pos..body.end_byte())
        .is_some_and(has_unescaped_heredoc_subst)
}

fn has_unescaped_heredoc_subst(body: &str) -> bool {
    let mut chars = body.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            chars.next();
            continue;
        }
        if ch == '`' {
            return true;
        }
        if ch == '$' {
            match chars.peek() {
                Some('(' | '[') => return true,
                Some('{') => {
                    chars.next();
                    let mut closed = false;
                    while let Some(inner) = chars.next() {
                        if inner == '\\' {
                            chars.next();
                            continue;
                        }
                        if inner == '}' {
                            closed = true;
                            break;
                        }
                        if matches!(inner, '!' | '[' | ':' | '@' | '`' | '{' | '=') {
                            return true;
                        }
                        if inner == '$' && matches!(chars.peek(), Some('(' | '[' | '{')) {
                            return true;
                        }
                    }
                    if !closed {
                        return true;
                    }
                }
                _ => {}
            }
        }
    }
    false
}

/// Only allow non-failing, substitution-free literal output redirects to `/dev/null`
/// on `exit` (never fd-dups like `>&2` / `2>&1`, which fail with `EBADF` when an
/// enclosing subshell or brace group closes fd 1 or 2 via `1>&-` / `2>&-`).
fn is_safe_exit_redirect(source: &str, part: Node<'_>) -> bool {
    if part.kind() != "file_redirect" || has_substitution(source, part) {
        return false;
    }
    let items = children(part);
    let mut idx = 0;
    if let Some(first) = items.get(idx) {
        if first.is_named() && first.kind() == "file_descriptor" {
            if !matches!(&source[first.byte_range()], "1" | "2") {
                return false;
            }
            idx += 1;
        }
    }
    let Some(op) = items.get(idx).filter(|node| !node.is_named()) else {
        return false;
    };
    idx += 1;
    let Some(dest) = items.get(idx).filter(|node| node.is_named()) else {
        return false;
    };
    if idx + 1 != items.len() {
        return false;
    }
    let Some(dest_text) = plain_word(source, *dest) else {
        return false;
    };
    matches!(op.kind(), ">" | ">>" | "&>" | "&>>") && dest_text == "/dev/null"
}

/// Only allow non-failing redirects on negated search commands (`! grep ...`),
/// blocking `2>&9`, `>&-`, `< /nonexistent`, and arbitrary `> file` redirects
/// that can fail before the search runs and invert to exit 0.
fn is_safe_negated_redirect(source: &str, part: Node<'_>) -> bool {
    if matches!(part.kind(), "heredoc_redirect" | "herestring_redirect") {
        return true;
    }
    let Some((fd, op, Some(dest))) = file_redirect_parts(source, part) else {
        return false;
    };
    if children(part).len() != 2 + usize::from(fd.is_some()) {
        return false;
    }
    let Some(dest_text) = plain_word(source, dest) else {
        return false;
    };
    matches!(
        (fd, op, dest_text),
        (
            None | Some("1" | "2"),
            ">" | ">>" | ">|" | "&>" | "&>>",
            "/dev/null"
        ) | (None, ">&", "/dev/null")
            | (Some("2"), ">&", "1")
            | (None | Some("1"), ">&", "2")
    )
}

/// Whether an outer output redirect destination can fail on write inside an
/// enclosed negated search (dynamic/tilde/translated target or any `/dev/...`
/// path other than literal `/dev/null`).
fn is_unsafe_outer_output_dest(source: &str, dest: Node<'_>) -> bool {
    if has_unquoted_tilde(source, dest, false)
        || dest
            .parent()
            .is_some_and(|parent| is_translated_string_arg(parent, dest))
    {
        return true;
    }
    let Some(decoded) = static_word_text_decoded(source, dest) else {
        return true;
    };
    let mut resolved = Vec::new();
    let mut is_abs = false;
    let mut has_parent = false;
    for comp in Path::new(&decoded).components() {
        match comp {
            std::path::Component::RootDir => {
                is_abs = true;
                resolved.clear();
            }
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                has_parent = true;
                resolved.pop();
            }
            std::path::Component::Normal(seg) => resolved.push(seg),
            std::path::Component::Prefix(_) => return true,
        }
    }
    if (is_abs || has_parent) && resolved.first().is_some_and(|seg| *seg == "dev") {
        let is_literal_dev_null = is_abs
            && !has_parent
            && resolved.len() == 2
            && resolved[0] == "dev"
            && resolved[1] == "null";
        return !is_literal_dev_null;
    }
    false
}

fn file_redirect_parts<'a>(
    source: &'a str,
    part: Node<'a>,
) -> Option<(Option<&'a str>, &'a str, Option<Node<'a>>)> {
    if part.kind() != "file_redirect" {
        return None;
    }
    let items = children(part);
    let mut idx = 0;
    let fd = items
        .get(idx)
        .filter(|first| first.is_named() && first.kind() == "file_descriptor")
        .map(|first| {
            idx += 1;
            &source[first.byte_range()]
        });
    let op = items.get(idx).filter(|node| !node.is_named())?.kind();
    let dest = items.get(idx + 1).filter(|node| node.is_named()).copied();
    Some((fd, op, dest))
}

/// Whether `part` is a `file_redirect` that closes a file descriptor
/// (`1>&-`, `2>&-`, `>&-`, `<&-`, `0<&-`, `3>&1-`, dynamic `1>&"$X"`) or
/// redirects output to a failing outer destination (`/dev/full`, dynamic `>"$F"`).
fn is_fd_close_redirect(source: &str, part: Node<'_>) -> bool {
    let Some((fd, op, dest)) = file_redirect_parts(source, part) else {
        return false;
    };
    if matches!(op, ">&-" | "<&-") {
        return true;
    }
    if matches!(op, ">" | ">>" | ">|" | "&>" | "&>>" | "<>") {
        return dest.is_none_or(|d| is_unsafe_outer_output_dest(source, d));
    }
    if !matches!(op, ">&" | "<&") {
        return false;
    }
    let Some(dest) = dest else { return true };
    let Some(dest_text) = plain_word(source, dest) else {
        return true;
    };
    if op == ">&" && matches!((fd, dest_text), (Some("2"), "1") | (None | Some("1"), "2")) {
        return false;
    }
    if fd.is_none()
        && op == ">&"
        && !dest_text.ends_with('-')
        && !dest_text.bytes().all(|b| b.is_ascii_digit())
    {
        return is_unsafe_outer_output_dest(source, dest);
    }
    true
}

fn apply_stdio_sinks(flags: &mut u16, source: &str, parts: &[Node<'_>]) {
    let mut out = *flags & SHELL_PIPED_STDOUT != 0;
    let mut err = *flags & SHELL_PIPED_STDERR != 0;
    for &part in parts {
        let Some((fd, op, dest)) = file_redirect_parts(source, part) else {
            continue;
        };
        let dest_text = dest.and_then(|d| plain_word(source, d));
        match (fd, op, dest_text) {
            (None | Some("1"), ">" | ">>" | ">|" | "<>", Some("/dev/null")) => out = false,
            (Some("2"), ">" | ">>" | ">|" | "<>", Some("/dev/null")) => err = false,
            (None, "&>" | "&>>" | ">&", Some("/dev/null")) => {
                out = false;
                err = false;
            }
            (Some("2"), ">&", Some("1")) => err = out,
            (None | Some("1"), ">&", Some("2")) => out = err,
            (None | Some("1"), ">" | ">>" | ">|" | "<>", _) => out = true,
            (Some("2"), ">" | ">>" | ">|" | "<>", _) => err = true,
            (None, "&>" | "&>>", _) | (None, ">&", None) => {
                out = true;
                err = true;
            }
            (None, ">&", Some(d)) if d != "-" && !d.bytes().all(|b| b.is_ascii_digit()) => {
                out = true;
                err = true;
            }
            _ => {}
        }
    }
    *flags = (*flags & !(SHELL_PIPED_STDOUT | SHELL_PIPED_STDERR))
        | if out { SHELL_PIPED_STDOUT } else { 0 }
        | if err { SHELL_PIPED_STDERR } else { 0 };
}

/// Whether `node` contains a Bash-only `&>` / `&>>` redirect, which POSIX `sh`
/// (`dash`) parses as asynchronous backgrounding `&` followed by `>` / `>>`.
fn node_has_non_posix_redirect(node: Node<'_>) -> bool {
    if node.kind() == "file_redirect"
        && children(node)
            .into_iter()
            .any(|child| !child.is_named() && matches!(child.kind(), "&>" | "&>>"))
    {
        return true;
    }
    named(node).into_iter().any(node_has_non_posix_redirect)
}

fn file_redirect_writes_stderr(source: &str, part: Node<'_>) -> bool {
    let Some((fd, op, dest)) = file_redirect_parts(source, part) else {
        return false;
    };
    op == ">&"
        && matches!(fd, None | Some("1"))
        && dest
            .and_then(|d| plain_word(source, d))
            .is_none_or(|d| d == "2")
}

fn concat_has_unquoted_tilde(
    source: &str,
    node: Node<'_>,
    allow_colon: bool,
    seg_pred: fn(&str) -> bool,
) -> bool {
    let mut prev_colon = false;
    let mut cursor = node.walk();
    for (idx, child) in node.children(&mut cursor).enumerate() {
        if child.is_named() && child.kind() == "word" {
            let word = &source[child.byte_range()];
            let hit = if allow_colon {
                word.split(':')
                    .skip(usize::from(idx > 0 && !prev_colon))
                    .any(seg_pred)
            } else {
                idx == 0 && seg_pred(word)
            };
            if hit {
                return true;
            }
            prev_colon = word.ends_with(':');
        } else {
            prev_colon = !child.is_named() && child.kind() == ":";
        }
    }
    false
}

fn has_non_posix_tilde(source: &str, node: Node<'_>) -> bool {
    let bad = |seg: &str| {
        seg.strip_prefix('~').is_some_and(|after| {
            after.starts_with(['+', '-']) || after.starts_with(|c: char| c.is_ascii_digit())
        })
    };
    let raw = match node.kind() {
        "command_name" => {
            return node
                .named_child(0)
                .is_some_and(|child| has_non_posix_tilde(source, child));
        }
        "word" => &source[node.byte_range()],
        "concatenation" => return concat_has_unquoted_tilde(source, node, true, bad),
        "unary_expression" => {
            if !children(node)
                .first()
                .is_some_and(|first| !first.is_named() && first.kind() == "~")
            {
                return false;
            }
            &source[node.byte_range()]
        }
        _ => return false,
    };
    raw.split(':').any(bad)
}

fn expansion_is_non_posix(node: Node<'_>) -> bool {
    let items = children(node);
    if items.len() == 3 && !items[1].is_named() && items[1].kind() == "!" {
        return false;
    }
    items.into_iter().any(|c| {
        if c.is_named() {
            c.kind() == "subscript"
        } else {
            !matches!(
                c.kind(),
                "${" | "}"
                    | "#"
                    | "##"
                    | "%"
                    | "%%"
                    | ":-"
                    | ":="
                    | ":?"
                    | ":+"
                    | "-"
                    | "="
                    | "?"
                    | "+"
            )
        }
    })
}

fn node_has_non_posix_word_feature(source: &str, node: Node<'_>) -> bool {
    node_has_non_posix_word_feature_inner(source, node, false)
}

fn node_has_non_posix_word_feature_inner(source: &str, node: Node<'_>, in_concat: bool) -> bool {
    if node.kind() == "ansi_c_string"
        || contains_translated_string(node)
        || (matches!(node.kind(), "string" | "concatenation" | "command_name")
            && has_preceding_dollar_sibling(node))
        || has_unquoted_brace(source, node)
        || (!in_concat && has_non_posix_tilde(source, node))
        || (node.kind() == "expansion" && expansion_is_non_posix(node))
    {
        return true;
    }
    let child_in_concat = in_concat || node.kind() == "concatenation";
    named(node)
        .into_iter()
        .any(|child| node_has_non_posix_word_feature_inner(source, child, child_in_concat))
}

fn test_command_non_posix(source: &str, node: Node<'_>) -> bool {
    if children(node).first().map(Node::kind) == Some("[[")
        || node_has_non_posix_word_feature(source, node)
    {
        return true;
    }
    test_expr_non_posix(source, node)
}

fn test_expr_non_posix(source: &str, node: Node<'_>) -> bool {
    if node.kind() == "binary_expression"
        && children(node)
            .into_iter()
            .any(|child| !child.is_named() && child.kind() == "==")
    {
        return true;
    }
    if node.kind() == "unary_expression"
        && named(node).into_iter().any(|child| {
            child.kind() == "test_operator"
                && matches!(&source[child.byte_range()], "-a" | "-N" | "-o")
        })
    {
        return true;
    }
    if node.kind() == "test_operator" && matches!(&source[node.byte_range()], "==" | "-N") {
        return true;
    }
    named(node)
        .into_iter()
        .any(|child| test_expr_non_posix(source, child))
}

fn test_args_non_posix(source: &str, arg_nodes: &[Node<'_>]) -> bool {
    let effective_len = arg_nodes
        .last()
        .and_then(|last| static_word_text_decoded(source, *last))
        .filter(|last| last == "]")
        .map_or(arg_nodes.len(), |_| arg_nodes.len().saturating_sub(1));
    let mut expect_op = true;
    for &arg_node in &arg_nodes[..effective_len] {
        if let Some(text) = static_word_text_decoded(source, arg_node) {
            if matches!(text.as_str(), "==" | "-N") {
                return true;
            }
            if expect_op && matches!(text.as_str(), "-a" | "-o") {
                return true;
            }
            if expect_op && matches!(text.as_str(), "!" | "(") {
                continue;
            }
            expect_op = matches!(text.as_str(), "-a" | "-o");
        } else {
            expect_op = false;
        }
    }
    false
}

fn is_safe_unset(source: &str, node: Node<'_>) -> bool {
    let mut end_opts = false;
    for child in named(node) {
        if is_translated_string_arg(node, child)
            || has_unquoted_brace_or_glob(source, child)
            || has_unquoted_tilde(source, child, false)
        {
            return false;
        }
        if child.kind() == "variable_name" {
            if source[child.byte_range()].contains('\\') {
                return false;
            }
            continue;
        }
        let Some(arg) = plain_word(source, child) else {
            return false;
        };
        if !end_opts && arg == "--" {
            end_opts = true;
            continue;
        }
        if !end_opts && arg.starts_with('-') && arg.len() > 1 {
            if arg.starts_with("--") || arg[1..].chars().any(|ch| !matches!(ch, 'v' | 'f' | 'n')) {
                return false;
            }
            continue;
        }
        if arg.contains('[') || !is_valid_env_name(arg) {
            return false;
        }
    }
    true
}

fn is_pure_integer_literal(source: &str, node: Node<'_>) -> bool {
    if !matches!(node.kind(), "number" | "word") || !named(node).is_empty() {
        return false;
    }
    let raw = &source[node.byte_range()];
    let digits = raw.strip_prefix(['+', '-']).unwrap_or(raw);
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

fn has_unquoted_expansion(node: Node<'_>) -> bool {
    match node.kind() {
        "simple_expansion" | "expansion" | "command_substitution" | "arithmetic_expansion" => true,
        "concatenation" => named(node).into_iter().any(has_unquoted_expansion),
        _ => false,
    }
}

fn word_has_unescaped_brace_or_glob(raw: &str, allow_lone_lbracket: bool) -> bool {
    if allow_lone_lbracket && raw == "[" {
        return false;
    }
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if chars.next().is_none() {
                return true;
            }
            continue;
        }
        if matches!(ch, '*' | '?' | '[' | '{') {
            return true;
        }
    }
    false
}

/// Whether `node` contains an unquoted shell pathname glob (`*`, `?`, `[...]`,
/// extglob) or brace expansion (`{...}`) that can expand to hidden flags or
/// command names. Quoted `raw_string` and `string` nodes return `false`, and a
/// standalone lone `"["` word (e.g. `command [ -f a.txt ]`) is preserved.
fn has_unquoted_brace_or_glob(source: &str, node: Node<'_>) -> bool {
    has_unquoted_brace_or_glob_inner(source, node, false)
}

fn has_unquoted_brace_or_glob_inner(source: &str, node: Node<'_>, in_concat: bool) -> bool {
    match node.kind() {
        "command_name" => node
            .named_child(0)
            .is_some_and(|child| has_unquoted_brace_or_glob_inner(source, child, in_concat)),
        "brace_expression" | "extglob_pattern" => true,
        "word" => word_has_unescaped_brace_or_glob(&source[node.byte_range()], !in_concat),
        "concatenation" => {
            let mut cursor = node.walk();
            let found = node.children(&mut cursor).any(|child| {
                if child.is_named() {
                    has_unquoted_brace_or_glob_inner(source, child, true)
                } else {
                    matches!(child.kind(), "{" | "}" | "[" | "]" | "*" | "?")
                }
            });
            found
        }
        _ => false,
    }
}

fn word_has_unescaped_brace(raw: &str) -> bool {
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if chars.next().is_none() {
                return true;
            }
            continue;
        }
        if ch == '{' {
            return true;
        }
    }
    false
}

fn has_unquoted_brace(source: &str, node: Node<'_>) -> bool {
    match node.kind() {
        "command_name" => node
            .named_child(0)
            .is_some_and(|child| has_unquoted_brace(source, child)),
        "brace_expression" => true,
        "word" => word_has_unescaped_brace(&source[node.byte_range()]),
        "concatenation" => {
            let mut cursor = node.walk();
            let found = node.children(&mut cursor).any(|child| {
                if child.is_named() {
                    has_unquoted_brace(source, child)
                } else {
                    matches!(child.kind(), "{" | "}")
                }
            });
            found
        }
        _ => false,
    }
}

fn word_has_unescaped_glob(raw: &str, allow_lone_lbracket: bool) -> bool {
    if allow_lone_lbracket && raw == "[" {
        return false;
    }
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if chars.next().is_none() {
                return true;
            }
            continue;
        }
        if matches!(ch, '*' | '?' | '[') {
            return true;
        }
    }
    false
}

fn has_unquoted_glob_inner(source: &str, node: Node<'_>, in_concat: bool) -> bool {
    match node.kind() {
        "command_name" => node
            .named_child(0)
            .is_some_and(|child| has_unquoted_glob_inner(source, child, in_concat)),
        "extglob_pattern" | "expansion" | "command_substitution" => true,
        "word" => word_has_unescaped_glob(&source[node.byte_range()], !in_concat),
        "simple_expansion" => &source[node.byte_range()] != "$$",
        "concatenation" => {
            let mut cursor = node.walk();
            let found = node.children(&mut cursor).any(|child| {
                if child.is_named() {
                    has_unquoted_glob_inner(source, child, true)
                } else {
                    matches!(child.kind(), "[" | "]" | "*" | "?")
                }
            });
            found
        }
        _ => false,
    }
}

fn node_has_non_posix_prelude(source: &str, node: Node<'_>) -> bool {
    let is_append = |n: Node<'_>| {
        children(n)
            .into_iter()
            .any(|c| !c.is_named() && c.kind() == "+=")
    };
    if node_has_non_posix_word_feature(source, node) {
        return true;
    }
    match node.kind() {
        "variable_assignment" => is_append(node),
        "declaration_command" => {
            children(node)
                .first()
                .filter(|first| !first.is_named())
                .is_some_and(|kw| matches!(kw.kind(), "declare" | "typeset" | "local"))
                || named(node)
                    .into_iter()
                    .any(|c| c.kind() == "variable_assignment" && is_append(c))
        }
        "command" => named(node)
            .into_iter()
            .any(|c| c.kind() == "variable_assignment" && is_append(c)),
        _ => false,
    }
}

fn cmd_subst_inner_matches<F>(source: &str, node: Node<'_>, pred: F) -> bool
where
    F: Copy + Fn(&str, Node<'_>) -> bool,
{
    match node.kind() {
        "command_substitution" | "process_substitution" => {
            named(node).into_iter().any(|c| pred(source, c))
        }
        "raw_string" | "ansi_c_string" => false,
        _ => named(node)
            .into_iter()
            .any(|c| cmd_subst_inner_matches(source, c, pred)),
    }
}

fn subtree_has_unquoted_tilde(source: &str, node: Node<'_>, allow_colon: bool) -> bool {
    let starts_tilde = |seg: &str| seg.starts_with('~');
    match node.kind() {
        "raw_string" | "ansi_c_string" => false,
        "string" => {
            cmd_subst_inner_matches(source, node, |s, n| subtree_has_unquoted_tilde(s, n, false))
        }
        "variable_assignment" => node
            .child_by_field_name("value")
            .is_some_and(|v| subtree_has_unquoted_tilde(source, v, v.kind() != "array")),
        "word" => {
            let word = &source[node.byte_range()];
            if allow_colon {
                word.split(':').any(starts_tilde)
            } else {
                starts_tilde(word)
            }
        }
        "concatenation" => {
            concat_has_unquoted_tilde(source, node, allow_colon, starts_tilde)
                || cmd_subst_inner_matches(source, node, |s, n| {
                    subtree_has_unquoted_tilde(s, n, false)
                })
        }
        "command_substitution" | "process_substitution" => named(node)
            .into_iter()
            .any(|c| subtree_has_unquoted_tilde(source, c, false)),
        _ => named(node)
            .into_iter()
            .any(|c| subtree_has_unquoted_tilde(source, c, allow_colon)),
    }
}

fn subtree_has_unquoted_glob(source: &str, node: Node<'_>) -> bool {
    if node.kind() == "test_command" && children(node).first().map(Node::kind) == Some("[[") {
        return cmd_subst_inner_matches(source, node, subtree_has_unquoted_glob);
    }
    if node.kind() == "variable_assignment" {
        return node.child_by_field_name("value").is_some_and(|v| {
            if v.kind() == "array" {
                subtree_has_unquoted_glob(source, v)
            } else {
                cmd_subst_inner_matches(source, v, subtree_has_unquoted_glob)
            }
        });
    }
    if node.kind() == "concatenation" {
        return has_unquoted_glob_inner(source, node, false)
            || cmd_subst_inner_matches(source, node, subtree_has_unquoted_glob);
    }
    if matches!(
        node.kind(),
        "word"
            | "extglob_pattern"
            | "command_name"
            | "simple_expansion"
            | "expansion"
            | "command_substitution"
    ) {
        return has_unquoted_glob_inner(source, node, false);
    }
    if matches!(
        node.kind(),
        "string" | "heredoc_redirect" | "heredoc_body" | "herestring_redirect"
    ) {
        return cmd_subst_inner_matches(source, node, subtree_has_unquoted_glob);
    }
    if matches!(node.kind(), "raw_string" | "ansi_c_string") {
        return false;
    }
    named(node)
        .into_iter()
        .any(|c| subtree_has_unquoted_glob(source, c))
}

fn subtree_has_unquoted_brace(source: &str, node: Node<'_>) -> bool {
    if node.kind() == "test_command" && children(node).first().map(Node::kind) == Some("[[") {
        return cmd_subst_inner_matches(source, node, subtree_has_unquoted_brace);
    }
    if node.kind() == "concatenation" {
        return has_unquoted_brace(source, node)
            || cmd_subst_inner_matches(source, node, subtree_has_unquoted_brace);
    }
    if matches!(node.kind(), "word" | "brace_expression" | "command_name") {
        return has_unquoted_brace(source, node);
    }
    if matches!(
        node.kind(),
        "string" | "expansion" | "heredoc_redirect" | "heredoc_body" | "herestring_redirect"
    ) {
        return cmd_subst_inner_matches(source, node, subtree_has_unquoted_brace);
    }
    if matches!(
        node.kind(),
        "raw_string" | "ansi_c_string" | "simple_expansion"
    ) {
        return false;
    }
    named(node)
        .into_iter()
        .any(|child| subtree_has_unquoted_brace(source, child))
}

fn tilde_word_is_unsafe(raw: &str, allow_home_slash_path: bool) -> bool {
    let Some(after_tilde) = raw.strip_prefix('~') else {
        return false;
    };
    if after_tilde.is_empty()
        || after_tilde.starts_with(['-', '+'])
        || after_tilde.starts_with(|c: char| c.is_ascii_digit())
        || !raw.contains('/')
    {
        return true;
    }
    !allow_home_slash_path
}

/// Whether `node` begins with an unquoted tilde prefix (`~`, `~-`, `~+`, `~/...`,
/// `~-/...`, `~user/...`). `~-` (`$OLDPWD`), `~+` (`$PWD`), directory-stack `~N`,
/// and slash-free bare tildes (`~`, `~user`) are always rejected; `~/...` and
/// `~user/...` are allowed only when `allow_home_slash_path` is `true`.
fn has_unquoted_tilde(source: &str, node: Node<'_>, allow_home_slash_path: bool) -> bool {
    let node = if node.kind() == "command_name" {
        let Some(child) = node.named_child(0) else {
            return false;
        };
        child
    } else {
        node
    };
    let word = match node.kind() {
        "word" => node,
        "concatenation" => {
            let Some(first) = node.child(0) else {
                return false;
            };
            if !first.is_named() || first.kind() != "word" {
                return false;
            }
            first
        }
        _ => return false,
    };
    tilde_word_is_unsafe(&source[word.byte_range()], allow_home_slash_path)
}

/// Returns the first guaranteed literal decoded character of `node` before any
/// dynamic expansion, glob/extglob, brace, tilde, or translated string.
fn leading_static_prefix_char(source: &str, node: Node<'_>) -> Option<char> {
    match node.kind() {
        "command_name" => leading_static_prefix_char(source, node.named_child(0)?),
        "word" => leading_word_prefix_char(&source[node.byte_range()]),
        "number" => named(node)
            .is_empty()
            .then(|| source[node.byte_range()].chars().next())
            .flatten(),
        "raw_string" => {
            let raw = &source[node.byte_range()];
            (raw.len() >= 2 && raw.starts_with('\'') && raw.ends_with('\''))
                .then(|| raw[1..raw.len() - 1].chars().next())
                .flatten()
        }
        "ansi_c_string" => {
            decode_ansi_c_string(&source[node.byte_range()]).and_then(|s| s.chars().next())
        }
        "string" => (!has_preceding_dollar_sibling(node))
            .then(|| leading_double_quoted_prefix_char(source, node))
            .flatten(),
        "concatenation" => {
            if contains_translated_string(node) || has_preceding_dollar_sibling(node) {
                return None;
            }
            let mut cursor = node.walk();
            for (idx, child) in node.children(&mut cursor).enumerate() {
                if !child.is_named() {
                    match child.kind() {
                        "``" => continue,
                        "$" => return Some('$'),
                        _ => return None,
                    }
                }
                if idx == 0 && has_unquoted_tilde(source, child, false) {
                    return None;
                }
                if let Some(ch) = leading_static_prefix_char(source, child) {
                    return Some(ch);
                }
                if !static_word_text_decoded(source, child).is_some_and(|s| s.is_empty()) {
                    return None;
                }
            }
            None
        }
        _ => None,
    }
}

fn leading_word_prefix_char(raw: &str) -> Option<char> {
    if raw.starts_with('~') {
        return None;
    }
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => match chars.next() {
                Some('\n') => {}
                Some('\r') if chars.as_str().starts_with('\n') => {
                    chars.next();
                }
                Some(escaped) => return Some(escaped),
                None => return None,
            },
            '*' | '?' | '[' | '{' => return None,
            other => return Some(other),
        }
    }
    None
}

fn leading_double_quoted_prefix_char(source: &str, node: Node<'_>) -> Option<char> {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if !child.is_named() {
            if child.kind() == "\"" {
                continue;
            }
            return None;
        }
        if child.kind() != "string_content" {
            return None;
        }
        let mut chars = source[child.byte_range()].chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some('\n') => continue,
                    Some('\r') if chars.as_str().starts_with('\n') => {
                        chars.next();
                        continue;
                    }
                    Some(escaped @ ('"' | '\\' | '$' | '`')) => return Some(escaped),
                    Some(_) => return Some('\\'),
                    None => return None,
                }
            }
            return Some(ch);
        }
    }
    None
}

/// Whether `node` contains an unquoted brace expansion or an unquoted glob/extglob
/// that lacks a static non-`-` leading prefix (preserving e.g. `src/*.rs` and
/// `file*.txt` while rejecting `{--pre,sh}`, `?-pre`, `*pre`, `--*`, `@(--pre)`).
fn has_unquoted_brace_or_option_glob(source: &str, node: Node<'_>) -> bool {
    if has_unquoted_brace(source, node) {
        return true;
    }
    if !has_unquoted_brace_or_glob(source, node) {
        return false;
    }
    leading_static_prefix_char(source, node).is_none_or(|ch| ch == '-')
}

fn is_static_binary_test_op(op: &str) -> bool {
    matches!(
        op,
        "=" | "=="
            | "!="
            | "<"
            | ">"
            | "-eq"
            | "-ne"
            | "-lt"
            | "-le"
            | "-gt"
            | "-ge"
            | "-ef"
            | "-nt"
            | "-ot"
    )
}

/// Whether a `[ ... ]` or `[[ ... ]]` `test_command` can evaluate Bash array subscripts
/// (via `-v`, `-R`, `arithmetic_expansion`, `[[ ... ]]` numeric comparisons, or unquoted
/// word-splitting / glob / brace / tilde / translated-string expansion in `[ ... ]`).
fn test_command_can_exec(source: &str, node: Node<'_>, home_mutated: bool) -> bool {
    let is_double = children(node).first().map(Node::kind) == Some("[[");
    test_expr_can_exec(source, node, is_double, home_mutated)
}

fn test_expr_can_exec(source: &str, node: Node<'_>, is_double: bool, home_mutated: bool) -> bool {
    match node.kind() {
        "arithmetic_expansion" => return true,
        "translated_string" | "simple_expansion" | "expansion" | "command_substitution"
            if !is_double =>
        {
            return true;
        }
        "string" => {
            if !is_double
                && node
                    .parent()
                    .is_some_and(|parent| is_translated_string_arg(parent, node))
            {
                return true;
            }
            return named(node)
                .into_iter()
                .any(|child| child.kind() == "arithmetic_expansion");
        }
        "word" | "concatenation" | "brace_expression" | "extglob_pattern"
            if !is_double
                && (contains_translated_string(node)
                    || node
                        .parent()
                        .is_some_and(|parent| is_translated_string_arg(parent, node))
                    || has_unquoted_expansion(node)
                    || has_unquoted_brace_or_glob(source, node)
                    || has_unquoted_tilde(source, node, !home_mutated)) =>
        {
            return true;
        }
        // `tree-sitter-bash` parses unquoted `~` inside `[ ... ]` as an unnamed
        // `"~"` unary operator on a `unary_expression` rather than a `word`.
        "unary_expression" if !is_double => {
            if children(node)
                .first()
                .is_some_and(|first| !first.is_named() && first.kind() == "~")
            {
                let raw = &source[node.byte_range()];
                let token = raw.split_whitespace().next().unwrap_or(raw);
                if raw.contains(char::is_whitespace) || tilde_word_is_unsafe(token, !home_mutated) {
                    return true;
                }
            }
        }
        "test_operator" => {
            if matches!(&source[node.byte_range()], "-v" | "-R") {
                return true;
            }
        }
        "binary_expression" if is_double => {
            let parts = named(node);
            if let [lhs, op, rhs] = parts.as_slice() {
                if op.kind() == "test_operator"
                    && matches!(
                        &source[op.byte_range()],
                        "-eq" | "-ne" | "-lt" | "-le" | "-gt" | "-ge"
                    )
                    && (!is_pure_integer_literal(source, *lhs)
                        || !is_pure_integer_literal(source, *rhs))
                {
                    return true;
                }
            }
        }
        _ => {}
    }
    named(node)
        .into_iter()
        .any(|child| test_expr_can_exec(source, child, is_double, home_mutated))
}

/// Whether a `test` or `[` command invocation passes `-v`/`-R`, an unquoted expansion,
/// glob, brace, or dangerous tilde expansion, or a dynamic unary operator that can
/// evaluate Bash array subscripts.
fn test_args_can_exec(
    source: &str,
    cmd_node: Node<'_>,
    arg_nodes: &[Node<'_>],
    home_mutated: bool,
) -> bool {
    let effective_len = arg_nodes
        .last()
        .and_then(|last| static_word_text_decoded(source, *last))
        .filter(|last| last == "]")
        .map_or(arg_nodes.len(), |_| arg_nodes.len().saturating_sub(1));
    let args = &arg_nodes[..effective_len];
    let mut expect_op = true;
    for (idx, &arg_node) in args.iter().enumerate() {
        if is_translated_string_arg(cmd_node, arg_node)
            || has_unquoted_expansion(arg_node)
            || has_unquoted_brace_or_glob(source, arg_node)
            || has_unquoted_tilde(source, arg_node, !home_mutated && !expect_op)
        {
            return true;
        }
        let decoded = static_word_text_decoded(source, arg_node);
        if let Some(text) = decoded.as_deref() {
            if matches!(text, "-v" | "-R") && idx + 1 < args.len() {
                return true;
            }
            if expect_op && matches!(text, "!" | "(") {
                continue;
            }
            expect_op = matches!(text, "-a" | "-o");
        } else {
            // Dynamic unary form (`test "$OP" 'a[$(...)]'`) could expand `$OP` to `-v`
            // (even with trailing junk tokens, because GNU Bash evaluates `unary_test`
            // before rejecting extra args), and a dynamic connector (`"$sep"`) could
            // expand to `-a` or `-o`.
            let next_decoded = args
                .get(idx + 1)
                .and_then(|next| static_word_text_decoded(source, *next));
            let next_is_static_binary_op = next_decoded
                .as_deref()
                .is_some_and(is_static_binary_test_op);
            let next_is_static_delim = next_decoded
                .as_deref()
                .is_some_and(|next| matches!(next, "-a" | "-o" | ")"));
            if expect_op
                && idx + 1 < args.len()
                && !next_is_static_binary_op
                && !next_is_static_delim
            {
                return true;
            }
            expect_op = !next_is_static_binary_op;
        }
    }
    false
}

/// Exhaustive allowlist of named children permitted inside a `command` node in
/// `tree-sitter-bash` 0.25.1; rejects `subshell`, `compound_statement`, etc.
fn has_unexpected_command_child(node: Node<'_>) -> bool {
    named(node).into_iter().any(|child| {
        !matches!(
            child.kind(),
            "command_name"
                | "variable_assignment"
                | "file_redirect"
                | "herestring_redirect"
                | "heredoc_redirect"
                | "word"
                | "number"
                | "string"
                | "raw_string"
                | "ansi_c_string"
                | "translated_string"
                | "concatenation"
                | "simple_expansion"
                | "expansion"
                | "command_substitution"
                | "process_substitution"
                | "arithmetic_expansion"
                | "brace_expression"
                | "regex"
        )
    })
}

/// Whether `node` is or contains a Bash `$"..."` translated string (including
/// concatenated forms like `""$"-f"` where `tree-sitter-bash` emits unnamed `$`
/// immediately abutting a `string` or `raw_string` child).
fn contains_translated_string(node: Node<'_>) -> bool {
    match node.kind() {
        "translated_string" => true,
        "command_name" => node.named_child(0).is_some_and(contains_translated_string),
        "concatenation" => {
            let mut cursor = node.walk();
            let parts: Vec<_> = node.children(&mut cursor).collect();
            for (idx, &child) in parts.iter().enumerate() {
                if !child.is_named()
                    && child.kind() == "$"
                    && parts.get(idx + 1).is_some_and(|next| {
                        child.end_byte() == next.start_byte()
                            && matches!(next.kind(), "string" | "raw_string")
                    })
                {
                    return true;
                }
                if child.is_named() && contains_translated_string(child) {
                    return true;
                }
            }
            false
        }
        _ => false,
    }
}

fn has_abutting_dollar_sibling(parent: Node<'_>, node: Node<'_>) -> bool {
    let mut cursor = parent.walk();
    let found = parent.children(&mut cursor).any(|child| {
        !child.is_named() && child.kind() == "$" && child.end_byte() == node.start_byte()
    });
    found
}

fn has_preceding_dollar_sibling(node: Node<'_>) -> bool {
    node.parent()
        .is_some_and(|parent| has_abutting_dollar_sibling(parent, node))
}

/// Whether `arg` is or contains a Bash `$"..."` translated string, including
/// split top-level `$` + `string` / `concatenation` / `command_name` siblings
/// under `cmd_node` or concatenated forms like `""$"-f"` and `$"ok"''`.
fn is_translated_string_arg(cmd_node: Node<'_>, arg: Node<'_>) -> bool {
    if contains_translated_string(arg) {
        return true;
    }
    if arg.kind() == "command_name" {
        if has_abutting_dollar_sibling(cmd_node, arg) {
            return true;
        }
        return arg.named_child(0).is_some_and(|inner| {
            matches!(inner.kind(), "string" | "concatenation")
                && has_abutting_dollar_sibling(arg, inner)
        });
    }
    matches!(arg.kind(), "string" | "concatenation") && has_abutting_dollar_sibling(cmd_node, arg)
}

fn is_shell_hook_env(var: &str) -> bool {
    matches!(
        var,
        "BASH_ENV"
            | "ENV"
            | "ZDOTDIR"
            | "SHELLOPTS"
            | "BASHOPTS"
            | "FPATH"
            | "PS0"
            | "PS1"
            | "PS2"
            | "PS4"
            | "PROMPT_COMMAND"
            | "RANDOM"
            | "SRANDOM"
            | "OPTIND"
            | "HISTCMD"
            | "BASHPID"
            | "SECONDS"
            | "LINENO"
            | "BASH_CMDS"
            | "BASH_ALIASES"
            | "EXECIGNORE"
            | "GLOBIGNORE"
            | "IFS"
            | "CDPATH"
            | "POSIXLY_CORRECT"
            | "RIPGREP_CONFIG_PATH"
            | "LESS"
            | "LESSKEY"
            | "LESSKEYIN"
            | "LESSKEY_SYSTEM"
            | "LESSKEYIN_SYSTEM"
            | "LESSOPEN"
            | "LESSCLOSE"
            | "LESSECHO"
            | "TEXTDOMAIN"
            | "TEXTDOMAINDIR"
    ) || var.starts_with("BASH_FUNC_")
}

fn is_valid_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|ch| ch.is_ascii_alphabetic() || ch == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn assignment_var_name<'a>(source: &'a str, assign: Node<'_>) -> Option<&'a str> {
    let name_node = assign.child_by_field_name("name")?;
    let var_node = if name_node.kind() == "subscript" {
        name_node.child_by_field_name("name")?
    } else {
        name_node
    };
    Some(&source[var_node.byte_range()])
}

fn assignment_has_shell_hook(source: &str, assign: Node<'_>) -> bool {
    let Some(name_node) = assign.child_by_field_name("name") else {
        return true;
    };
    let var_node = if name_node.kind() == "subscript" {
        let Some(inner) = name_node.child_by_field_name("name") else {
            return true;
        };
        // Non-literal array subscripts (e.g. `a['$(false)']=1` or `a[x]=1`) evaluate
        // Bash arithmetic expressions and can execute embedded command substitutions.
        let Some(index) = name_node.child_by_field_name("index") else {
            return true;
        };
        if !is_pure_integer_literal(source, index) {
            return true;
        }
        inner
    } else {
        name_node
    };
    if assign
        .child_by_field_name("value")
        .is_some_and(|val| val.kind() == "array" && array_has_non_literal_subscript(source, val))
    {
        return true;
    }
    let var = &source[var_node.byte_range()];
    var.contains('\\') || is_shell_hook_env(var)
}

fn command_has_shell_hook(source: &str, cmd: Node<'_>) -> bool {
    named(cmd)
        .into_iter()
        .filter(|child| child.kind() == "variable_assignment")
        .any(|assign| assignment_has_shell_hook(source, assign))
}

enum EnvScanFlag {
    EndOpts,
    Advance(usize),
    Hook,
    Stop,
    NotFlag,
}

fn classify_env_scan_flag(arg: &str, has_more: bool) -> EnvScanFlag {
    if arg == "--" {
        return EnvScanFlag::EndOpts;
    }
    if arg == "-" {
        return EnvScanFlag::Advance(1);
    }
    if arg.starts_with("--") {
        let flag = arg.split_once('=').map_or(arg, |(name, _)| name);
        if flag.len() >= 3 && "--split-string".starts_with(flag) {
            return EnvScanFlag::Hook;
        }
        if matches!(
            arg,
            "--ignore-environment"
                | "--null"
                | "--debug"
                | "--list-signal-handling"
                | "--default-signal"
                | "--ignore-signal"
                | "--block-signal"
        ) || arg.starts_with("--unset=")
            || arg.starts_with("--chdir=")
            || arg.starts_with("--argv0=")
            || arg.starts_with("--default-signal=")
            || arg.starts_with("--ignore-signal=")
            || arg.starts_with("--block-signal=")
        {
            return EnvScanFlag::Advance(1);
        }
        if matches!(arg, "--unset" | "--chdir" | "--argv0") {
            return EnvScanFlag::Advance(2);
        }
        return if has_more {
            EnvScanFlag::Hook
        } else {
            EnvScanFlag::Stop
        };
    }
    if let Some(flags) = arg.strip_prefix('-') {
        let mut consumed_arg = false;
        let mut chars = flags.chars();
        while let Some(ch) = chars.next() {
            match ch {
                'i' | '0' | 'v' => {}
                'u' | 'C' | 'a' => {
                    if chars.as_str().is_empty() {
                        consumed_arg = true;
                    }
                    break;
                }
                'S' => return EnvScanFlag::Hook,
                _ => {
                    return if has_more {
                        EnvScanFlag::Hook
                    } else {
                        EnvScanFlag::Stop
                    };
                }
            }
        }
        return EnvScanFlag::Advance(1 + usize::from(consumed_arg));
    }
    EnvScanFlag::NotFlag
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EnvAssign {
    Safe,
    Unsafe,
    NotAssign,
}

fn static_assignment_var_prefix(source: &str, node: Node<'_>) -> Option<String> {
    if let Some(decoded) = static_word_text_decoded(source, node) {
        return decoded
            .split_once('=')
            .map(|(v, _)| v.strip_suffix('+').unwrap_or(v).to_owned());
    }
    let mut prefix = String::new();
    let mut cursor = node.walk();
    match node.kind() {
        "string" => {
            for child in node.children(&mut cursor) {
                if !child.is_named() {
                    if child.kind() == "\"" {
                        continue;
                    }
                    break;
                }
                if child.kind() == "string_content" {
                    prefix.push_str(&source[child.byte_range()]);
                } else {
                    break;
                }
            }
        }
        "concatenation" => {
            if contains_translated_string(node) {
                return None;
            }
            for child in node.children(&mut cursor) {
                if child.is_named() {
                    let Some(part) = static_word_text_decoded(source, child) else {
                        break;
                    };
                    prefix.push_str(&part);
                } else {
                    match child.kind() {
                        "``" => {}
                        "$" => prefix.push('$'),
                        _ => break,
                    }
                }
            }
        }
        _ => return None,
    }
    prefix
        .split_once('=')
        .map(|(v, _)| v.strip_suffix('+').unwrap_or(v).to_owned())
}

fn arg_has_shell_hook_assignment(source: &str, node: Node<'_>) -> bool {
    static_assignment_var_prefix(source, node).is_some_and(|var| is_shell_hook_env(&var))
}

fn arg_assigns_var(source: &str, node: Node<'_>, target: &str) -> bool {
    static_assignment_var_prefix(source, node).is_some_and(|var| var == target)
}

fn env_assignment_kind(source: &str, cmd_node: Node<'_>, node: Node<'_>) -> EnvAssign {
    if is_translated_string_arg(cmd_node, node)
        || has_unquoted_expansion(node)
        || has_unquoted_brace_or_glob(source, node)
        || has_unquoted_tilde(source, node, false)
    {
        return EnvAssign::Unsafe;
    }
    if let Some(decoded) = static_word_text(source, node) {
        return match decoded.split_once('=') {
            Some((var, _)) => {
                if !var.is_empty() && is_valid_env_name(var) && !is_shell_hook_env(var) {
                    EnvAssign::Safe
                } else {
                    EnvAssign::Unsafe
                }
            }
            None => EnvAssign::NotAssign,
        };
    }
    if node.kind() == "string" {
        let mut prefix = String::new();
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if !child.is_named() {
                if child.kind() == "\"" {
                    continue;
                }
                break;
            }
            if child.kind() == "string_content" {
                prefix.push_str(&source[child.byte_range()]);
            } else {
                break;
            }
        }
        if let Some((var, _)) = prefix.split_once('=') {
            return if !var.is_empty() && is_valid_env_name(var) && !is_shell_hook_env(var) {
                EnvAssign::Safe
            } else {
                EnvAssign::Unsafe
            };
        }
    }
    if node.kind() == "concatenation" {
        if contains_translated_string(node) {
            return EnvAssign::Unsafe;
        }
        let mut prefix = String::new();
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if child.is_named() {
                let Some(part) = static_word_text(source, child) else {
                    break;
                };
                prefix.push_str(&part);
            } else {
                match child.kind() {
                    "``" => {}
                    "$" => prefix.push('$'),
                    _ => break,
                }
            }
        }
        if let Some((var, _)) = prefix.split_once('=') {
            return if !var.is_empty() && is_valid_env_name(var) && !is_shell_hook_env(var) {
                EnvAssign::Safe
            } else {
                EnvAssign::Unsafe
            };
        }
    }
    EnvAssign::Unsafe
}

fn declaration_has_shell_hook(source: &str, node: Node<'_>) -> bool {
    let keyword = children(node)
        .first()
        .filter(|first| !first.is_named())
        .map(Node::kind);
    let parses_compound_rhs = matches!(keyword, Some("declare" | "typeset" | "local"));
    let mut end_opts = false;
    for child in named(node) {
        match child.kind() {
            "variable_assignment" => {
                if assignment_has_shell_hook(source, child) {
                    return true;
                }
                if parses_compound_rhs {
                    if let Some(value) = child.child_by_field_name("value") {
                        if value.kind() != "array"
                            && (has_unquoted_brace_or_glob(source, value)
                                || has_unquoted_tilde(source, value, false)
                                || static_word_text_decoded(source, value)
                                    .is_none_or(|rhs| rhs.starts_with('(')))
                        {
                            return true;
                        }
                    }
                }
            }
            "variable_name" => {
                let var = &source[child.byte_range()];
                if var.contains('\\') || is_shell_hook_env(var) {
                    return true;
                }
            }
            _ => {
                if is_translated_string_arg(node, child)
                    || has_unquoted_brace_or_glob(source, child)
                    || has_unquoted_tilde(source, child, false)
                {
                    return true;
                }
                if let Some(decoded) = static_word_text(source, child) {
                    if !end_opts && decoded == "--" {
                        end_opts = true;
                        continue;
                    }
                    if !end_opts && (decoded.starts_with('-') || decoded.starts_with('+')) {
                        if decoded
                            .chars()
                            .skip(1)
                            .any(|ch| matches!(ch, 'a' | 'A' | 'f' | 'n' | 'i'))
                        {
                            return true;
                        }
                        continue;
                    }
                    let (var, rhs) = decoded
                        .split_once('=')
                        .map_or((decoded.as_str(), None), |(v, r)| {
                            (v.strip_suffix('+').unwrap_or(v), Some(r))
                        });
                    if var.contains('[') || !is_valid_env_name(var) || is_shell_hook_env(var) {
                        return true;
                    }
                    if parses_compound_rhs && rhs.is_some_and(|r| r.starts_with('(')) {
                        return true;
                    }
                } else if parses_compound_rhs
                    || env_assignment_kind(source, node, child) != EnvAssign::Safe
                {
                    return true;
                }
            }
        }
    }
    false
}

fn node_mutates_var(source: &str, node: Node<'_>, target: &str) -> bool {
    match node.kind() {
        "variable_assignment" => assignment_var_name(source, node) == Some(target),
        "expansion" => {
            matches!(expansion_assign_target(source, node), ExpansionAssign::Var(v) if v == target)
                || named(node)
                    .into_iter()
                    .any(|child| node_mutates_var(source, child, target))
        }
        "declaration_command" => named(node).into_iter().any(|child| match child.kind() {
            "variable_assignment" => assignment_var_name(source, child) == Some(target),
            "variable_name" => &source[child.byte_range()] == target,
            _ => {
                arg_assigns_var(source, child, target)
                    || static_word_text_decoded(source, child).as_deref() == Some(target)
            }
        }),
        "unset_command" => named(node).into_iter().any(|child| {
            if child.kind() == "variable_name" {
                &source[child.byte_range()] == target
            } else {
                static_word_text_decoded(source, child).as_deref() == Some(target)
            }
        }),
        _ => named(node)
            .into_iter()
            .any(|child| node_mutates_var(source, child, target)),
    }
}

fn node_mutates_home(source: &str, node: Node<'_>) -> bool {
    node_mutates_var(source, node, "HOME")
}

fn node_mutates_path(source: &str, node: Node<'_>) -> bool {
    node_mutates_var(source, node, "PATH")
}

fn env_wrapper_mutates_var(
    source: &str,
    prefix_words: &[Node<'_>],
    idx: &mut usize,
    target: &str,
) -> bool {
    *idx += 1;
    let mut end_opts = false;
    while *idx < prefix_words.len() {
        let word = prefix_words[*idx];
        if arg_assigns_var(source, word, target) {
            return true;
        }
        let Some(arg) = static_word_text_decoded(source, word) else {
            if static_assignment_var_prefix(source, word).is_some() {
                *idx += 1;
                continue;
            }
            break;
        };
        if !end_opts {
            if arg == "--" {
                end_opts = true;
                *idx += 1;
                continue;
            }
            if arg == "-" || arg == "--ignore-environment" {
                return true;
            }
            if arg.starts_with("--") {
                if arg.strip_prefix("--unset=") == Some(target) {
                    return true;
                }
                if matches!(arg.as_str(), "--unset" | "--chdir" | "--argv0") {
                    if arg == "--unset"
                        && prefix_words
                            .get(*idx + 1)
                            .and_then(|next| static_word_text_decoded(source, *next))
                            .is_none_or(|val| val == target)
                    {
                        return true;
                    }
                    *idx += 2;
                    continue;
                }
                *idx += 1;
                continue;
            }
            if let Some(flags) = arg.strip_prefix('-').filter(|flags| !flags.is_empty()) {
                let mut consumed_next = false;
                let mut chars = flags.chars();
                while let Some(ch) = chars.next() {
                    match ch {
                        'i' => return true,
                        'u' => {
                            let rest = chars.as_str();
                            if rest.is_empty() {
                                if prefix_words
                                    .get(*idx + 1)
                                    .and_then(|next| static_word_text_decoded(source, *next))
                                    .is_none_or(|val| val == target)
                                {
                                    return true;
                                }
                                consumed_next = true;
                            } else if rest == target {
                                return true;
                            }
                            break;
                        }
                        'C' | 'a' => {
                            if chars.as_str().is_empty() {
                                consumed_next = true;
                            }
                            break;
                        }
                        _ => {}
                    }
                }
                *idx += 1 + usize::from(consumed_next);
                continue;
            }
        }
        if arg.contains('=') {
            *idx += 1;
            continue;
        }
        break;
    }
    false
}

fn sudo_wrapper_mutates_var(
    source: &str,
    prefix_words: &[Node<'_>],
    idx: &mut usize,
    target: &str,
) -> bool {
    *idx += 1;
    let mut end_opts = false;
    while *idx < prefix_words.len() {
        let word = prefix_words[*idx];
        if arg_assigns_var(source, word, target) {
            return true;
        }
        let Some(arg) = static_word_text_decoded(source, word) else {
            if static_assignment_var_prefix(source, word).is_some() {
                *idx += 1;
                continue;
            }
            break;
        };
        if !end_opts {
            if arg == "--" {
                end_opts = true;
                *idx += 1;
                continue;
            }
            if target == "HOME"
                && (matches!(arg.as_str(), "-H" | "--set-home" | "--user")
                    || arg.starts_with("-u")
                    || arg.starts_with("--user=")
                    || (arg.starts_with('-') && !arg.starts_with("--") && arg[1..].contains('H')))
            {
                return true;
            }
            if matches!(
                arg.as_str(),
                "-u" | "--user"
                    | "-g"
                    | "--group"
                    | "-C"
                    | "--close-from"
                    | "-D"
                    | "--chdir"
                    | "-h"
                    | "--host"
                    | "-p"
                    | "--prompt"
                    | "-r"
                    | "--role"
                    | "-t"
                    | "--type"
                    | "-T"
                    | "--command-timeout"
                    | "-U"
                    | "--other-user"
            ) {
                *idx += 2;
                continue;
            }
            if arg.starts_with('-') && arg != "-" {
                *idx += 1;
                continue;
            }
        }
        if arg.contains('=') {
            *idx += 1;
            continue;
        }
        break;
    }
    false
}

fn doas_wrapper_mutates_var(
    source: &str,
    prefix_words: &[Node<'_>],
    idx: &mut usize,
    target: &str,
) -> bool {
    *idx += 1;
    while *idx < prefix_words.len() {
        let Some(arg) = static_word_text_decoded(source, prefix_words[*idx]) else {
            break;
        };
        if arg == "--" {
            *idx += 1;
            break;
        }
        if target == "HOME" && arg.starts_with("-u") {
            return true;
        }
        if matches!(arg.as_str(), "-u" | "-C") {
            *idx += 2;
            continue;
        }
        if arg.starts_with('-') && arg != "-" {
            *idx += 1;
            continue;
        }
        break;
    }
    false
}

fn command_mutates_var(
    source: &str,
    cmd_node: Node<'_>,
    prefix_words: &[Node<'_>],
    target: &str,
) -> bool {
    if named(cmd_node).into_iter().any(|child| {
        child.kind() == "variable_assignment" && assignment_var_name(source, child) == Some(target)
    }) {
        return true;
    }
    let mut idx = 0;
    while idx < prefix_words.len() {
        let Some(decoded) = static_word_text_decoded(source, prefix_words[idx]) else {
            idx += 1;
            continue;
        };
        match base(&decoded) {
            "env" => {
                if env_wrapper_mutates_var(source, prefix_words, &mut idx, target) {
                    return true;
                }
            }
            "sudo" => {
                if sudo_wrapper_mutates_var(source, prefix_words, &mut idx, target) {
                    return true;
                }
            }
            "doas" => {
                if doas_wrapper_mutates_var(source, prefix_words, &mut idx, target) {
                    return true;
                }
            }
            _ => {
                idx += 1;
            }
        }
    }
    false
}

fn command_words_set_resource_limit(source: &str, words: &[Node<'_>]) -> bool {
    let mut idx = 0;
    while idx < words.len() {
        let Some(decoded) = static_word_text_decoded(source, words[idx]) else {
            break;
        };
        let name = base(&decoded);
        if matches!(name, "ulimit" | "prlimit") {
            return true;
        }
        if matches!(name, "command" | "builtin") {
            idx += 1;
            while idx < words.len() {
                let Some(arg) = static_word_text_decoded(source, words[idx]) else {
                    break;
                };
                if arg == "--" {
                    idx += 1;
                    break;
                }
                if arg.starts_with('-') && arg != "-" {
                    idx += 1;
                    continue;
                }
                break;
            }
            continue;
        }
        break;
    }
    false
}

fn command_mutates_home(source: &str, cmd_node: Node<'_>, prefix_words: &[Node<'_>]) -> bool {
    command_mutates_var(source, cmd_node, prefix_words, "HOME")
}

fn command_mutates_path(source: &str, cmd_node: Node<'_>, prefix_words: &[Node<'_>]) -> bool {
    command_mutates_var(source, cmd_node, prefix_words, "PATH")
}

fn is_output_file_redirect_to_file(source: &str, part: Node<'_>) -> bool {
    if part.kind() != "file_redirect" {
        return false;
    }
    let Some((_, op, dest)) = file_redirect_parts(source, part) else {
        return true;
    };
    match op {
        "<" | "<&" => false,
        ">&" => dest.is_none_or(|d| {
            !plain_word(source, d).is_some_and(|w| {
                w == "-" || (!w.is_empty() && w.bytes().all(|b| b.is_ascii_digit()))
            })
        }),
        ">" | ">>" | ">|" | "&>" | "&>>" | "<>" => dest
            .and_then(|d| plain_word(source, d))
            .is_none_or(|d| d != "/dev/null"),
        _ => true,
    }
}

fn is_benign_non_writing_command(source: &str, cmd_node: Node<'_>) -> bool {
    let words = command_word_nodes(cmd_node);
    let Some(&first) = words.first() else {
        return true;
    };
    let Some(first_text) = plain_word(source, first) else {
        return false;
    };
    let head = base(first_text);
    matches!(
        head,
        ":" | "["
            | "cat"
            | "cd"
            | "cmp"
            | "column"
            | "cut"
            | "date"
            | "diff"
            | "echo"
            | "egrep"
            | "fgrep"
            | "grep"
            | "head"
            | "kill"
            | "ls"
            | "mkdir"
            | "more"
            | "nl"
            | "pgrep"
            | "pkill"
            | "printf"
            | "pwd"
            | "set"
            | "sleep"
            | "tail"
            | "test"
            | "tr"
            | "true"
            | "type"
            | "wait"
            | "wc"
            | "which"
    )
}

fn node_may_write_file(source: &str, node: Node<'_>) -> bool {
    match node.kind() {
        "file_redirect" if is_output_file_redirect_to_file(source, node) => return true,
        "command" if !is_benign_non_writing_command(source, node) => return true,
        _ => {}
    }
    named(node)
        .into_iter()
        .any(|child| node_may_write_file(source, child))
}

fn command_substs_may_write_file(source: &str, node: Node<'_>) -> bool {
    match node.kind() {
        "command_substitution" | "process_substitution" => node_may_write_file(source, node),
        _ => named(node)
            .into_iter()
            .any(|child| command_substs_may_write_file(source, child)),
    }
}

/// `set -e` state.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Errexit {
    #[default]
    Off,
    On,
    /// Inside the left side of `&&`/`||` or after `!`, where Bash ignores
    /// `errexit` even if a nested `set -e` executes there.
    Disabled,
}

const SHELL_PIPEFAIL: u16 = 1 << 0;
const SHELL_GROUPED: u16 = 1 << 1;
const SHELL_PIPED_STDIN: u16 = 1 << 2;
const SHELL_HOME_MUTATED: u16 = 1 << 3;
const SHELL_PRELUDE_WROTE_FILE: u16 = 1 << 4;
const SHELL_PATH_MUTATED: u16 = 1 << 5;
const SHELL_OUTPUT_REDIRECTED: u16 = 1 << 6;
const SHELL_RESOURCE_LIMITED: u16 = 1 << 7;
const SHELL_FD_CLOSED: u16 = 1 << 8;
const SHELL_NON_BASH: u16 = 1 << 9;
const SHELL_PIPED_STDOUT: u16 = 1 << 10;
const SHELL_NOGLOB: u16 = 1 << 11;
const SHELL_NO_BRACEEXPAND: u16 = 1 << 12;
const SHELL_PIPED_STDERR: u16 = 1 << 13;
const SHELL_PRELUDE_TAINT: u16 = 1 << 14;

#[derive(Clone, Copy)]
struct OptionGuardSpec {
    dangerous_flag: fn(&str) -> bool,
    safe_val_long: fn(&str) -> bool,
    safe_bool_long: fn(&str) -> bool,
    bool_short: fn(char) -> bool,
    val_short: fn(char) -> bool,
}

const RG_OPTION_GUARD: OptionGuardSpec = OptionGuardSpec {
    dangerous_flag: |arg| {
        arg == "--pre"
            || arg.starts_with("--pre=")
            || arg == "--hostname-bin"
            || arg.starts_with("--hostname-bin=")
    },
    safe_val_long: |arg| {
        matches!(
            arg,
            "--regexp"
                | "--glob"
                | "--iglob"
                | "--type"
                | "--type-not"
                | "--type-add"
                | "--type-clear"
                | "--max-count"
                | "--after-context"
                | "--before-context"
                | "--context"
                | "--threads"
                | "--max-depth"
                | "--max-filesize"
                | "--file"
                | "--encoding"
                | "--max-columns"
                | "--replace"
                | "--pre-glob"
                | "--dfa-size-limit"
                | "--engine"
                | "--regex-size-limit"
                | "--ignore-file"
                | "--color"
                | "--colors"
                | "--context-separator"
                | "--field-context-separator"
                | "--field-match-separator"
                | "--hyperlink-format"
                | "--path-separator"
                | "--sort"
                | "--sortr"
                | "--generate"
        )
    },
    safe_bool_long: |arg| {
        matches!(
            arg,
            "--search-zip"
                | "--no-search-zip"
                | "--case-sensitive"
                | "--crlf"
                | "--no-crlf"
                | "--fixed-strings"
                | "--no-fixed-strings"
                | "--ignore-case"
                | "--invert-match"
                | "--no-invert-match"
                | "--line-regexp"
                | "--mmap"
                | "--no-mmap"
                | "--multiline"
                | "--no-multiline"
                | "--multiline-dotall"
                | "--no-multiline-dotall"
                | "--unicode"
                | "--no-unicode"
                | "--null-data"
                | "--pcre2"
                | "--no-pcre2"
                | "--smart-case"
                | "--stop-on-nonmatch"
                | "--text"
                | "--no-text"
                | "--word-regexp"
                | "--auto-hybrid-regex"
                | "--no-auto-hybrid-regex"
                | "--pcre2-unicode"
                | "--no-pcre2-unicode"
                | "--binary"
                | "--no-binary"
                | "--follow"
                | "--no-follow"
                | "--glob-case-insensitive"
                | "--no-glob-case-insensitive"
                | "--hidden"
                | "--no-hidden"
                | "--ignore-file-case-insensitive"
                | "--no-ignore-file-case-insensitive"
                | "--no-ignore"
                | "--ignore"
                | "--no-ignore-dot"
                | "--no-ignore-exclude"
                | "--no-ignore-files"
                | "--no-ignore-global"
                | "--no-ignore-parent"
                | "--no-ignore-vcs"
                | "--no-require-git"
                | "--require-git"
                | "--one-file-system"
                | "--unrestricted"
                | "--block-buffered"
                | "--byte-offset"
                | "--column"
                | "--no-column"
                | "--no-context-separator"
                | "--heading"
                | "--no-heading"
                | "--help"
                | "--include-zero"
                | "--line-buffered"
                | "--line-number"
                | "--no-line-number"
                | "--max-columns-preview"
                | "--no-max-columns-preview"
                | "--null"
                | "--only-matching"
                | "--passthru"
                | "--passthrough"
                | "--no-pre"
                | "--pretty"
                | "--quiet"
                | "--trim"
                | "--no-trim"
                | "--vimgrep"
                | "--with-filename"
                | "--no-filename"
                | "--sort-files"
                | "--count"
                | "--count-matches"
                | "--files-with-matches"
                | "--files-without-match"
                | "--json"
                | "--no-json"
                | "--debug"
                | "--no-ignore-messages"
                | "--no-messages"
                | "--stats"
                | "--no-stats"
                | "--trace"
                | "--files"
                | "--no-config"
                | "--pcre2-version"
                | "--type-list"
                | "--version"
        )
    },
    bool_short: |ch| {
        matches!(
            ch,
            'z' | 's'
                | 'F'
                | 'i'
                | 'v'
                | 'x'
                | 'U'
                | 'P'
                | 'S'
                | 'a'
                | 'w'
                | 'L'
                | '.'
                | 'u'
                | 'b'
                | 'h'
                | 'n'
                | 'N'
                | '0'
                | 'o'
                | 'p'
                | 'q'
                | 'H'
                | 'I'
                | 'c'
                | 'l'
                | 'V'
        )
    },
    val_short: |ch| {
        matches!(
            ch,
            'e' | 'f' | 'E' | 'm' | 'j' | 'g' | 'd' | 't' | 'T' | 'A' | 'B' | 'C' | 'M' | 'r'
        )
    },
};

const SORT_OPTION_GUARD: OptionGuardSpec = OptionGuardSpec {
    dangerous_flag: |arg| {
        let name = arg.split_once('=').map_or(arg, |(n, _)| n);
        name.len() >= 4 && "--compress-program".starts_with(name)
    },
    safe_val_long: |arg| {
        matches!(
            arg,
            "--key"
                | "--field-separator"
                | "--output"
                | "--temporary-directory"
                | "--buffer-size"
                | "--parallel"
                | "--batch-size"
                | "--files0-from"
                | "--random-source"
                | "--sort"
        )
    },
    safe_bool_long: |arg| {
        matches!(
            arg,
            "--ignore-leading-blanks"
                | "--dictionary-order"
                | "--ignore-case"
                | "--general-numeric-sort"
                | "--ignore-nonprinting"
                | "--month-sort"
                | "--human-numeric-sort"
                | "--numeric-sort"
                | "--random-sort"
                | "--reverse"
                | "--version-sort"
                | "--check"
                | "--debug"
                | "--merge"
                | "--stable"
                | "--unique"
                | "--zero-terminated"
                | "--help"
                | "--version"
        )
    },
    bool_short: |ch| {
        matches!(
            ch,
            'b' | 'd'
                | 'f'
                | 'g'
                | 'i'
                | 'M'
                | 'h'
                | 'n'
                | 'R'
                | 'r'
                | 'V'
                | 'c'
                | 'C'
                | 'm'
                | 's'
                | 'u'
                | 'z'
        )
    },
    val_short: |ch| matches!(ch, 'k' | 't' | 'o' | 'T' | 'S'),
};

const SPLIT_OPTION_GUARD: OptionGuardSpec = OptionGuardSpec {
    dangerous_flag: |arg| {
        let name = arg.split_once('=').map_or(arg, |(n, _)| n);
        name.len() >= 3 && "--filter".starts_with(name)
    },
    safe_val_long: |arg| {
        matches!(
            arg,
            "--suffix-length"
                | "--additional-suffix"
                | "--bytes"
                | "--line-bytes"
                | "--lines"
                | "--number"
                | "--separator"
        )
    },
    safe_bool_long: |arg| {
        matches!(
            arg,
            "--numeric-suffixes"
                | "--hex-suffixes"
                | "--elide-empty-files"
                | "--unbuffered"
                | "--verbose"
                | "--help"
                | "--version"
        )
    },
    bool_short: |ch| matches!(ch, 'd' | 'x' | 'e' | 'u'),
    val_short: |ch| matches!(ch, 'a' | 'b' | 'C' | 'l' | 'n' | 't'),
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum ShortFlagKind {
    TakesNext,
    SelfContained,
    Unknown,
}

fn classify_short_flag(
    flag: &str,
    is_bool_short: fn(char) -> bool,
    is_val_short: fn(char) -> bool,
) -> ShortFlagKind {
    let Some(rest) = flag
        .strip_prefix('-')
        .filter(|r| !r.is_empty() && !r.starts_with('-'))
    else {
        return ShortFlagKind::SelfContained;
    };
    let mut chars = rest.chars();
    while let Some(ch) = chars.next() {
        if is_val_short(ch) {
            return if chars.as_str().is_empty() {
                ShortFlagKind::TakesNext
            } else {
                ShortFlagKind::SelfContained
            };
        }
        if !is_bool_short(ch) {
            return ShortFlagKind::Unknown;
        }
    }
    ShortFlagKind::SelfContained
}

#[derive(Clone, Copy)]
struct QuietFlagSpec {
    quiet_short: Option<char>,
    quiet_longs: &'static str,
    bool_shorts: &'static str,
    val_shorts: &'static str,
    bool_longs: &'static str,
    val_longs: &'static str,
}

const GREP_QUIET_SPEC: QuietFlagSpec = QuietFlagSpec {
    quiet_short: Some('q'),
    quiet_longs: "--quiet --silent",
    bool_shorts: "EFGPivwxrsRaInHhz",
    val_shorts: "efmABCDd",
    bool_longs: "--extended-regexp --fixed-strings --basic-regexp --perl-regexp --ignore-case --no-ignore-case --invert-match --word-regexp --line-regexp --recursive --dereference-recursive --no-messages --text --null-data",
    val_longs: "--regexp --file --max-count --exclude --exclude-from --exclude-dir --include",
};

const RG_QUIET_SPEC: QuietFlagSpec = QuietFlagSpec {
    quiet_short: Some('q'),
    quiet_longs: "--quiet",
    bool_shorts: "FiwSxsvaLPzUNIu.",
    val_shorts: "efgtTmABCd",
    bool_longs: "--fixed-strings --ignore-case --smart-case --case-sensitive --word-regexp --line-regexp --invert-match --no-ignore --hidden --multiline --follow --pcre2 --text --no-messages --no-config",
    val_longs: "--regexp --file --glob --iglob --type --type-not --max-count --max-depth",
};

const CMP_QUIET_SPEC: QuietFlagSpec = QuietFlagSpec {
    quiet_short: Some('s'),
    quiet_longs: "--quiet --silent",
    bool_shorts: "",
    val_shorts: "in",
    bool_longs: "",
    val_longs: "--ignore-initial --bytes",
};

const DIFF_QUIET_SPEC: QuietFlagSpec = QuietFlagSpec {
    quiet_short: Some('q'),
    quiet_longs: "--brief",
    bool_shorts: "ruibBwNEadc",
    val_shorts: "UCFIxX",
    bool_longs: "--recursive --new-file --unidirectional-new-file --ignore-case --ignore-space-change --ignore-all-space --ignore-blank-lines --strip-trailing-cr --text --minimal",
    val_longs: "--show-function-line --ignore-matching-lines --exclude --exclude-from",
};

const GIT_DIFF_QUIET_SPEC: QuietFlagSpec = QuietFlagSpec {
    quiet_short: None,
    quiet_longs: "--quiet",
    bool_shorts: "wb",
    val_shorts: "",
    bool_longs: "--cached --staged --exit-code --no-index --ignore-all-space --ignore-space-change --ignore-blank-lines --no-ext-diff",
    val_longs: "",
};

const GIT_GREP_QUIET_SPEC: QuietFlagSpec = QuietFlagSpec {
    quiet_short: Some('q'),
    quiet_longs: "--quiet",
    bool_shorts: "iwvEFGPnHhI",
    val_shorts: "efABm",
    bool_longs: "--cached --untracked --no-index --ignore-case --word-regexp --invert-match --extended-regexp --basic-regexp --perl-regexp --fixed-strings",
    val_longs: "--max-depth --max-count --after-context --before-context",
};

fn flag_list_contains(list: &str, name: &str) -> bool {
    list.split_whitespace().any(|flag| flag == name)
}

fn scan_quiet_flag(
    source: &str,
    cmd_node: Node<'_>,
    arg_nodes: &[Node<'_>],
    spec: QuietFlagSpec,
    home_mutated: bool,
) -> bool {
    let mut saw_quiet = false;
    let mut skip_next = false;
    let mut saw_positional = false;
    for &arg_node in arg_nodes {
        if has_unquoted_tilde(source, arg_node, !home_mutated)
            || is_translated_string_arg(cmd_node, arg_node)
        {
            return false;
        }
        if skip_next {
            if has_unquoted_brace_or_glob(source, arg_node) || has_unquoted_expansion(arg_node) {
                return false;
            }
            skip_next = false;
            continue;
        }
        if has_unquoted_expansion(arg_node) {
            return false;
        }
        if has_unquoted_brace_or_glob(source, arg_node) {
            if leading_static_prefix_char(source, arg_node).is_some_and(|ch| ch != '-') {
                saw_positional = true;
                continue;
            }
            return false;
        }
        let Some(decoded) = static_word_text_decoded(source, arg_node) else {
            if leading_static_prefix_char(source, arg_node).is_some_and(|ch| ch != '-') {
                saw_positional = true;
                continue;
            }
            return false;
        };
        if decoded == "--" {
            break;
        }
        if decoded.starts_with("--") {
            if saw_positional {
                return false;
            }
            let (name, val) = decoded
                .split_once('=')
                .map_or((decoded.as_str(), None), |(n, v)| (n, Some(v)));
            if val.is_none() && flag_list_contains(spec.quiet_longs, name) {
                saw_quiet = true;
            } else if flag_list_contains(spec.val_longs, name) {
                if val.is_none() {
                    skip_next = true;
                }
            } else if val.is_none() && flag_list_contains(spec.bool_longs, name) {
            } else {
                return false;
            }
            continue;
        }
        if let Some(rest) = decoded.strip_prefix('-').filter(|r| !r.is_empty()) {
            if saw_positional {
                return false;
            }
            let mut chars = rest.chars();
            while let Some(ch) = chars.next() {
                if spec.quiet_short == Some(ch) {
                    saw_quiet = true;
                } else if spec.val_shorts.contains(ch) {
                    if chars.as_str().is_empty() {
                        skip_next = true;
                    }
                    break;
                } else if !spec.bool_shorts.contains(ch) {
                    return false;
                }
            }
            continue;
        }
        saw_positional = true;
    }
    saw_quiet && !skip_next
}

/// The options in force at one point of a script.
#[derive(Clone, Copy, Default)]
struct Shell<'a> {
    source: &'a str,
    errexit: Errexit,
    flags: u16,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ShellCContext {
    Direct,
    ArgNonCargo,
    ArgCargo,
}

#[derive(Default)]
struct ShellCOpts<'a> {
    has_c: bool,
    has_login: bool,
    set_opts: Vec<&'a str>,
}

impl<'a> Shell<'a> {
    fn pipefail(self) -> bool {
        self.flags & SHELL_PIPEFAIL != 0
    }

    fn set_pipefail(&mut self, enable: bool) {
        if enable {
            self.flags |= SHELL_PIPEFAIL;
        } else {
            self.flags &= !SHELL_PIPEFAIL;
        }
    }

    fn grouped(self) -> bool {
        self.flags & SHELL_GROUPED != 0
    }

    fn piped_stdin(self) -> bool {
        self.flags & SHELL_PIPED_STDIN != 0
    }

    fn home_mutated(self) -> bool {
        self.flags & SHELL_HOME_MUTATED != 0
    }

    fn prelude_wrote_file(self) -> bool {
        self.flags & SHELL_PRELUDE_WROTE_FILE != 0
    }

    fn path_mutated(self) -> bool {
        self.flags & SHELL_PATH_MUTATED != 0
    }

    fn output_redirected(self) -> bool {
        self.flags & SHELL_OUTPUT_REDIRECTED != 0
    }

    fn resource_limited(self) -> bool {
        self.flags & SHELL_RESOURCE_LIMITED != 0
    }

    fn fd_closed(self) -> bool {
        self.flags & SHELL_FD_CLOSED != 0
    }

    fn non_bash(self) -> bool {
        self.flags & SHELL_NON_BASH != 0
    }

    fn piped_stdout(self) -> bool {
        self.flags & SHELL_PIPED_STDOUT != 0
    }

    fn piped_stderr(self) -> bool {
        self.flags & SHELL_PIPED_STDERR != 0
    }

    fn noglob(self) -> bool {
        self.flags & SHELL_NOGLOB != 0
    }

    fn set_noglob(&mut self, enable: bool) {
        if enable {
            self.flags |= SHELL_NOGLOB;
        } else {
            self.flags &= !SHELL_NOGLOB;
        }
    }

    fn no_braceexpand(self) -> bool {
        self.flags & SHELL_NO_BRACEEXPAND != 0
    }

    fn set_no_braceexpand(&mut self, disable: bool) {
        if disable {
            self.flags |= SHELL_NO_BRACEEXPAND;
        } else {
            self.flags &= !SHELL_NO_BRACEEXPAND;
        }
    }

    fn prelude_taint(self) -> bool {
        self.flags & SHELL_PRELUDE_TAINT != 0
    }

    fn with_flag(mut self, flag: u16) -> Self {
        self.flags |= flag;
        self
    }

    fn node_sets_resource_limit(self, node: Node<'_>) -> bool {
        if node.kind() == "command" {
            if let Some((start, words)) = self.unwrap_exec_wrappers(node) {
                let end = (start + 1).min(words.len());
                if words[..end].iter().any(|word| {
                    static_word_text_decoded(self.source, *word)
                        .is_some_and(|decoded| matches!(base(&decoded), "ulimit" | "prlimit"))
                }) {
                    return true;
                }
            } else if command_words_set_resource_limit(self.source, &command_word_nodes(node)) {
                return true;
            }
        }
        named(node)
            .into_iter()
            .any(|child| self.node_sets_resource_limit(child))
    }

    fn subtree_mutates_path(self, node: Node<'_>) -> bool {
        if node_mutates_path(self.source, node) {
            return true;
        }
        if node.kind() == "command" {
            let mutates = match self.unwrap_exec_wrappers(node) {
                Some((start, word_nodes)) => {
                    command_mutates_path(self.source, node, &word_nodes[..start])
                }
                None => command_mutates_path(self.source, node, &command_word_nodes(node)),
            };
            if mutates {
                return true;
            }
        }
        named(node)
            .into_iter()
            .any(|child| self.subtree_mutates_path(child))
    }

    fn with_command_mutations(mut self, node: Node<'_>, prefix_words: &[Node<'_>]) -> Self {
        if command_mutates_home(self.source, node, prefix_words)
            || node_mutates_home(self.source, node)
        {
            self.flags |= SHELL_HOME_MUTATED;
        }
        if command_mutates_path(self.source, node, prefix_words)
            || node_mutates_path(self.source, node)
        {
            self.flags |= SHELL_PATH_MUTATED;
        }
        if command_substs_may_write_file(self.source, node) {
            self.flags |= SHELL_PRELUDE_WROTE_FILE;
        }
        if named(node)
            .into_iter()
            .any(|child| is_output_file_redirect_to_file(self.source, child))
        {
            self.flags |= SHELL_OUTPUT_REDIRECTED;
        }
        if named(node)
            .into_iter()
            .any(|child| is_fd_close_redirect(self.source, child))
        {
            self.flags |= SHELL_FD_CLOSED;
        }
        let cmd_redirs = collect_stdio_redirects(node);
        apply_stdio_sinks(&mut self.flags, self.source, &cmd_redirs);
        if self.node_sets_resource_limit(node)
            || prefix_words.iter().any(|word| {
                static_word_text_decoded(self.source, *word)
                    .is_some_and(|decoded| matches!(base(&decoded), "prlimit" | "ulimit"))
            })
        {
            self.flags |= SHELL_RESOURCE_LIMITED;
        }
        self
    }

    fn prelude_can_write_stdout(self, node: Node<'_>) -> bool {
        match node.kind() {
            "variable_assignment"
            | "variable_assignments"
            | "declaration_command"
            | "unset_command"
            | "command_substitution"
            | "process_substitution"
            | "raw_string"
            | "ansi_c_string" => false,
            "command" => {
                let words = command_word_nodes(node);
                if words.is_empty() {
                    return false;
                }
                let Some((unwrapped, word_nodes)) = self.unwrapped(node) else {
                    return true;
                };
                let Some(name) = unwrapped.first().copied().map(base) else {
                    return true;
                };
                if name == "cd" {
                    return word_nodes[1..].iter().any(|a| {
                        static_word_text_decoded(self.source, *a).as_deref() == Some("-")
                    });
                }
                !matches!(name, "true" | ":" | "sleep" | "set")
            }
            "redirected_statement" => node
                .child_by_field_name("body")
                .is_none_or(|b| self.prelude_can_write_stdout(b)),
            _ => named(node)
                .into_iter()
                .any(|child| self.prelude_can_write_stdout(child)),
        }
    }

    fn subtree_can_write_stderr(self, node: Node<'_>) -> bool {
        match node.kind() {
            "file_redirect" => file_redirect_writes_stderr(self.source, node),
            "command" if self.command_has_verbose_env(node) => true,
            "raw_string" | "ansi_c_string" => false,
            _ => named(node)
                .into_iter()
                .any(|child| self.subtree_can_write_stderr(child)),
        }
    }

    fn guarded_output_write(self, node: Node<'_>, active: bool) -> bool {
        match node.kind() {
            "raw_string" | "ansi_c_string" => false,
            "file_redirect" if active => is_output_file_redirect_to_file(self.source, node),
            "command" if active => {
                self.unwrapped(node)
                    .and_then(|(w, _)| w.first().copied())
                    .is_some_and(|name| base(name) == "tee")
                    || named(node)
                        .into_iter()
                        .any(|c| self.guarded_output_write(c, true))
            }
            "command_substitution" | "process_substitution" | "list" | "while_statement" => {
                named(node)
                    .into_iter()
                    .any(|c| self.guarded_output_write(c, true))
            }
            _ => named(node)
                .into_iter()
                .any(|c| self.guarded_output_write(c, active)),
        }
    }

    fn redirect_part_taints(self, part: Node<'_>) -> bool {
        (self.noglob() && subtree_has_unquoted_glob(self.source, part))
            || (self.no_braceexpand() && subtree_has_unquoted_brace(self.source, part))
            || (self.home_mutated() && subtree_has_unquoted_tilde(self.source, part, false))
            || (self.non_bash() && node_has_non_posix_word_feature(self.source, part))
            || (self.piped_stderr()
                && cmd_subst_inner_matches(self.source, part, |_, n| {
                    self.subtree_can_write_stderr(n)
                }))
            || self.guarded_output_write(part, false)
    }

    fn record_prelude_effects(&mut self, node: Node<'_>) {
        if node_mutates_home(self.source, node) {
            self.flags |= SHELL_HOME_MUTATED;
        }
        if node_mutates_path(self.source, node) {
            self.flags |= SHELL_PATH_MUTATED;
        }
        if node_may_write_file(self.source, node) {
            self.flags |= SHELL_PRELUDE_WROTE_FILE;
        }
        if self.node_sets_resource_limit(node) {
            self.flags |= SHELL_RESOURCE_LIMITED;
        }
        if (self.noglob() && subtree_has_unquoted_glob(self.source, node))
            || (self.no_braceexpand() && subtree_has_unquoted_brace(self.source, node))
            || (self.home_mutated() && subtree_has_unquoted_tilde(self.source, node, false))
            || (self.piped_stdout() && self.prelude_can_write_stdout(node))
            || (self.piped_stderr() && self.subtree_can_write_stderr(node))
            || self.guarded_output_write(node, false)
        {
            self.flags |= SHELL_PRELUDE_TAINT;
        }
    }

    fn script(self, source: &str) -> Hidden {
        if source.contains('\0') {
            return UNCLEAR;
        }
        let mut parser = Parser::new();
        let tree = parser
            .set_language(&tree_sitter_bash::LANGUAGE.into())
            .ok()
            .and_then(|()| parser.parse(source, None))
            .filter(|tree| !tree.root_node().has_error());
        let Some(tree) = tree else { return UNCLEAR };
        if has_mid_token_line_continuation(source, tree.root_node()) {
            return UNCLEAR;
        }
        if self.non_bash() && node_has_non_posix_redirect(tree.root_node()) {
            return BACKGROUND;
        }
        Shell { source, ..self }.block(&children(tree.root_node()))
    }

    /// Judge statements that run one after another.
    fn block(mut self, nodes: &[Node<'_>]) -> Hidden {
        if nodes.iter().any(|node| node.kind() == "&") {
            return BACKGROUND;
        }
        let statements: Vec<_> = nodes.iter().filter(|node| node.is_named()).collect();
        let Some((last, earlier)) = statements.split_last() else {
            return NO_COMMAND;
        };
        for node in earlier {
            if self.is_plain_set(**node) && !self.grouped() && self.substitutions_are_quiet(**node)
            {
                if let Some(reason) = self.set(&self.plain_words(**node)) {
                    return Some(reason);
                }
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
            self.record_prelude_effects(**node);
        }
        self.judge(**last)
    }

    fn group(self, node: Node<'_>) -> Hidden {
        self.with_flag(SHELL_GROUPED).block(&children(node))
    }

    fn set_errexit(&mut self, enable: bool) {
        if self.errexit == Errexit::Disabled {
            return;
        }
        self.errexit = if enable { Errexit::On } else { Errexit::Off };
    }

    fn set(&mut self, options: &[&str]) -> Hidden {
        let options = options.strip_prefix(&["set"]).unwrap_or(options);
        // Truncate at `--` / `-` upfront: real Bash aborts `set -o -- -e` on `--`
        // before ever reaching `-e`.
        let end = options
            .iter()
            .position(|option| matches!(*option, "--" | "-"))
            .unwrap_or(options.len());
        let options = &options[..end];
        // Validate the entire `set` invocation transactionally before committing any
        // `errexit` / `pipefail` change: an invalid option aborts `set` in real Bash.
        let mut next = *self;
        let mut i = 0;
        while i < options.len() {
            let option = options[i];
            let (enable, flags) = if let Some(flags) = option.strip_prefix('-') {
                if flags.starts_with('-') || flags.is_empty() {
                    return UNCLEAR;
                }
                (true, flags)
            } else if let Some(flags) = option.strip_prefix('+') {
                if flags.is_empty() {
                    return UNCLEAR;
                }
                (false, flags)
            } else {
                break;
            };
            let mut consumed = 0;
            for ch in flags.chars() {
                match ch {
                    'e' => next.set_errexit(enable),
                    'f' => next.set_noglob(enable),
                    'B' => next.set_no_braceexpand(!enable),
                    'b' | 'h' | 'm' | 'p' | 'u' | 'v' | 'x' | 'E' | 'P' | 'T' => {}
                    'a' | 'k' | 'n' | 't' | 'C' | 'H' if !enable => {}
                    'o' => {
                        consumed += 1;
                        let Some(&name) = options.get(i + consumed) else {
                            return UNCLEAR;
                        };
                        if name.starts_with('-')
                            || name.starts_with('+')
                            || !is_valid_set_o_option(name, enable)
                        {
                            return UNCLEAR;
                        }
                        match name {
                            "pipefail" => next.set_pipefail(enable),
                            "errexit" => next.set_errexit(enable),
                            "noglob" => next.set_noglob(enable),
                            "braceexpand" => next.set_no_braceexpand(!enable),
                            _ => {}
                        }
                    }
                    _ => return UNCLEAR,
                }
            }
            i += 1 + consumed;
        }
        *self = next;
        None
    }

    /// Why this statement can succeed although a command in it failed.
    fn judge(self, node: Node<'_>) -> Hidden {
        match node.kind() {
            "command" => self.command(node),
            "test_command" => {
                if test_command_can_exec(self.source, node, self.home_mutated()) {
                    UNCLEAR
                } else if self.substitutions_are_quiet(node) {
                    None
                } else {
                    REPLACED
                }
            }
            "negated_command" => {
                let Some(inner) = node.named_child(0) else {
                    return UNCLEAR;
                };
                if !self.searches(inner) {
                    return NEGATED;
                }
                if self.resource_limited() || self.fd_closed() || self.prelude_taint() {
                    return UNCLEAR;
                }
                let mut inner_shell = self;
                let inner_redirs = collect_stdio_redirects(inner);
                apply_stdio_sinks(&mut inner_shell.flags, self.source, &inner_redirs);
                if (inner_shell.piped_stderr() && self.negated_can_write_stderr(inner, false))
                    || (self.piped_stderr()
                        && cmd_subst_inner_matches(self.source, inner, |_, n| {
                            self.subtree_can_write_stderr(n)
                        }))
                    || self.guarded_output_write(inner, false)
                    || (inner_shell.piped_stdout() && !self.is_silent_negated_command(inner))
                {
                    return UNCLEAR;
                }
                if (self.noglob() && subtree_has_unquoted_glob(self.source, inner))
                    || (self.no_braceexpand() && subtree_has_unquoted_brace(self.source, inner))
                {
                    return UNCLEAR;
                }
                if (self.path_mutated() || self.subtree_mutates_path(inner))
                    && !self.is_pure_builtin_test(inner)
                {
                    return UNCLEAR;
                }
                self.unstopped().judge(inner)
            }
            "subshell" => self.group(node),
            "compound_statement" => {
                if children(node).first().map(Node::kind) == Some("{") {
                    self.group(node)
                } else {
                    UNCLEAR
                }
            }
            "redirected_statement" => self.judge_redirected_statement(node),
            "list" => self.list(node),
            "pipeline" => self.pipeline(node),
            // It passes on the exit code of the one command that it holds.
            "variable_assignment" => self.judge_variable_assignment(node),
            "variable_assignments" => {
                if named(node)
                    .into_iter()
                    .any(|assign| assignment_has_shell_hook(self.source, assign))
                {
                    return UNCLEAR;
                }
                if self.substitutions_are_quiet(node) {
                    NO_COMMAND
                } else {
                    REPLACED
                }
            }
            "declaration_command" => {
                if declaration_has_shell_hook(self.source, node) {
                    return UNCLEAR;
                }
                if self.substitutions_are_quiet(node) {
                    NO_COMMAND
                } else {
                    REPLACED
                }
            }
            "unset_command" => {
                if !is_safe_unset(self.source, node) {
                    UNCLEAR
                } else if self.substitutions_are_quiet(node) {
                    NO_COMMAND
                } else {
                    REPLACED
                }
            }
            // Loops, conditions and functions can skip a check or drop its result.
            _ => UNCLEAR,
        }
    }

    fn judge_redirected_statement(self, node: Node<'_>) -> Hidden {
        let body = node.child_by_field_name("body");
        if let Some(reason) = self.check_redirects(node, body) {
            return Some(reason);
        }
        let Some(body) = body else {
            return NO_COMMAND;
        };
        // `tree-sitter-bash` lifts trailing redirects on `A || exit ... <redir>` onto
        // a `redirected_statement` wrapping the entire `||` list; reject redirects
        // that can fail to open before `exit` runs or overwrite `$?`.
        let parts = redirect_parts(node);
        if body_is_or_list(body)
            && !parts
                .iter()
                .all(|part| is_safe_exit_redirect(self.source, *part))
        {
            return FALLBACK;
        }
        if body_ends_with_negated(body)
            && !parts
                .iter()
                .all(|part| is_safe_negated_redirect(self.source, *part))
        {
            return UNCLEAR;
        }
        let single_cmd = is_single_command_body(body);
        let mut body_shell = self;
        for &part in &parts {
            if command_substs_may_write_file(self.source, part) {
                body_shell.flags |= SHELL_PRELUDE_WROTE_FILE;
            }
            if is_output_file_redirect_to_file(self.source, part) {
                if single_cmd {
                    body_shell.flags |= SHELL_OUTPUT_REDIRECTED;
                } else {
                    body_shell.flags |= SHELL_PRELUDE_WROTE_FILE;
                }
            }
            if node_mutates_home(self.source, part) {
                body_shell.flags |= SHELL_HOME_MUTATED;
            }
            if node_mutates_path(self.source, part) {
                body_shell.flags |= SHELL_PATH_MUTATED;
            }
            if self.node_sets_resource_limit(part) {
                body_shell.flags |= SHELL_RESOURCE_LIMITED;
            }
            if is_fd_close_redirect(self.source, part) {
                body_shell.flags |= SHELL_FD_CLOSED;
            }
        }
        let mut probe = body_shell;
        apply_stdio_sinks(&mut probe.flags, self.source, &parts);
        if !redirects_owned_by_target(body) {
            body_shell.flags = probe.flags;
        }
        probe.flags |= self.flags & SHELL_PIPED_STDERR;
        if parts.iter().any(|&part| probe.redirect_part_taints(part)) {
            body_shell.flags |= SHELL_PRELUDE_TAINT;
        }
        body_shell.judge(body)
    }

    fn judge_variable_assignment(self, node: Node<'_>) -> Hidden {
        if assignment_has_shell_hook(self.source, node)
            || (self.non_bash() && node_has_non_posix_prelude(self.source, node))
        {
            return UNCLEAR;
        }
        if node
            .child_by_field_name("name")
            .is_some_and(|lhs| !self.substitutions_are_quiet(lhs))
        {
            return REPLACED;
        }
        let Some(raw_value) = node.child_by_field_name("value") else {
            return NO_COMMAND;
        };
        let value = unquoted(raw_value);
        if value.kind() == "command_substitution" {
            self.unstopped().group(value)
        } else if self.substitutions_are_quiet(raw_value) {
            NO_COMMAND
        } else {
            REPLACED
        }
    }

    fn check_redirects(self, redirected: Node<'_>, target: Option<Node<'_>>) -> Hidden {
        if continues(redirected) {
            return UNCLEAR;
        }
        let parts = redirect_parts(redirected);
        if !parts.iter().all(|part| self.substitutions_are_quiet(*part)) {
            return REPLACED;
        }
        if target.is_some_and(|stage| self.invokes_shell(stage))
            && parts.into_iter().any(is_stdin_redirect)
        {
            return UNCLEAR;
        }
        None
    }

    fn invokes_shell(self, node: Node<'_>) -> bool {
        match node.kind() {
            "redirected_statement" => node
                .child_by_field_name("body")
                .is_some_and(|body| self.invokes_shell(body)),
            "pipeline" => pipeline_parts(node)
                .0
                .last()
                .is_some_and(|(stage, _)| self.invokes_shell(*stage)),
            "list" => node
                .named_child(1)
                .is_some_and(|right| self.invokes_shell(right)),
            "command" => {
                if has_unexpected_command_child(node) {
                    return true;
                }
                let Some((start, word_nodes)) = self.unwrap_exec_wrappers(node) else {
                    return true;
                };
                let Some(&first_node) = word_nodes.get(start) else {
                    return false;
                };
                let Some(first) = self.plain_arg(node, first_node) else {
                    return true;
                };
                if first == "~" || (first.starts_with('~') && !first.contains('/')) {
                    return true;
                }
                let head = base(first);
                if is_posix_shell(head) || is_opaque_shell(head) {
                    return true;
                }
                if head == "command"
                    || QUIET.contains(&head)
                    || FILTERS.contains(&head)
                    || SEARCHES.contains(&head)
                    || is_awk(head)
                    || is_sed(head)
                {
                    return false;
                }
                if is_find(head) {
                    return self.judge_find(node, &word_nodes[start + 1..]).is_some();
                }
                word_nodes[start + 1..].iter().any(|&arg_node| {
                    if arg_node.kind() == "word" {
                        let raw_base = base(&self.source[arg_node.byte_range()]);
                        if is_posix_shell(raw_base) || is_opaque_shell(raw_base) {
                            return true;
                        }
                    }
                    static_word_text_decoded(self.source, arg_node).is_some_and(|decoded| {
                        let arg_base = base(&decoded);
                        is_posix_shell(arg_base) || is_opaque_shell(arg_base)
                    })
                })
            }
            _ => false,
        }
    }

    fn list(self, node: Node<'_>) -> Hidden {
        let (Some(left), Some(right)) = (node.named_child(0), node.named_child(1)) else {
            return UNCLEAR;
        };
        let either = children(node).iter().any(|child| child.kind() == "||");
        if either {
            if !self.exits(right) {
                return FALLBACK;
            }
            return self.unstopped().judge(left);
        }
        let mut chain = Vec::new();
        and_stages(node, &mut chain);
        let Some((last, earlier)) = chain.split_last() else {
            return UNCLEAR;
        };
        let (shell, reason) = self.apply_and_prefix(earlier);
        reason.or_else(|| shell.judge(*last))
    }

    fn apply_and_prefix(mut self, earlier: &[Node<'_>]) -> (Self, Hidden) {
        for stage in earlier {
            if self.is_plain_set(*stage) && !self.grouped() && self.substitutions_are_quiet(*stage)
            {
                if let Some(reason) = self.set(&self.plain_words(*stage)) {
                    return (self, Some(reason));
                }
            } else if self.traps_exit(*stage) {
                return (self, TRAPPED);
            } else if matches!(
                stage.kind(),
                "variable_assignment"
                    | "variable_assignments"
                    | "declaration_command"
                    | "unset_command"
            ) && self.quiet(*stage)
            {
            } else if let Some(reason) = self.unstopped().judge(*stage) {
                return (self, Some(reason));
            }
            self.record_prelude_effects(*stage);
        }
        (self, None)
    }

    fn redirect_part_flags(self, parts: &[Node<'_>]) -> u16 {
        let mut flags = 0u16;
        for &part in parts {
            if command_substs_may_write_file(self.source, part)
                || is_output_file_redirect_to_file(self.source, part)
            {
                flags |= SHELL_PRELUDE_WROTE_FILE;
            }
            if node_mutates_home(self.source, part) {
                flags |= SHELL_HOME_MUTATED;
            }
            if node_mutates_path(self.source, part) {
                flags |= SHELL_PATH_MUTATED;
            }
            if self.node_sets_resource_limit(part) {
                flags |= SHELL_RESOURCE_LIMITED;
            }
            if is_fd_close_redirect(self.source, part) {
                flags |= SHELL_FD_CLOSED;
            }
            if self.redirect_part_taints(part) {
                flags |= SHELL_PRELUDE_TAINT;
            }
        }
        flags
    }

    fn apply_lifted_stage_sinks(
        self,
        stage_shell: &mut Shell<'a>,
        stage: Node<'_>,
        lifted: &[(Node<'_>, Option<Node<'_>>)],
    ) {
        let mut parts = Vec::new();
        for &(outer, target) in lifted {
            if target.is_some_and(|t| t.id() == stage.id()) {
                parts.extend(redirect_parts(outer));
            }
        }
        if parts.is_empty() {
            return;
        }
        let orig_err = stage_shell.flags & SHELL_PIPED_STDERR;
        let mut probe = *stage_shell;
        apply_stdio_sinks(&mut probe.flags, self.source, &parts);
        if !redirects_owned_by_target(stage) {
            stage_shell.flags = probe.flags;
        }
        probe.flags |= orig_err;
        if parts.iter().any(|&part| probe.redirect_part_taints(part)) {
            stage_shell.flags |= SHELL_PRELUDE_TAINT;
        }
    }

    fn pipeline(self, node: Node<'_>) -> Hidden {
        let (all_stages, lifted_redirects) = pipeline_parts(node);
        let mut pipe_shell = self;
        for &(outer, target) in &lifted_redirects {
            if let Some(reason) = self.check_redirects(outer, target) {
                return Some(reason);
            }
            let parts = redirect_parts(outer);
            pipe_shell.flags |= pipe_shell.redirect_part_flags(&parts);
            if target.is_none() {
                apply_stdio_sinks(&mut pipe_shell.flags, self.source, &parts);
            }
        }
        if let Some((&(first, first_pipes_stderr), rest)) = all_stages.split_first() {
            if first.kind() == "redirected_statement" {
                if let Some(list) = first
                    .child_by_field_name("body")
                    .filter(|n| n.kind() == "list")
                {
                    return pipe_shell.redirected_list_pipeline(
                        first,
                        first_pipes_stderr,
                        list,
                        rest,
                        &lifted_redirects,
                    );
                }
            }
        }
        pipe_shell.judge_pipeline(&all_stages, &lifted_redirects)
    }

    fn retarget_lifted<'b>(
        first: Node<'b>,
        new_target: Node<'b>,
        lifted: &[(Node<'b>, Option<Node<'b>>)],
    ) -> Vec<(Node<'b>, Option<Node<'b>>)> {
        std::iter::once((first, Some(new_target)))
            .chain(lifted.iter().map(|&(outer, target)| {
                (
                    outer,
                    target.map(|t| if t.id() == first.id() { new_target } else { t }),
                )
            }))
            .collect()
    }

    fn redirected_list_pipeline(
        self,
        first: Node<'_>,
        first_pipes_stderr: bool,
        list: Node<'_>,
        rest: &[(Node<'_>, bool)],
        lifted_redirects: &[(Node<'_>, Option<Node<'_>>)],
    ) -> Hidden {
        if continues(first) {
            return UNCLEAR;
        }
        let redirects = redirect_parts(first);
        if !redirects
            .iter()
            .all(|part| self.substitutions_are_quiet(*part))
        {
            return REPLACED;
        }
        let has_stdin = redirects.iter().copied().any(is_stdin_redirect);
        let redir_flags = self.redirect_part_flags(&redirects);
        if children(list).iter().any(|child| child.kind() == "||") {
            let (Some(left), Some(right)) = (list.named_child(0), list.named_child(1)) else {
                return UNCLEAR;
            };
            if !self.exits(right)
                || !redirects
                    .iter()
                    .all(|part| is_safe_exit_redirect(self.source, *part))
            {
                return FALLBACK;
            }
            if self.invokes_shell(right) && has_stdin {
                return UNCLEAR;
            }
            if !rest.is_empty() && !self.pipefail() {
                return PIPED;
            }
            let left_writes = node_may_write_file(self.source, left);
            let rest_writes: Vec<bool> = rest
                .iter()
                .map(|(stage, _)| node_may_write_file(self.source, *stage))
                .collect();
            let mut left_shell = self.unstopped().with_flag(redir_flags);
            if !rest.is_empty() {
                left_shell.flags |= SHELL_PIPED_STDOUT;
            }
            if first_pipes_stderr {
                left_shell.flags |= SHELL_PIPED_STDERR;
            }
            if !redirects_owned_by_target(left) {
                apply_stdio_sinks(&mut left_shell.flags, self.source, &redirects);
            }
            if rest_writes.iter().any(|&wrote| wrote) {
                left_shell.flags |= SHELL_PRELUDE_WROTE_FILE;
            }
            return left_shell.judge(left).or_else(|| {
                rest.iter()
                    .enumerate()
                    .find_map(|(idx, &(stage, pipes_stderr))| {
                        let mut piped = self.with_flag(SHELL_PIPED_STDIN | redir_flags);
                        if idx + 1 < rest.len() {
                            piped.flags |= SHELL_PIPED_STDOUT;
                        }
                        if pipes_stderr {
                            piped.flags |= SHELL_PIPED_STDERR;
                        }
                        self.apply_lifted_stage_sinks(&mut piped, stage, lifted_redirects);
                        if left_writes
                            || rest_writes
                                .iter()
                                .enumerate()
                                .any(|(j, &wrote)| j != idx && wrote)
                        {
                            piped.flags |= SHELL_PRELUDE_WROTE_FILE;
                        }
                        piped.judge(stage)
                    })
            });
        }
        let mut chain = Vec::new();
        and_stages(list, &mut chain);
        let Some((pipe_head, and_earlier)) = chain.split_last() else {
            return UNCLEAR;
        };
        let (mut shell, reason) = self.apply_and_prefix(and_earlier);
        if let Some(reason) = reason {
            return Some(reason);
        }
        shell.flags |= redir_flags;
        if (body_ends_with_negated(*pipe_head)
            && !redirects
                .iter()
                .all(|part| is_safe_negated_redirect(self.source, *part)))
            || (shell.invokes_shell(*pipe_head) && has_stdin)
        {
            return UNCLEAR;
        }
        let mut pipe_stages = vec![(*pipe_head, first_pipes_stderr)];
        pipe_stages.extend_from_slice(rest);
        let stage_lifted = Self::retarget_lifted(first, *pipe_head, lifted_redirects);
        shell.judge_pipeline(&pipe_stages, &stage_lifted)
    }

    fn judge_pipeline(
        self,
        stages: &[(Node<'_>, bool)],
        lifted: &[(Node<'_>, Option<Node<'_>>)],
    ) -> Hidden {
        if stages.len() > 1 && is_negated_stage(stages[0].0) {
            return NEGATED;
        }
        let Some((&(last, _), earlier)) = stages.split_last() else {
            return UNCLEAR;
        };
        if self.pipefail() {
            // Pipeline stages execute concurrently, so a file write in any peer
            // stage can populate startup profiles before another stage runs.
            let stage_writes: Vec<bool> = stages
                .iter()
                .map(|(stage, _)| node_may_write_file(self.source, *stage))
                .collect();
            for (idx, &(stage, pipes_stderr)) in stages.iter().enumerate() {
                let mut stage_shell = self;
                if idx > 0 {
                    stage_shell.flags |= SHELL_PIPED_STDIN;
                }
                if idx + 1 < stages.len() {
                    stage_shell.flags |= SHELL_PIPED_STDOUT;
                }
                if pipes_stderr {
                    stage_shell.flags |= SHELL_PIPED_STDERR;
                }
                self.apply_lifted_stage_sinks(&mut stage_shell, stage, lifted);
                if stage_writes
                    .iter()
                    .enumerate()
                    .any(|(j, &wrote)| j != idx && wrote)
                {
                    stage_shell.flags |= SHELL_PRELUDE_WROTE_FILE;
                }
                if let Some(reason) = stage_shell.judge(stage) {
                    return Some(reason);
                }
            }
            return None;
        }
        if earlier.iter().all(|(stage, _)| self.quiet(*stage)) {
            let mut last_shell = if earlier.is_empty() {
                self
            } else {
                self.with_flag(SHELL_PIPED_STDIN)
            };
            self.apply_lifted_stage_sinks(&mut last_shell, last, lifted);
            if earlier
                .iter()
                .any(|(stage, _)| node_may_write_file(self.source, *stage))
            {
                last_shell.flags |= SHELL_PRELUDE_WROTE_FILE;
            }
            return last_shell.judge(last);
        }
        PIPED
    }

    fn command(self, node: Node<'_>) -> Hidden {
        if has_unexpected_command_child(node) || command_has_shell_hook(self.source, node) {
            return UNCLEAR;
        }
        // `echo "$(a)"` or `basename "$(a)"` uses the output of `a` and drops its exit code.
        if !self
            .with_command_mutations(node, &[])
            .substitutions_are_quiet(node)
        {
            return REPLACED;
        }
        let Some((start, word_nodes)) = self.unwrap_exec_wrappers(node) else {
            return UNCLEAR;
        };
        let Some(&first_node) = word_nodes.get(start) else {
            return NO_COMMAND;
        };
        let Some(first) = self.plain_arg(node, first_node) else {
            return UNCLEAR;
        };
        if first == "~" || (first.starts_with('~') && !first.contains('/')) {
            return UNCLEAR;
        }
        let name = base(first);
        if name == "coproc" {
            return BACKGROUND;
        }
        if is_opaque_shell(name) {
            return UNCLEAR;
        }
        if self.invokes_shell(node) && named(node).into_iter().any(is_stdin_redirect) {
            return UNCLEAR;
        }
        let cmd_shell = self.with_command_mutations(node, &word_nodes[..start]);
        if cmd_shell.traps_exit(node) {
            return TRAPPED;
        }
        let arg_nodes = &word_nodes[start + 1..];
        if is_posix_shell(name) {
            return cmd_shell
                .shell_c(node, arg_nodes, ShellCContext::Direct, is_bash_shell(name))
                .unwrap_or(None);
        }
        if is_awk(name) {
            return judge_awk(
                self.source,
                node,
                arg_nodes,
                is_mawk(name),
                cmd_shell.home_mutated(),
            );
        }
        if is_sed(name) {
            return judge_sed(self.source, node, arg_nodes, cmd_shell.home_mutated());
        }
        if is_find(name) {
            return cmd_shell.judge_find(node, arg_nodes);
        }
        if name == "printf" && !cmd_shell.is_safe_printf(node, arg_nodes) {
            return UNCLEAR;
        }
        if name == "wait" && !cmd_shell.is_safe_wait(node, arg_nodes) {
            return UNCLEAR;
        }
        if is_rg(name) && !cmd_shell.is_safe_rg(node, arg_nodes) {
            return UNCLEAR;
        }
        if is_sort(name) && !cmd_shell.is_safe_sort(node, arg_nodes) {
            return UNCLEAR;
        }
        if is_split(name) && !cmd_shell.is_safe_split(node, arg_nodes) {
            return UNCLEAR;
        }
        if matches!(name, "test" | "[")
            && test_args_can_exec(self.source, node, arg_nodes, cmd_shell.home_mutated())
        {
            return UNCLEAR;
        }
        // Another `exit` can repeat the exit code of a command that shows text.
        if is_rejected_builtin(name) || (name == "exit" && !self.fails(node)) {
            return UNCLEAR;
        }
        // Inspect arguments of non-text commands (e.g. `<launcher> sh -c ...`).
        // The arguments of `echo`, `grep`, `test`, and lookup `command -v`/`-V` are not executed.
        if name != "command"
            && !QUIET.contains(&name)
            && !FILTERS.contains(&name)
            && !SEARCHES.contains(&name)
        {
            return cmd_shell.scan_command_args(node, is_cargo(name), arg_nodes);
        }
        None
    }

    fn find_leading_option_step(
        self,
        cmd_node: Node<'_>,
        arg_nodes: &[Node<'_>],
        i: usize,
        text: &str,
    ) -> Result<Option<usize>, ()> {
        if matches!(text, "-H" | "-L" | "-P")
            || (text.starts_with("-O")
                && text.len() > 2
                && text[2..].bytes().all(|b| b.is_ascii_digit()))
        {
            return Ok(Some(1));
        }
        if text == "-D" {
            let Some(&opt_node) = arg_nodes.get(i + 1) else {
                return Err(());
            };
            if is_translated_string_arg(cmd_node, opt_node)
                || has_unquoted_brace_or_glob(self.source, opt_node)
                || has_unquoted_tilde(self.source, opt_node, false)
            {
                return Err(());
            }
            let Some(opt_text) = static_word_text_decoded(self.source, opt_node) else {
                return Err(());
            };
            if opt_text.starts_with('-') || matches!(opt_text.as_str(), ";" | "+") {
                return Err(());
            }
            return Ok(Some(2));
        }
        Ok(None)
    }

    fn judge_find(self, cmd_node: Node<'_>, arg_nodes: &[Node<'_>]) -> Hidden {
        let mut i = 0;
        let mut in_expr = false;
        let mut saw_path = false;
        let mut saw_dynamic_path = false;
        while i < arg_nodes.len() {
            let arg_node = arg_nodes[i];
            if is_translated_string_arg(cmd_node, arg_node)
                || has_unquoted_brace_or_glob(self.source, arg_node)
                || has_unquoted_tilde(self.source, arg_node, !in_expr && !self.home_mutated())
            {
                return UNCLEAR;
            }
            let decoded = static_word_text_decoded(self.source, arg_node);
            if !in_expr {
                if let Some(ref text) = decoded {
                    if !saw_path {
                        match self.find_leading_option_step(cmd_node, arg_nodes, i, text) {
                            Ok(Some(step)) => {
                                i += step;
                                continue;
                            }
                            Ok(None) => {}
                            Err(()) => return UNCLEAR,
                        }
                    }
                    if text.starts_with('-') || matches!(text.as_str(), "(" | ")" | "!" | ",") {
                        in_expr = true;
                    } else {
                        if matches!(text.as_str(), ";" | "+") {
                            return UNCLEAR;
                        }
                        saw_path = true;
                        i += 1;
                        continue;
                    }
                } else {
                    if has_unquoted_expansion(arg_node) {
                        return UNCLEAR;
                    }
                    if i + 1 < arg_nodes.len() {
                        let Some(next) = static_word_text_decoded(self.source, arg_nodes[i + 1])
                        else {
                            return UNCLEAR;
                        };
                        if !next.starts_with('-') && !matches!(next.as_str(), "(" | "!") {
                            return UNCLEAR;
                        }
                    }
                    saw_path = true;
                    saw_dynamic_path = true;
                    i += 1;
                    continue;
                }
            }
            let Some(text) = decoded else {
                return UNCLEAR;
            };
            // Unconditionally reject `-exec`, `-execdir`, `-ok`, `-okdir` (including `+`,
            // which exits 0 without executing the subcommand when zero paths match).
            if matches!(
                text.as_str(),
                "-exec" | "-execdir" | "-ok" | "-okdir" | ";" | "+"
            ) {
                return UNCLEAR;
            }
            if is_safe_find_unary_predicate(&text) {
                let Some(&val_node) = arg_nodes.get(i + 1) else {
                    return UNCLEAR;
                };
                if is_translated_string_arg(cmd_node, val_node)
                    || has_unquoted_expansion(val_node)
                    || has_unquoted_brace_or_glob(self.source, val_node)
                    || has_unquoted_tilde(self.source, val_node, !self.home_mutated())
                {
                    return UNCLEAR;
                }
                if saw_dynamic_path {
                    let Some(val_text) = static_word_text_decoded(self.source, val_node) else {
                        return UNCLEAR;
                    };
                    if matches!(val_text.as_str(), ";" | "+") {
                        return UNCLEAR;
                    }
                }
                i += 2;
                continue;
            }
            if text.starts_with('-') || matches!(text.as_str(), "(" | ")" | "!" | ",") {
                i += 1;
                continue;
            }
            return UNCLEAR;
        }
        None
    }

    fn rest_is_safe_test_runner_flags(
        self,
        cmd_node: Node<'_>,
        rest: &[Node<'_>],
        allow_short_p: bool,
    ) -> bool {
        let mut i = 0;
        while i < rest.len() {
            let node = rest[i];
            if is_translated_string_arg(cmd_node, node)
                || has_unquoted_brace_or_glob(self.source, node)
                || has_unquoted_tilde(self.source, node, false)
            {
                return false;
            }
            let Some(text) = self.plain_arg(cmd_node, node) else {
                return false;
            };
            if !is_safe_test_runner_flag(text, allow_short_p) {
                return false;
            }
            if is_value_taking_test_runner_flag(text, allow_short_p) {
                let Some(&val_node) = rest.get(i + 1) else {
                    return false;
                };
                if is_translated_string_arg(cmd_node, val_node)
                    || has_unquoted_brace_or_glob(self.source, val_node)
                    || has_unquoted_tilde(self.source, val_node, false)
                {
                    return false;
                }
                let Some(val) = self.plain_arg(cmd_node, val_node) else {
                    return false;
                };
                if val.starts_with('-') {
                    return false;
                }
                i += 2;
                continue;
            }
            i += 1;
        }
        true
    }

    fn opaque_shell_arg_looks_exec(
        self,
        cmd_node: Node<'_>,
        arg_node: Node<'_>,
        arg_base: &str,
        rest: &[Node<'_>],
        allow_short_p: bool,
    ) -> bool {
        if self.plain_arg(cmd_node, arg_node).is_none() || self.piped_stdin() {
            return true;
        }
        if Path::new(arg_base)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
        {
            return true;
        }
        !self.rest_is_safe_test_runner_flags(cmd_node, rest, allow_short_p)
    }

    fn env_args_have_shell_hook(self, cmd_node: Node<'_>, rest: &[Node<'_>]) -> bool {
        let mut i = 0;
        let mut end_opts = false;
        while i < rest.len() {
            let arg_node = rest[i];
            if has_unquoted_brace_or_glob(self.source, arg_node)
                || has_unquoted_tilde(self.source, arg_node, false)
            {
                return true;
            }
            if !end_opts {
                if let Some(arg) = static_word_text_decoded(self.source, arg_node) {
                    match classify_env_scan_flag(&arg, i + 1 < rest.len()) {
                        EnvScanFlag::EndOpts => {
                            end_opts = true;
                            i += 1;
                            continue;
                        }
                        EnvScanFlag::Advance(step) => {
                            i += step;
                            continue;
                        }
                        EnvScanFlag::Hook => return true,
                        EnvScanFlag::Stop => break,
                        EnvScanFlag::NotFlag => {}
                    }
                }
            }
            match env_assignment_kind(self.source, cmd_node, arg_node) {
                EnvAssign::Safe => i += 1,
                EnvAssign::Unsafe => {
                    if self.source[arg_node.byte_range()].contains('=') || i + 1 < rest.len() {
                        return true;
                    }
                    break;
                }
                EnvAssign::NotAssign => {
                    if static_word_text_decoded(self.source, arg_node)
                        .and_then(|decoded| decoded.split_once('=').map(|(v, _)| v.to_owned()))
                        .is_some_and(|var| !is_valid_env_name(&var) || is_shell_hook_env(&var))
                    {
                        return true;
                    }
                    break;
                }
            }
        }
        false
    }

    fn scan_command_args(
        self,
        cmd_node: Node<'_>,
        is_cargo_cmd: bool,
        arg_nodes: &[Node<'_>],
    ) -> Hidden {
        let shell_ctx = if is_cargo_cmd {
            ShellCContext::ArgCargo
        } else {
            ShellCContext::ArgNonCargo
        };
        for (at, &arg_node) in arg_nodes.iter().enumerate() {
            let rest = &arg_nodes[at + 1..];
            if is_translated_string_arg(cmd_node, arg_node)
                || arg_has_shell_hook_assignment(self.source, arg_node)
            {
                return UNCLEAR;
            }
            if arg_node.kind() == "word" {
                let raw_base = base(&self.source[arg_node.byte_range()]);
                if is_opaque_shell(raw_base)
                    && self.opaque_shell_arg_looks_exec(
                        cmd_node,
                        arg_node,
                        raw_base,
                        rest,
                        is_cargo_cmd,
                    )
                {
                    return UNCLEAR;
                }
                if is_posix_shell(raw_base) && plain_word(self.source, arg_node).is_none() {
                    return UNCLEAR;
                }
            }
            let Some(decoded) = static_word_text_decoded(self.source, arg_node) else {
                continue;
            };
            let arg_base = base(&decoded);
            if is_opaque_shell(arg_base)
                && self.opaque_shell_arg_looks_exec(
                    cmd_node,
                    arg_node,
                    arg_base,
                    rest,
                    is_cargo_cmd,
                )
            {
                return UNCLEAR;
            }
            if is_posix_shell(arg_base) {
                if self.plain_arg(cmd_node, arg_node).is_none() {
                    return UNCLEAR;
                }
                if rest.is_empty() && self.piped_stdin() {
                    return UNCLEAR;
                }
                if let Some(Some(reason)) =
                    self.shell_c(cmd_node, rest, shell_ctx, is_bash_shell(arg_base))
                {
                    return Some(reason);
                }
            }
            if arg_base == "env" && self.env_args_have_shell_hook(cmd_node, rest) {
                return UNCLEAR;
            }
            if !rest.is_empty() && self.scan_arg_subtool(cmd_node, arg_node, arg_base, rest) {
                return UNCLEAR;
            }
        }
        None
    }

    fn scan_arg_subtool(
        self,
        cmd_node: Node<'_>,
        arg_node: Node<'_>,
        arg_base: &str,
        rest: &[Node<'_>],
    ) -> bool {
        if is_awk(arg_base) {
            return self.plain_arg(cmd_node, arg_node).is_none()
                || judge_awk(
                    self.source,
                    cmd_node,
                    rest,
                    is_mawk(arg_base),
                    self.home_mutated(),
                )
                .is_some();
        }
        if is_sed(arg_base) {
            return self.plain_arg(cmd_node, arg_node).is_none()
                || judge_sed(self.source, cmd_node, rest, self.home_mutated()).is_some();
        }
        if is_find(arg_base) {
            return self.plain_arg(cmd_node, arg_node).is_none()
                || self.judge_find(cmd_node, rest).is_some();
        }
        if is_rg(arg_base) {
            return self.plain_arg(cmd_node, arg_node).is_none()
                || !self.is_safe_rg(cmd_node, rest);
        }
        if is_sort(arg_base) {
            return self.plain_arg(cmd_node, arg_node).is_none()
                || !self.is_safe_sort(cmd_node, rest);
        }
        if is_split(arg_base) {
            return self.plain_arg(cmd_node, arg_node).is_none()
                || !self.is_safe_split(cmd_node, rest);
        }
        false
    }

    fn shell_c(
        self,
        cmd_node: Node<'_>,
        arg_nodes: &[Node<'_>],
        ctx: ShellCContext,
        is_bash: bool,
    ) -> Option<Hidden> {
        let direct_shell = ctx == ShellCContext::Direct;
        let allow_short_p = ctx == ShellCContext::ArgCargo;
        let (opts, operand_idx) = match self.parse_shell_c_args(cmd_node, arg_nodes, ctx, is_bash) {
            Ok(parsed) => parsed,
            Err(hidden) => return Some(hidden),
        };
        if opts.has_login && (self.home_mutated() || self.prelude_wrote_file()) {
            return Some(UNCLEAR);
        }
        if !opts.has_c {
            if direct_shell || (self.piped_stdin() && operand_idx.is_none()) {
                return Some(UNCLEAR);
            }
            if let Some(idx) = operand_idx {
                if !self.rest_is_safe_test_runner_flags(cmd_node, &arg_nodes[idx..], allow_short_p)
                {
                    return Some(UNCLEAR);
                }
            }
            return None;
        }
        let Some(idx) = operand_idx else {
            return Some(UNCLEAR);
        };
        if is_translated_string_arg(cmd_node, arg_nodes[idx]) {
            return Some(UNCLEAR);
        }
        let Some(script) = unquote_script(self.source, arg_nodes[idx]) else {
            return Some(UNCLEAR);
        };
        let mut inner_flags = self.flags
            & (SHELL_PIPED_STDIN
                | SHELL_PIPED_STDOUT
                | SHELL_PIPED_STDERR
                | SHELL_HOME_MUTATED
                | SHELL_PRELUDE_WROTE_FILE
                | SHELL_PATH_MUTATED
                | SHELL_RESOURCE_LIMITED
                | SHELL_FD_CLOSED
                | SHELL_PRELUDE_TAINT);
        if self.output_redirected() {
            inner_flags |= SHELL_PRELUDE_WROTE_FILE;
        }
        if !is_bash {
            inner_flags |= SHELL_NON_BASH;
        }
        let mut inner = Shell {
            flags: inner_flags,
            ..Shell::default()
        };
        if let Some(reason) = inner.set(&opts.set_opts) {
            return Some(Some(reason));
        }
        Some(inner.script(&script))
    }

    fn parse_shell_c_args(
        self,
        cmd_node: Node<'_>,
        arg_nodes: &[Node<'_>],
        ctx: ShellCContext,
        is_bash: bool,
    ) -> Result<(ShellCOpts<'a>, Option<usize>), Hidden> {
        let direct_shell = ctx == ShellCContext::Direct;
        let allow_short_p = ctx == ShellCContext::ArgCargo;
        let mut opts = ShellCOpts::default();
        let mut operand_idx = None;
        let mut saw_bash_flag = false;
        let mut i = 0;
        while i < arg_nodes.len() {
            let node = arg_nodes[i];
            if has_unquoted_brace_or_glob(self.source, node) {
                return Err(UNCLEAR);
            }
            if opts.has_c
                && !is_translated_string_arg(cmd_node, node)
                && unquote_script(self.source, node)
                    .is_some_and(|script| !script.starts_with('-') && !script.starts_with('+'))
            {
                operand_idx = Some(i);
                break;
            }
            let Some(arg) = self.plain_arg(cmd_node, node) else {
                return Err(UNCLEAR);
            };
            if arg == "--" || (arg == "-" && (opts.has_c || i + 1 < arg_nodes.len())) {
                if i + 1 < arg_nodes.len() {
                    operand_idx = Some(i + 1);
                }
                break;
            }
            if arg == "-" || (!arg.starts_with('-') && !arg.starts_with('+')) {
                operand_idx = Some(i);
                break;
            }
            if !direct_shell
                && !opts.has_c
                && !saw_bash_flag
                && is_safe_test_runner_flag(arg, allow_short_p)
                && self.rest_is_safe_test_runner_flags(cmd_node, &arg_nodes[i..], allow_short_p)
            {
                operand_idx = Some(i);
                break;
            }
            if arg.starts_with("--") {
                if arg == "--login" {
                    opts.has_login = true;
                    saw_bash_flag = true;
                    i += 1;
                    continue;
                }
                if matches!(
                    arg,
                    "--noprofile" | "--norc" | "--posix" | "--noediting" | "--verbose"
                ) {
                    saw_bash_flag = true;
                    i += 1;
                    continue;
                }
                return Err(UNCLEAR);
            }
            let Some(step) =
                self.parse_shell_c_short_flags(cmd_node, arg, arg_nodes, i, is_bash, &mut opts)
            else {
                return Err(UNCLEAR);
            };
            saw_bash_flag = true;
            i += step;
        }
        Ok((opts, operand_idx))
    }

    fn parse_shell_c_short_flags(
        self,
        cmd_node: Node<'_>,
        arg: &'a str,
        arg_nodes: &[Node<'_>],
        i: usize,
        is_bash: bool,
        opts: &mut ShellCOpts<'a>,
    ) -> Option<usize> {
        let (enable, flags) = if let Some(flags) = arg.strip_prefix('-') {
            (true, flags)
        } else {
            let flags = arg.strip_prefix('+')?;
            (false, flags)
        };
        if flags.is_empty() {
            return None;
        }
        let mut consumed = 0usize;
        for ch in flags.chars() {
            match ch {
                'c' if enable => opts.has_c = true,
                'l' if enable => opts.has_login = true,
                'b' | 'h' | 'm' | 'p' | 'u' | 'v' | 'x' | 'E' | 'P' | 'T' => {}
                'a' | 'k' | 'n' | 't' | 'C' | 'H' if !enable => {}
                'e' => opts.set_opts.push(if enable { "-e" } else { "+e" }),
                'f' => opts.set_opts.push(if enable { "-f" } else { "+f" }),
                'B' => opts.set_opts.push(if enable { "-B" } else { "+B" }),
                'o' => {
                    consumed += 1;
                    let name = self.plain_arg(cmd_node, *arg_nodes.get(i + consumed)?)?;
                    if name.starts_with('-')
                        || name.starts_with('+')
                        || !is_valid_set_o_option(name, enable)
                    {
                        return None;
                    }
                    opts.set_opts.push(if enable { "-o" } else { "+o" });
                    opts.set_opts.push(name);
                }
                'O' if is_bash => {
                    consumed += 1;
                    let name = self.plain_arg(cmd_node, *arg_nodes.get(i + consumed)?)?;
                    if name.starts_with('-') || name.starts_with('+') || !is_safe_bash_shopt(name) {
                        return None;
                    }
                }
                _ => return None,
            }
        }
        Some(1 + consumed)
    }

    fn is_safe_printf(self, cmd_node: Node<'_>, arg_nodes: &[Node<'_>]) -> bool {
        let Some(&first) = arg_nodes.first() else {
            return true;
        };
        if is_translated_string_arg(cmd_node, first)
            || has_unquoted_brace_or_glob(self.source, first)
            || has_unquoted_tilde(self.source, first, false)
        {
            return false;
        }
        if let Some(decoded) = static_word_text_decoded(self.source, first) {
            return decoded == "--" || !decoded.starts_with('-') || decoded == "-";
        }
        // Dynamic format string (e.g. `printf "ok: $x\n"`): safe only if it begins
        // with a static non-`-` prefix so it cannot expand to `-v`.
        leading_static_prefix_char(self.source, first).is_some_and(|ch| ch != '-')
    }

    fn is_safe_non_bash_echo(self, cmd_node: Node<'_>, arg_nodes: &[Node<'_>]) -> bool {
        let mut in_flags = true;
        for &arg in arg_nodes {
            if is_translated_string_arg(cmd_node, arg) {
                return false;
            }
            if let Some(decoded) = static_word_text_decoded(self.source, arg) {
                if decoded.contains('\\') {
                    return false;
                }
                if in_flags {
                    if let Some(rest) = decoded.strip_prefix('-').filter(|r| !r.is_empty()) {
                        if rest.chars().all(|c| matches!(c, 'n' | 'e' | 'E')) {
                            if rest.contains(['e', 'E']) {
                                return false;
                            }
                            continue;
                        }
                    }
                    in_flags = false;
                }
            } else {
                if self.source[arg.byte_range()].contains('\\')
                    || (in_flags
                        && leading_static_prefix_char(self.source, arg).is_none_or(|ch| ch == '-'))
                {
                    return false;
                }
                in_flags = false;
            }
        }
        true
    }

    fn is_safe_non_bash_printf(self, cmd_node: Node<'_>, arg_nodes: &[Node<'_>]) -> bool {
        let Some(&first) = arg_nodes.first() else {
            return true;
        };
        let Some(decoded) = static_word_text_decoded(self.source, first) else {
            return false;
        };
        let fmt_str = if decoded == "--" {
            let Some(&fmt) = arg_nodes.get(1) else {
                return true;
            };
            if is_translated_string_arg(cmd_node, fmt)
                || has_unquoted_brace_or_glob(self.source, fmt)
                || has_unquoted_tilde(self.source, fmt, false)
            {
                return false;
            }
            let Some(s) = static_word_text_decoded(self.source, fmt) else {
                return false;
            };
            s
        } else {
            decoded
        };
        !fmt_str.split("%%").any(|part| {
            part.split('%').skip(1).any(|spec| {
                spec.trim_start_matches(|c: char| {
                    matches!(c, '-' | '+' | ' ' | '#' | '\'' | '.' | '*' | '0'..='9')
                })
                .starts_with(['q', '(', 'n', 'a', 'A'])
            })
        })
    }

    fn is_safe_wait(self, cmd_node: Node<'_>, arg_nodes: &[Node<'_>]) -> bool {
        for (idx, &arg_node) in arg_nodes.iter().enumerate() {
            if is_translated_string_arg(cmd_node, arg_node)
                || has_unquoted_brace_or_glob(self.source, arg_node)
                || has_unquoted_tilde(self.source, arg_node, false)
            {
                return false;
            }
            if let Some(decoded) = static_word_text_decoded(self.source, arg_node) {
                if decoded == "--" || !decoded.starts_with('-') || decoded == "-" {
                    break;
                }
                if decoded.starts_with("--") || decoded[1..].contains('p') {
                    return false;
                }
            } else {
                if idx + 1 < arg_nodes.len() || has_unquoted_expansion(arg_node) {
                    return false;
                }
                break;
            }
        }
        true
    }

    fn is_safe_option_guarded_args(
        self,
        cmd_node: Node<'_>,
        arg_nodes: &[Node<'_>],
        spec: OptionGuardSpec,
    ) -> bool {
        let mut expect_val = false;
        let mut prev_may_consume_next = false;
        for &arg_node in arg_nodes {
            if is_translated_string_arg(cmd_node, arg_node)
                || has_unquoted_expansion(arg_node)
                || has_unquoted_tilde(self.source, arg_node, !self.home_mutated())
            {
                return false;
            }
            if expect_val {
                if has_unquoted_brace_or_glob(self.source, arg_node) {
                    return false;
                }
                expect_val = false;
                prev_may_consume_next = false;
                continue;
            }
            if has_unquoted_brace_or_option_glob(self.source, arg_node) {
                return false;
            }
            if let Some(decoded) = static_word_text_decoded(self.source, arg_node) {
                if decoded == "--" {
                    if prev_may_consume_next {
                        prev_may_consume_next = false;
                        continue;
                    }
                    break;
                }
                if (spec.dangerous_flag)(&decoded) {
                    return false;
                }
                if decoded.starts_with("--") {
                    if decoded.contains('=') || (spec.safe_bool_long)(&decoded) {
                        prev_may_consume_next = false;
                    } else if (spec.safe_val_long)(&decoded) {
                        if !prev_may_consume_next {
                            expect_val = true;
                        }
                    } else {
                        prev_may_consume_next = true;
                    }
                } else if decoded.starts_with('-') && decoded.len() > 1 {
                    match classify_short_flag(&decoded, spec.bool_short, spec.val_short) {
                        ShortFlagKind::TakesNext => {
                            if !prev_may_consume_next {
                                expect_val = true;
                            }
                        }
                        ShortFlagKind::SelfContained => {
                            prev_may_consume_next = false;
                        }
                        ShortFlagKind::Unknown => {
                            prev_may_consume_next = true;
                        }
                    }
                } else {
                    prev_may_consume_next = false;
                }
            } else if leading_static_prefix_char(self.source, arg_node).is_none_or(|ch| ch == '-') {
                return false;
            } else {
                prev_may_consume_next = false;
            }
        }
        true
    }

    fn is_safe_rg(self, cmd_node: Node<'_>, arg_nodes: &[Node<'_>]) -> bool {
        self.is_safe_option_guarded_args(cmd_node, arg_nodes, RG_OPTION_GUARD)
    }

    fn is_safe_sort(self, cmd_node: Node<'_>, arg_nodes: &[Node<'_>]) -> bool {
        self.is_safe_option_guarded_args(cmd_node, arg_nodes, SORT_OPTION_GUARD)
    }

    fn is_safe_split(self, cmd_node: Node<'_>, arg_nodes: &[Node<'_>]) -> bool {
        self.is_safe_option_guarded_args(cmd_node, arg_nodes, SPLIT_OPTION_GUARD)
    }

    /// Whether nothing in this statement is a check.
    fn quiet(self, node: Node<'_>) -> bool {
        match node.kind() {
            "command" => {
                if has_unexpected_command_child(node)
                    || command_has_shell_hook(self.source, node)
                    || (self.non_bash() && node_has_non_posix_prelude(self.source, node))
                    || named(node)
                        .into_iter()
                        .any(|child| is_fd_close_redirect(self.source, child))
                {
                    return false;
                }
                let all_words = command_word_nodes(node);
                if all_words.is_empty() {
                    return self
                        .with_command_mutations(node, &[])
                        .substitutions_are_quiet(node);
                }
                let Some((words, word_nodes)) = self.unwrapped(node) else {
                    return false;
                };
                let Some(name) = words.first().copied().map(base) else {
                    return false;
                };
                if !QUIET.contains(&name) {
                    return false;
                }
                let prefix_len = all_words.len().saturating_sub(word_nodes.len());
                let cmd_shell = self.with_command_mutations(node, &all_words[..prefix_len]);
                if name == "echo"
                    && cmd_shell.non_bash()
                    && !cmd_shell.is_safe_non_bash_echo(node, &word_nodes[1..])
                {
                    return false;
                }
                if name == "printf"
                    && (!cmd_shell.is_safe_printf(node, &word_nodes[1..])
                        || (cmd_shell.non_bash()
                            && !cmd_shell.is_safe_non_bash_printf(node, &word_nodes[1..])))
                {
                    return false;
                }
                if name == "wait" && !cmd_shell.is_safe_wait(node, &word_nodes[1..]) {
                    return false;
                }
                if is_sort(name) && !cmd_shell.is_safe_sort(node, &word_nodes[1..]) {
                    return false;
                }
                !cmd_shell.traps_exit(node) && cmd_shell.substitutions_are_quiet(node)
            }
            "variable_assignment" => {
                (!self.non_bash() || !node_has_non_posix_prelude(self.source, node))
                    && !assignment_has_shell_hook(self.source, node)
                    && self.substitutions_are_quiet(node)
            }
            "variable_assignments" => {
                let mut inner = self;
                for assign in named(node) {
                    if assignment_has_shell_hook(self.source, assign)
                        || (self.non_bash() && node_has_non_posix_prelude(self.source, assign))
                        || !inner.substitutions_are_quiet(assign)
                    {
                        return false;
                    }
                    inner.record_prelude_effects(assign);
                }
                true
            }
            "declaration_command" => {
                (!self.non_bash() || !node_has_non_posix_prelude(self.source, node))
                    && !declaration_has_shell_hook(self.source, node)
                    && self.substitutions_are_quiet(node)
            }
            "unset_command" => {
                is_safe_unset(self.source, node) && self.substitutions_are_quiet(node)
            }
            "redirected_statement" => self.quiet_redirected(node),
            "compound_statement" => {
                children(node).first().map(Node::kind) == Some("{") && self.quiet_sequence(node)
            }
            "pipeline" => {
                let stages = named(node);
                let mut pipe_shell = self;
                for &stage in &stages {
                    if node_may_write_file(self.source, stage) {
                        pipe_shell.flags |= SHELL_PRELUDE_WROTE_FILE;
                    }
                }
                stages.into_iter().all(|stage| pipe_shell.quiet(stage))
            }
            "list" | "subshell" | "do_group" | "command_substitution" | "process_substitution" => {
                self.quiet_sequence(node)
            }
            // `until` waits for its condition to succeed; `while` exits 0 only when
            // its condition fails, so only a quiet or negated test condition is quiet.
            "while_statement" => self.quiet_while(node),
            _ => false,
        }
    }

    fn quiet_redirected(self, node: Node<'_>) -> bool {
        if continues(node) || !self.substitutions_are_quiet(node) {
            return false;
        }
        let Some(body) = node.child_by_field_name("body") else {
            return false;
        };
        let single_cmd = is_single_command_body(body);
        let mut body_shell = self;
        let parts = redirect_parts(node);
        for &part in &parts {
            if node_mutates_home(self.source, part) {
                body_shell.flags |= SHELL_HOME_MUTATED;
            }
            if node_mutates_path(self.source, part) {
                body_shell.flags |= SHELL_PATH_MUTATED;
            }
            if command_substs_may_write_file(self.source, part)
                || (!single_cmd && is_output_file_redirect_to_file(self.source, part))
            {
                body_shell.flags |= SHELL_PRELUDE_WROTE_FILE;
            }
            if self.node_sets_resource_limit(part) {
                body_shell.flags |= SHELL_RESOURCE_LIMITED;
            }
            if is_fd_close_redirect(self.source, part) {
                return false;
            }
        }
        if !redirects_owned_by_target(body) {
            apply_stdio_sinks(&mut body_shell.flags, self.source, &parts);
        }
        body_shell.quiet(body)
    }

    fn quiet_sequence(self, node: Node<'_>) -> bool {
        let mut inner = self;
        for child in named(node) {
            if !inner.quiet(child) {
                return false;
            }
            inner.record_prelude_effects(child);
        }
        true
    }

    fn quiet_while(self, node: Node<'_>) -> bool {
        let kind = children(node).first().map(Node::kind);
        let parts = named(node);
        let [condition, body] = parts.as_slice() else {
            return false;
        };
        let mut inner_shell = self.unstopped();
        // Subsequent loop iterations observe HOME/PATH/resource mutations and
        // file writes from both the loop body and prior condition runs.
        inner_shell.record_prelude_effects(*body);
        inner_shell.record_prelude_effects(*condition);
        body.kind() == "do_group"
            && inner_shell.quiet(*body)
            && inner_shell.substitutions_are_quiet(node)
            && match kind {
                Some("until") => inner_shell.judge(*condition).is_none(),
                Some("while") => {
                    inner_shell.quiet(*condition)
                        || (condition.kind() == "negated_command"
                            && condition.named_child(0).is_some_and(|inner| {
                                (inner.kind() == "test_command"
                                    && !test_command_can_exec(
                                        self.source,
                                        inner,
                                        inner_shell.home_mutated(),
                                    )
                                    && inner_shell.substitutions_are_quiet(inner))
                                    || inner_shell.quiet(inner)
                            }))
                }
                _ => false,
            }
    }

    /// Whether each `$(…)` in this statement is quiet.
    fn substitutions_are_quiet(self, node: Node<'_>) -> bool {
        match node.kind() {
            "arithmetic_expansion" => return false,
            "subscript" if subscript_can_exec(self.source, node) => return false,
            "expansion" if expansion_can_exec(self.source, node) => return false,
            "array" if array_has_non_literal_subscript(self.source, node) => return false,
            "heredoc_redirect" if heredoc_has_unparsed_substitution(self.source, node) => {
                return false;
            }
            _ => {}
        }
        named(node).iter().all(|child| match child.kind() {
            "command_substitution" | "process_substitution" => self.quiet(*child),
            "arithmetic_expansion" => false,
            _ => self.substitutions_are_quiet(*child),
        })
    }

    /// `set -e` ignores failures on the left of `&&` or `||` and after `!`.
    fn unstopped(self) -> Self {
        Self {
            errexit: Errexit::Disabled,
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
            // `a && b > log` or `a || exit 1 < redir` holds the list.
            "redirected_statement" => node.child_by_field_name("body").is_some_and(|body| {
                if body_is_or_list(body)
                    && (continues(node)
                        || !redirect_parts(node)
                            .iter()
                            .all(|part| is_safe_exit_redirect(self.source, *part)))
                {
                    return false;
                }
                self.stops_at(body)
            }),
            "command" | "subshell" | "test_command" => self.errexit == Errexit::On,
            "pipeline" => {
                self.errexit == Errexit::On
                    && !pipeline_parts(node)
                        .0
                        .first()
                        .is_some_and(|(stage, _)| is_negated_stage(*stage))
            }
            _ => false,
        }
    }

    /// Whether this is a `trap` whose action or signal list can mask a failure.
    fn traps_exit(self, node: Node<'_>) -> bool {
        if node.kind() == "redirected_statement" {
            return node
                .child_by_field_name("body")
                .is_some_and(|body| self.traps_exit(body));
        }
        let Some((words, word_nodes)) = self.unwrapped(node) else {
            return false;
        };
        if words.first().copied().map(base) != Some("trap") {
            return false;
        }
        let mut idx = 1;
        if idx < words.len() {
            let arg_node = word_nodes[idx];
            if is_translated_string_arg(node, arg_node)
                || has_unquoted_brace_or_glob(self.source, arg_node)
                || has_unquoted_tilde(self.source, arg_node, false)
            {
                return true;
            }
            if let Some(arg) = self.plain_arg(node, arg_node) {
                if arg == "--" {
                    idx += 1;
                } else if arg.starts_with('-') && arg.len() > 1 {
                    return !matches!(arg, "-p" | "-l");
                }
            } else {
                // Non-plain argument: if it can be statically unquoted and does not look like
                // an option flag (e.g. double-quoted `trap "rm -f tmp" EXIT`), treat it as the
                // trap action; otherwise fail closed.
                let Some(action) = unquote_script(self.source, arg_node) else {
                    return true;
                };
                if action.starts_with('-') && action.len() > 1 {
                    return true;
                }
            }
        }
        let Some(&action_node) = word_nodes.get(idx) else {
            return false;
        };
        if is_translated_string_arg(node, action_node)
            || has_unquoted_brace_or_glob(self.source, action_node)
            || has_unquoted_tilde(self.source, action_node, false)
        {
            return true;
        }
        let sig_nodes = &word_nodes[idx + 1..];
        if sig_nodes.is_empty() {
            return true;
        }
        let mut has_exit_sig = false;
        for &sig_node in sig_nodes {
            let Some(sig) = self.plain_arg(node, sig_node) else {
                return true;
            };
            if !is_safe_trap_signal(sig) {
                return true;
            }
            if is_exit_trap_signal(sig) {
                has_exit_sig = true;
            }
        }
        let Some(action) = unquote_script(self.source, action_node) else {
            return true;
        };
        let trimmed = action.trim();
        if trimmed.is_empty() || trimmed == "-" {
            return false;
        }
        let trap_shell = self.with_command_mutations(node, &[]);
        trap_action_can_mask_exit(&action, has_exit_sig, trap_shell.flags)
    }

    /// Whether `node` is a pure shell-builtin test (`[ ... ]`, `[[ ... ]]`, or a
    /// direct `test`/`[` invocation) whose lookup does not depend on `$PATH`.
    fn is_pure_builtin_test(self, mut node: Node<'_>) -> bool {
        while node.kind() == "redirected_statement" {
            let Some(body) = node.child_by_field_name("body") else {
                return false;
            };
            node = body;
        }
        if node.kind() == "test_command" {
            return true;
        }
        if node.kind() != "command" || has_unexpected_command_child(node) {
            return false;
        }
        let word_nodes = command_word_nodes(node);
        word_nodes
            .first()
            .and_then(|first| self.plain_arg(node, *first))
            .is_some_and(|head| matches!(head, "test" | "["))
    }

    /// Whether this is a test or a search, whose failure is a result by itself.
    fn searches(self, node: Node<'_>) -> bool {
        match node.kind() {
            "test_command" => !self.non_bash() || !test_command_non_posix(self.source, node),
            "redirected_statement" => {
                let body = node.child_by_field_name("body");
                self.check_redirects(node, body).is_none()
                    && redirect_parts(node)
                        .iter()
                        .all(|part| is_safe_negated_redirect(self.source, *part))
                    && body.is_some_and(|inner| self.searches(inner))
            }
            "pipeline" => {
                let (all_stages, lifted_redirects) = pipeline_parts(node);
                lifted_redirects.into_iter().all(|(outer, target)| {
                    self.check_redirects(outer, target).is_none()
                        && redirect_parts(outer)
                            .iter()
                            .all(|part| is_safe_negated_redirect(self.source, *part))
                }) && all_stages.split_last().is_some_and(|((last, _), earlier)| {
                    self.searches(*last) && earlier.iter().all(|(stage, _)| self.quiet(*stage))
                })
            }
            "command" => self.search_command(node),
            _ => false,
        }
    }

    fn command_wrapper_has_short_p(
        self,
        cmd: Node<'_>,
        word_nodes: &[Node<'_>],
        start: usize,
    ) -> bool {
        for &word in &word_nodes[start + 1..] {
            let Some(arg) = self.plain_arg(cmd, word) else {
                return true;
            };
            if arg == "--" || arg == "-" || !arg.starts_with('-') {
                break;
            }
            if is_short(arg, 'p') {
                return true;
            }
        }
        false
    }

    fn unwrap_search_wrappers(
        self,
        node: Node<'_>,
        word_nodes: &[Node<'_>],
    ) -> Option<(usize, bool)> {
        let mut start = 0;
        let mut saw_env = false;
        loop {
            let head = self.plain_arg(node, *word_nodes.get(start)?)?;
            let next = match head {
                "command" if !saw_env => {
                    if self.command_wrapper_has_short_p(node, word_nodes, start) {
                        return None;
                    }
                    self.unwrap_command_wrapper(node, word_nodes, start)?
                }
                "builtin" if !saw_env && !self.non_bash() => {
                    let next = self.unwrap_builtin_wrapper(node, word_nodes, start)?;
                    let target = self.plain_arg(node, *word_nodes.get(next)?)?;
                    if !matches!(target, "test" | "[" | "type" | "kill" | "command") {
                        return None;
                    }
                    next
                }
                "env" => {
                    let (next, _) = self.unwrap_env(node, word_nodes, start, false)?;
                    saw_env = true;
                    next
                }
                _ => break,
            };
            if next == start {
                break;
            }
            start = next;
        }
        Some((start, saw_env))
    }

    fn search_command(self, node: Node<'_>) -> bool {
        if has_unexpected_command_child(node) || command_has_shell_hook(self.source, node) {
            return false;
        }
        if named(node).into_iter().any(|child| {
            child.kind().ends_with("_redirect") && !is_safe_negated_redirect(self.source, child)
        }) {
            return false;
        }
        let word_nodes = command_word_nodes(node);
        if word_nodes.is_empty() {
            return false;
        }
        if self.non_bash()
            && word_nodes.iter().any(|word| {
                is_translated_string_arg(node, *word)
                    || node_has_non_posix_word_feature(self.source, *word)
            })
        {
            return false;
        }
        let Some((start, saw_env)) = self.unwrap_search_wrappers(node, &word_nodes) else {
            return false;
        };
        let Some(head) = word_nodes
            .get(start)
            .and_then(|word| self.plain_arg(node, *word))
        else {
            return false;
        };
        if self.non_bash()
            && matches!(head, "test" | "[")
            && (children(node)
                .into_iter()
                .any(|child| !child.is_named() && child.kind() == "==")
                || test_args_non_posix(self.source, &word_nodes[start + 1..]))
        {
            return false;
        }
        if self.non_bash()
            && head == "type"
            && word_nodes[start + 1..].iter().any(|word| {
                static_word_text_decoded(self.source, *word).is_none_or(|arg| arg.starts_with('-'))
            })
        {
            return false;
        }
        let mut words = Vec::with_capacity(word_nodes.len() - start);
        words.push(head);
        for word in &word_nodes[start + 1..] {
            words.push(unquote(&self.source[word.byte_range()]));
        }
        match words.as_slice() {
            ["git", "diff" | "grep", ..] => true,
            ["kill", "-0", ..] => {
                let tail = &word_nodes[start + 2..];
                !(self.non_bash()
                    && (tail.iter().any(|word| {
                        static_word_text_decoded(self.source, *word).as_deref() == Some("--")
                            || (word.kind() != "string"
                                && static_word_text_decoded(self.source, *word).is_none()
                                && &self.source[word.byte_range()] != "$$")
                    }) || (tail.len() >= 2
                        && tail[..tail.len() - 1].iter().any(|word| {
                            static_word_text_decoded(self.source, *word)
                                .is_none_or(|arg| arg.starts_with('-'))
                        }))))
            }
            ["command", opt, ..]
                if !saw_env
                    && !is_short(opt, 'p')
                    && (is_short(opt, 'v') || is_short(opt, 'V')) =>
            {
                true
            }
            [name, ..] => {
                !(saw_env && matches!(*name, "command" | "builtin" | "type"))
                    && (SEARCHES.contains(name) || FILTERS.contains(name))
            }
            _ => false,
        }
    }

    fn command_has_verbose_env(self, node: Node<'_>) -> bool {
        let words = command_word_nodes(node);
        let mut start = 0;
        while let Some(head) = words.get(start).and_then(|w| self.plain_arg(node, *w)) {
            let next = match base(head) {
                "command" => self.unwrap_command_wrapper(node, &words, start),
                "builtin" => self.unwrap_builtin_wrapper(node, &words, start),
                "env" => match self.unwrap_env(node, &words, start, true) {
                    Some((n, false)) => Some(n),
                    _ => return true,
                },
                _ => break,
            };
            let Some(next) = next.filter(|&n| n != start) else {
                break;
            };
            start = next;
        }
        false
    }

    fn negated_can_write_stderr(self, node: Node<'_>, in_earlier_stage: bool) -> bool {
        if cmd_subst_inner_matches(self.source, node, |_, n| self.subtree_can_write_stderr(n)) {
            return true;
        }
        if in_earlier_stage {
            let mut probe = SHELL_PIPED_STDERR;
            apply_stdio_sinks(&mut probe, self.source, &collect_stdio_redirects(node));
            if probe & SHELL_PIPED_STDOUT != 0 {
                return true;
            }
        }
        match node.kind() {
            "redirected_statement" => node
                .child_by_field_name("body")
                .is_some_and(|b| self.negated_can_write_stderr(b, in_earlier_stage)),
            "pipeline" => {
                pipeline_parts(node)
                    .0
                    .split_last()
                    .is_some_and(|(&(last, _), earlier)| {
                        self.negated_can_write_stderr(last, in_earlier_stage)
                            || earlier
                                .iter()
                                .any(|&(s, _)| self.negated_can_write_stderr(s, true))
                    })
            }
            "command" => self.command_has_verbose_env(node),
            _ => false,
        }
    }

    fn is_silent_kill_args(self, args: &[Node<'_>]) -> bool {
        let dec = |n| static_word_text_decoded(self.source, n);
        match args {
            [opt, pid] if dec(*opt).as_deref() == Some("-0") => {
                &self.source[pid.byte_range()] == "$$"
                    || (!has_unquoted_brace_or_glob(self.source, *pid)
                        && !has_unquoted_expansion(*pid)
                        && leading_static_prefix_char(self.source, *pid)
                            .is_some_and(|ch| ch != '-'))
            }
            [opt, sep, _] => {
                !self.non_bash()
                    && dec(*opt).as_deref() == Some("-0")
                    && dec(*sep).as_deref() == Some("--")
            }
            _ => false,
        }
    }

    /// Whether a negated search command cannot write to stdout on match (so an
    /// enclosing pipeline's early-closing reader cannot trigger `SIGPIPE` -> 141
    /// -> `!` inverting to exit 0).
    fn is_silent_negated_command(self, node: Node<'_>) -> bool {
        match node.kind() {
            "test_command" => true,
            "redirected_statement" => node
                .child_by_field_name("body")
                .is_some_and(|body| self.is_silent_negated_command(body)),
            "pipeline" => pipeline_parts(node)
                .0
                .last()
                .is_some_and(|&(last, _)| self.is_silent_negated_command(last)),
            "command" => {
                if self.command_has_verbose_env(node) {
                    return false;
                }
                let word_nodes = command_word_nodes(node);
                let Some((start, saw_env)) = self.unwrap_search_wrappers(node, &word_nodes) else {
                    return false;
                };
                let Some(head) = word_nodes
                    .get(start)
                    .and_then(|word| self.plain_arg(node, *word))
                else {
                    return false;
                };
                let args = &word_nodes[start + 1..];
                let hm = self.home_mutated();
                match head {
                    "test" => true,
                    "[" => {
                        !saw_env
                            || (args.len() >= 2
                                && args
                                    .last()
                                    .and_then(|a| static_word_text_decoded(self.source, *a))
                                    .as_deref()
                                    == Some("]"))
                    }
                    "kill" => self.is_silent_kill_args(args),
                    "grep" | "egrep" | "fgrep" => {
                        scan_quiet_flag(self.source, node, args, GREP_QUIET_SPEC, hm)
                    }
                    "rg" => scan_quiet_flag(self.source, node, args, RG_QUIET_SPEC, hm),
                    "cmp" => scan_quiet_flag(self.source, node, args, CMP_QUIET_SPEC, hm),
                    "diff" => scan_quiet_flag(self.source, node, args, DIFF_QUIET_SPEC, hm),
                    "git" => match args
                        .first()
                        .and_then(|sub| static_word_text_decoded(self.source, *sub))
                        .as_deref()
                    {
                        Some("diff") => {
                            scan_quiet_flag(self.source, node, &args[1..], GIT_DIFF_QUIET_SPEC, hm)
                        }
                        Some("grep") => {
                            scan_quiet_flag(self.source, node, &args[1..], GIT_GREP_QUIET_SPEC, hm)
                        }
                        _ => false,
                    },
                    _ => false,
                }
            }
            _ => false,
        }
    }

    /// Unwrap only `command` (non-lookup) and `builtin` — never `env`, which
    /// runs an external process and cannot invoke the shell's `exit` builtin.
    fn unwrap_builtin(self, node: Node<'_>) -> Option<Vec<Node<'_>>> {
        if node.kind() != "command"
            || has_unexpected_command_child(node)
            || command_has_shell_hook(self.source, node)
        {
            return None;
        }
        // Any redirect or prefix assignment on `exit` can fail to open before `exit` runs
        // or evaluate a substitution that overwrites `$?`.
        if named(node).into_iter().any(|child| {
            child.kind() == "variable_assignment" || child.kind().ends_with("_redirect")
        }) {
            return None;
        }
        let word_nodes = command_word_nodes(node);
        let mut start = 0;
        loop {
            let head = self.plain_arg(node, *word_nodes.get(start)?)?;
            let next = match head {
                "command" => self.unwrap_command_wrapper(node, &word_nodes, start)?,
                "builtin" if !self.non_bash() => {
                    self.unwrap_builtin_wrapper(node, &word_nodes, start)?
                }
                _ => break,
            };
            if next == start {
                break;
            }
            start = next;
        }
        self.plain_arg(node, *word_nodes.get(start)?)?;
        Some(word_nodes[start..].to_vec())
    }

    /// Whether this is `exit` with a literal non-zero exit code.
    fn fails(self, node: Node<'_>) -> bool {
        if node.kind() == "redirected_statement" {
            return !continues(node)
                && !has_substitution(self.source, node)
                && redirect_parts(node)
                    .iter()
                    .all(|part| is_safe_exit_redirect(self.source, *part))
                && node
                    .child_by_field_name("body")
                    .is_some_and(|body| self.fails(body));
        }
        if !self.substitutions_are_quiet(node) {
            return false;
        }
        let Some(word_nodes) = self.unwrap_builtin(node) else {
            return false;
        };
        if word_nodes.len() != 2 {
            return false;
        }
        if self.plain_arg(node, word_nodes[0]) != Some("exit") {
            return false;
        }
        self.plain_arg(node, word_nodes[1])
            .and_then(|code| code.parse::<u8>().ok())
            .is_some_and(|code| code != 0)
    }

    /// Whether this ends the script with a failure after another one failed.
    fn exits(self, node: Node<'_>) -> bool {
        match node.kind() {
            "redirected_statement" => {
                !continues(node)
                    && !has_substitution(self.source, node)
                    && redirect_parts(node)
                        .iter()
                        .all(|part| is_safe_exit_redirect(self.source, *part))
                    && node
                        .child_by_field_name("body")
                        .is_some_and(|body| self.exits(body))
            }
            "command" => {
                if self.fails(node) {
                    return true;
                }
                if has_substitution(self.source, node) {
                    return false;
                }
                let Some(word_nodes) = self.unwrap_builtin(node) else {
                    return false;
                };
                if self.plain_arg(node, word_nodes[0]) != Some("exit") {
                    return false;
                }
                match word_nodes.as_slice() {
                    [_] => true,
                    [_, arg] => matches!(&self.source[arg.byte_range()], "$?" | "\"$?\""),
                    _ => false,
                }
            }
            "compound_statement" => {
                if children(node).first().map(Node::kind) != Some("{")
                    || children(node).iter().any(|child| child.kind() == "&")
                {
                    return false;
                }
                let statements = named(node);
                let Some((last, earlier)) = statements.split_last() else {
                    return false;
                };
                let mut inner = self;
                for &stmt in earlier {
                    if !inner.quiet(stmt) {
                        return false;
                    }
                    inner.record_prelude_effects(stmt);
                }
                inner.fails(*last)
            }
            _ => false,
        }
    }

    /// Whether `node` is an unwrapped, plain `set` builtin call.
    fn is_plain_set(self, node: Node<'_>) -> bool {
        if node.kind() != "command"
            || has_unexpected_command_child(node)
            || command_has_shell_hook(self.source, node)
        {
            return false;
        }
        if named(node).into_iter().any(|child| {
            child.kind() == "variable_assignment" || child.kind().ends_with("_redirect")
        }) {
            return false;
        }
        let word_nodes = command_word_nodes(node);
        word_nodes
            .first()
            .and_then(|first| self.plain_arg(node, *first))
            == Some("set")
            && word_nodes[1..]
                .iter()
                .all(|word| self.plain_arg(node, *word).is_some())
    }

    fn plain_words(self, node: Node<'_>) -> Vec<&'a str> {
        command_word_nodes(node)
            .into_iter()
            .filter_map(|word| self.plain_arg(node, word))
            .collect()
    }

    fn plain_arg(self, cmd: Node<'_>, arg: Node<'_>) -> Option<&'a str> {
        (!is_translated_string_arg(cmd, arg))
            .then(|| plain_word(self.source, arg))
            .flatten()
    }

    /// Strip `command`, `builtin` and `env` execution wrappers, rejecting
    /// partially quoted or backslash-escaped command names (`\eval`, `e"val"`).
    fn unwrapped<'b>(self, node: Node<'b>) -> Option<(Vec<&'a str>, Vec<Node<'b>>)> {
        if node.kind() != "command"
            || has_unexpected_command_child(node)
            || command_has_shell_hook(self.source, node)
        {
            return None;
        }
        let word_nodes = command_word_nodes(node);
        if word_nodes.is_empty() {
            return Some((Vec::new(), Vec::new()));
        }
        let mut start = 0;
        loop {
            let head = self.plain_arg(node, *word_nodes.get(start)?)?;
            let next = match base(head) {
                "command" => self.unwrap_command_wrapper(node, &word_nodes, start)?,
                "builtin" => self.unwrap_builtin_wrapper(node, &word_nodes, start)?,
                "env" => self.unwrap_env(node, &word_nodes, start, true)?.0,
                _ => break,
            };
            if next == start {
                break;
            }
            start = next;
        }
        let head = self.plain_arg(node, word_nodes[start])?;
        let mut words = Vec::with_capacity(word_nodes.len() - start);
        words.push(head);
        for word in &word_nodes[start + 1..] {
            words.push(unquote(&self.source[word.byte_range()]));
        }
        Some((words, word_nodes[start..].to_vec()))
    }

    /// Strip `command`, `builtin`, `env`, and transparent exec wrappers
    /// (`timeout`, `nice`, `stdbuf`, `nohup`, `setsid`, `sudo`, `doas`, `xargs`,
    /// `ionice`, `taskset`, `chrt`, `prlimit`, `setarch`, `linux32`, `linux64`, `flock`).
    fn unwrap_exec_wrappers(self, node: Node<'_>) -> Option<(usize, Vec<Node<'_>>)> {
        if node.kind() != "command"
            || has_unexpected_command_child(node)
            || command_has_shell_hook(self.source, node)
        {
            return None;
        }
        let word_nodes = command_word_nodes(node);
        if word_nodes.is_empty() {
            return Some((0, Vec::new()));
        }
        let start = self.unwrap_exec_wrappers_slice(node, &word_nodes)?;
        Some((start, word_nodes))
    }

    fn unwrap_exec_wrappers_slice(self, cmd: Node<'_>, word_nodes: &[Node<'_>]) -> Option<usize> {
        let mut start = 0;
        let mut saw_xargs = false;
        loop {
            let head = self.plain_arg(cmd, *word_nodes.get(start)?)?;
            let head_base = base(head);
            let is_wrapper = matches!(
                head_base,
                "command"
                    | "builtin"
                    | "env"
                    | "timeout"
                    | "nice"
                    | "stdbuf"
                    | "nohup"
                    | "setsid"
                    | "sudo"
                    | "doas"
                    | "xargs"
                    | "ionice"
                    | "taskset"
                    | "chrt"
                    | "prlimit"
                    | "setarch"
                    | "flock"
            ) || is_setarch_arch(head_base);
            if !is_wrapper {
                break;
            }
            if saw_xargs {
                return None;
            }
            let next = match head_base {
                "command" => self.unwrap_command_wrapper(cmd, word_nodes, start)?,
                "builtin" => self.unwrap_builtin_wrapper(cmd, word_nodes, start)?,
                "env" => self.unwrap_env(cmd, word_nodes, start, true)?.0,
                "timeout" => self.unwrap_timeout(cmd, word_nodes, start)?,
                "nice" => self.unwrap_nice(cmd, word_nodes, start)?,
                "stdbuf" => self.unwrap_stdbuf(cmd, word_nodes, start)?,
                "nohup" => self.unwrap_nohup(cmd, word_nodes, start)?,
                "setsid" => self.unwrap_setsid(cmd, word_nodes, start)?,
                "sudo" => self.unwrap_sudo(cmd, word_nodes, start)?,
                "doas" => self.unwrap_doas(cmd, word_nodes, start)?,
                "xargs" => {
                    let unwrapped = self.unwrap_xargs(cmd, word_nodes, start)?;
                    if unwrapped != start {
                        saw_xargs = true;
                    }
                    unwrapped
                }
                "ionice" => self.unwrap_ionice(cmd, word_nodes, start)?,
                "taskset" => self.unwrap_taskset(cmd, word_nodes, start)?,
                "chrt" => self.unwrap_chrt(cmd, word_nodes, start)?,
                "prlimit" => self.unwrap_prlimit(cmd, word_nodes, start)?,
                "setarch" => self.unwrap_setarch(cmd, word_nodes, start, true)?,
                arch if is_setarch_arch(arch) => {
                    self.unwrap_setarch(cmd, word_nodes, start, false)?
                }
                "flock" => self.unwrap_flock(cmd, word_nodes, start)?,
                _ => break,
            };
            if next == start {
                break;
            }
            start = next;
        }
        let final_head = base(self.plain_arg(cmd, *word_nodes.get(start)?)?);
        if saw_xargs
            && (is_find(final_head)
                || is_awk(final_head)
                || is_sed(final_head)
                || is_rg(final_head)
                || is_sort(final_head)
                || is_split(final_head)
                || is_posix_shell(final_head)
                || is_opaque_shell(final_head)
                || is_rejected_builtin(final_head)
                || matches!(final_head, "coproc" | "test" | "["))
        {
            return None;
        }
        Some(start)
    }

    fn unwrap_command_wrapper(
        self,
        cmd: Node<'_>,
        word_nodes: &[Node<'_>],
        start: usize,
    ) -> Option<usize> {
        let mut i = start + 1;
        let mut lookup = false;
        while i < word_nodes.len() {
            let arg = self.plain_arg(cmd, word_nodes[i])?;
            if arg == "--" {
                i += 1;
                break;
            }
            if arg == "-" || !arg.starts_with('-') {
                break;
            }
            if arg.starts_with("--") || arg.chars().skip(1).any(|ch| !matches!(ch, 'p' | 'v' | 'V'))
            {
                return None;
            }
            if is_short(arg, 'v') || is_short(arg, 'V') {
                lookup = true;
            }
            i += 1;
        }
        if lookup {
            return (i < word_nodes.len()).then_some(start);
        }
        (i < word_nodes.len()).then_some(i)
    }

    fn unwrap_builtin_wrapper(
        self,
        cmd: Node<'_>,
        word_nodes: &[Node<'_>],
        start: usize,
    ) -> Option<usize> {
        let mut i = start + 1;
        if i < word_nodes.len() && self.plain_arg(cmd, word_nodes[i])? == "--" {
            i += 1;
        }
        let next = self.plain_arg(cmd, *word_nodes.get(i)?)?;
        if next.starts_with('-') {
            return None;
        }
        Some(i)
    }

    fn unwrap_env(
        self,
        cmd: Node<'_>,
        word_nodes: &[Node<'_>],
        start: usize,
        allow_chdir: bool,
    ) -> Option<(usize, bool)> {
        let mut i = start + 1;
        let mut end_opts = false;
        let mut verbose = false;
        while i < word_nodes.len() {
            if !end_opts {
                if let Some(arg) = self.plain_arg(cmd, word_nodes[i]) {
                    if arg == "--" || arg == "-" {
                        end_opts = true;
                        i += 1;
                        continue;
                    }
                    if arg.starts_with("--") {
                        if arg == "--debug" {
                            verbose = true;
                            i += 1;
                            continue;
                        }
                        if arg == "--ignore-environment"
                            || (allow_chdir && arg.starts_with("--chdir="))
                        {
                            i += 1;
                            continue;
                        }
                        if let Some(var) = arg.strip_prefix("--unset=") {
                            if !is_valid_env_name(var) {
                                return None;
                            }
                            i += 1;
                            continue;
                        }
                        if arg == "--unset" {
                            let var = self.plain_arg(cmd, *word_nodes.get(i + 1)?)?;
                            if !is_valid_env_name(var) {
                                return None;
                            }
                            i += 2;
                            continue;
                        }
                        if allow_chdir && arg == "--chdir" {
                            self.plain_arg(cmd, *word_nodes.get(i + 1)?)?;
                            i += 2;
                            continue;
                        }
                        return None;
                    }
                    if let Some(flags) = arg.strip_prefix('-') {
                        let mut consumed_arg = false;
                        let mut chars = flags.chars();
                        while let Some(ch) = chars.next() {
                            match ch {
                                'i' => {}
                                'v' => verbose = true,
                                'u' => {
                                    let var = if chars.as_str().is_empty() {
                                        consumed_arg = true;
                                        self.plain_arg(cmd, *word_nodes.get(i + 1)?)?
                                    } else {
                                        chars.as_str()
                                    };
                                    if !is_valid_env_name(var) {
                                        return None;
                                    }
                                    break;
                                }
                                'C' if allow_chdir => {
                                    if chars.as_str().is_empty() {
                                        self.plain_arg(cmd, *word_nodes.get(i + 1)?)?;
                                        consumed_arg = true;
                                    }
                                    break;
                                }
                                _ => return None,
                            }
                        }
                        i += 1 + usize::from(consumed_arg);
                        continue;
                    }
                } else {
                    match env_assignment_kind(self.source, cmd, word_nodes[i]) {
                        EnvAssign::Safe => {
                            end_opts = true;
                            i += 1;
                            continue;
                        }
                        EnvAssign::Unsafe | EnvAssign::NotAssign => return None,
                    }
                }
            }
            match env_assignment_kind(self.source, cmd, word_nodes[i]) {
                EnvAssign::Safe => {
                    end_opts = true;
                    i += 1;
                }
                EnvAssign::Unsafe => return None,
                EnvAssign::NotAssign => break,
            }
        }
        (i < word_nodes.len()).then_some((i, verbose))
    }

    fn unwrap_timeout(self, cmd: Node<'_>, word_nodes: &[Node<'_>], start: usize) -> Option<usize> {
        let mut i = start + 1;
        while i < word_nodes.len() {
            let arg = self.plain_arg(cmd, word_nodes[i])?;
            if arg == "--" {
                i += 1;
                break;
            }
            if arg == "-" || !arg.starts_with('-') {
                break;
            }
            if arg.starts_with("--") {
                if matches!(arg, "--preserve-status" | "--foreground" | "--verbose")
                    || arg.starts_with("--kill-after=")
                    || arg.starts_with("--signal=")
                {
                    i += 1;
                    continue;
                }
                if matches!(arg, "--kill-after" | "--signal") {
                    self.plain_arg(cmd, *word_nodes.get(i + 1)?)?;
                    i += 2;
                    continue;
                }
                return None;
            }
            let mut consumed_arg = false;
            let mut chars = arg[1..].chars();
            while let Some(ch) = chars.next() {
                match ch {
                    'v' => {}
                    'k' | 's' => {
                        if chars.as_str().is_empty() {
                            self.plain_arg(cmd, *word_nodes.get(i + 1)?)?;
                            consumed_arg = true;
                        }
                        break;
                    }
                    _ => return None,
                }
            }
            i += 1 + usize::from(consumed_arg);
        }
        // Duration operand must be a plain static word.
        self.plain_arg(cmd, *word_nodes.get(i)?)?;
        i += 1;
        (i < word_nodes.len()).then_some(i)
    }

    fn unwrap_nice(self, cmd: Node<'_>, word_nodes: &[Node<'_>], start: usize) -> Option<usize> {
        let mut i = start + 1;
        while i < word_nodes.len() {
            let arg = self.plain_arg(cmd, word_nodes[i])?;
            if arg == "--" {
                i += 1;
                break;
            }
            if arg == "-" || !arg.starts_with('-') {
                break;
            }
            if matches!(arg, "-n" | "--adjustment") {
                self.plain_arg(cmd, *word_nodes.get(i + 1)?)?;
                i += 2;
                continue;
            }
            if (arg.starts_with("-n") && arg.len() > 2)
                || arg.starts_with("--adjustment=")
                || arg
                    .strip_prefix("--")
                    .or_else(|| arg.strip_prefix("-+"))
                    .or_else(|| arg.strip_prefix('-'))
                    .is_some_and(|digits| {
                        !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
                    })
            {
                i += 1;
                continue;
            }
            return None;
        }
        (i < word_nodes.len()).then_some(i)
    }

    fn unwrap_stdbuf(self, cmd: Node<'_>, word_nodes: &[Node<'_>], start: usize) -> Option<usize> {
        let mut i = start + 1;
        while i < word_nodes.len() {
            let arg = self.plain_arg(cmd, word_nodes[i])?;
            if arg == "--" {
                i += 1;
                break;
            }
            if arg == "-" || !arg.starts_with('-') {
                break;
            }
            if matches!(arg, "-i" | "-o" | "-e" | "--input" | "--output" | "--error") {
                self.plain_arg(cmd, *word_nodes.get(i + 1)?)?;
                i += 2;
                continue;
            }
            if ((arg.starts_with("-i") || arg.starts_with("-o") || arg.starts_with("-e"))
                && arg.len() > 2)
                || arg.starts_with("--input=")
                || arg.starts_with("--output=")
                || arg.starts_with("--error=")
            {
                i += 1;
                continue;
            }
            return None;
        }
        (i < word_nodes.len()).then_some(i)
    }

    fn unwrap_nohup(self, cmd: Node<'_>, word_nodes: &[Node<'_>], start: usize) -> Option<usize> {
        let mut i = start + 1;
        if i < word_nodes.len() {
            let arg = self.plain_arg(cmd, word_nodes[i])?;
            if arg == "--" {
                i += 1;
            } else if arg.starts_with('-') && arg != "-" {
                return None;
            }
        }
        (i < word_nodes.len()).then_some(i)
    }

    fn unwrap_setsid(self, cmd: Node<'_>, word_nodes: &[Node<'_>], start: usize) -> Option<usize> {
        let mut i = start + 1;
        let mut waits = false;
        while i < word_nodes.len() {
            let arg = self.plain_arg(cmd, word_nodes[i])?;
            if arg == "--" {
                i += 1;
                break;
            }
            if arg == "-" || !arg.starts_with('-') {
                break;
            }
            if arg == "--wait" {
                waits = true;
                i += 1;
                continue;
            }
            if matches!(arg, "--ctty" | "--fork") {
                i += 1;
                continue;
            }
            if !arg.starts_with("--")
                && arg.len() > 1
                && arg[1..].chars().all(|ch| matches!(ch, 'c' | 'f' | 'w'))
            {
                if arg[1..].contains('w') {
                    waits = true;
                }
                i += 1;
                continue;
            }
            return None;
        }
        (waits && i < word_nodes.len()).then_some(i)
    }

    fn unwrap_sudo(self, cmd: Node<'_>, word_nodes: &[Node<'_>], start: usize) -> Option<usize> {
        let mut i = start + 1;
        let mut end_opts = false;
        while i < word_nodes.len() {
            if !end_opts {
                if let Some(arg) = self.plain_arg(cmd, word_nodes[i]) {
                    if arg == "--" {
                        end_opts = true;
                        i += 1;
                        continue;
                    }
                    if matches!(
                        arg,
                        "-n" | "--non-interactive"
                            | "-E"
                            | "--preserve-env"
                            | "-H"
                            | "--set-home"
                            | "-k"
                            | "-A"
                            | "--askpass"
                            | "-P"
                            | "--preserve-groups"
                    ) {
                        i += 1;
                        continue;
                    }
                    if matches!(
                        arg,
                        "-u" | "--user"
                            | "-g"
                            | "--group"
                            | "-C"
                            | "--close-from"
                            | "-D"
                            | "--chdir"
                            | "-p"
                            | "--prompt"
                            | "-h"
                            | "--host"
                            | "-r"
                            | "--role"
                            | "-t"
                            | "--type"
                    ) {
                        self.plain_arg(cmd, *word_nodes.get(i + 1)?)?;
                        i += 2;
                        continue;
                    }
                    if arg.starts_with("--user=")
                        || arg.starts_with("--group=")
                        || arg.starts_with("--close-from=")
                        || arg.starts_with("--chdir=")
                        || arg.starts_with("--prompt=")
                        || arg.starts_with("--host=")
                        || arg.starts_with("--role=")
                        || arg.starts_with("--type=")
                        || arg.starts_with("--preserve-env=")
                    {
                        i += 1;
                        continue;
                    }
                    if arg.starts_with('-') && arg != "-" {
                        return None;
                    }
                } else {
                    match env_assignment_kind(self.source, cmd, word_nodes[i]) {
                        EnvAssign::Safe => {
                            i += 1;
                            continue;
                        }
                        EnvAssign::Unsafe | EnvAssign::NotAssign => return None,
                    }
                }
            }
            match env_assignment_kind(self.source, cmd, word_nodes[i]) {
                EnvAssign::Safe => i += 1,
                EnvAssign::Unsafe => return None,
                EnvAssign::NotAssign => break,
            }
        }
        (i < word_nodes.len()).then_some(i)
    }

    fn unwrap_doas(self, cmd: Node<'_>, word_nodes: &[Node<'_>], start: usize) -> Option<usize> {
        let mut i = start + 1;
        while i < word_nodes.len() {
            let arg = self.plain_arg(cmd, word_nodes[i])?;
            if arg == "--" {
                i += 1;
                break;
            }
            if arg == "-" || !arg.starts_with('-') {
                break;
            }
            if arg == "-n" {
                i += 1;
                continue;
            }
            if arg == "-u" {
                self.plain_arg(cmd, *word_nodes.get(i + 1)?)?;
                i += 2;
                continue;
            }
            if arg.starts_with("-u") && arg.len() > 2 {
                i += 1;
                continue;
            }
            return None;
        }
        (i < word_nodes.len()).then_some(i)
    }

    fn unwrap_xargs(self, cmd: Node<'_>, word_nodes: &[Node<'_>], start: usize) -> Option<usize> {
        let mut i = start + 1;
        while i < word_nodes.len() {
            let arg = self.plain_arg(cmd, word_nodes[i])?;
            if arg == "--" {
                i += 1;
                break;
            }
            if arg == "-" || !arg.starts_with('-') {
                break;
            }
            if arg.starts_with("--") {
                i += self.parse_xargs_long_flag(cmd, arg, word_nodes, i)?;
                continue;
            }
            i += self.parse_xargs_short_flags(cmd, arg, word_nodes, i)?;
        }
        if i >= word_nodes.len() {
            return Some(start);
        }
        Some(i)
    }

    fn parse_xargs_long_flag(
        self,
        cmd: Node<'_>,
        arg: &'a str,
        word_nodes: &[Node<'_>],
        i: usize,
    ) -> Option<usize> {
        // Standalone `--eof` and `--max-lines` take optional attached arguments ONLY (`=...`),
        // never `word_nodes[i + 1]`. Reject `--no-run-if-empty`, `--replace`, and `--arg-file`.
        if matches!(
            arg,
            "--null" | "--verbose" | "--exit" | "--open-tty" | "--eof" | "--max-lines"
        ) || arg.starts_with("--max-args=")
            || arg.starts_with("--max-lines=")
            || arg.starts_with("--max-procs=")
            || arg.starts_with("--delimiter=")
            || arg.starts_with("--eof=")
            || arg.starts_with("--max-chars=")
        {
            return Some(1);
        }
        if matches!(
            arg,
            "--max-args" | "--max-procs" | "--delimiter" | "--max-chars"
        ) {
            self.plain_arg(cmd, *word_nodes.get(i + 1)?)?;
            return Some(2);
        }
        None
    }

    fn parse_xargs_short_flags(
        self,
        cmd: Node<'_>,
        arg: &'a str,
        word_nodes: &[Node<'_>],
        i: usize,
    ) -> Option<usize> {
        let mut consumed_arg = false;
        let mut chars = arg[1..].chars();
        while let Some(ch) = chars.next() {
            match ch {
                '0' | 't' | 'x' | 'o' => {}
                // `-e` and `-l` accept only an attached argument in GNU `xargs`, never `i + 1`.
                'e' | 'l' => break,
                'n' | 'L' | 'P' | 'd' | 'E' | 's' => {
                    if chars.as_str().is_empty() {
                        self.plain_arg(cmd, *word_nodes.get(i + 1)?)?;
                        consumed_arg = true;
                    }
                    break;
                }
                _ => return None,
            }
        }
        Some(1 + usize::from(consumed_arg))
    }

    fn unwrap_ionice(self, cmd: Node<'_>, word_nodes: &[Node<'_>], start: usize) -> Option<usize> {
        let mut i = start + 1;
        while i < word_nodes.len() {
            let arg = self.plain_arg(cmd, word_nodes[i])?;
            if arg == "--" {
                i += 1;
                break;
            }
            if arg == "-" || !arg.starts_with('-') {
                break;
            }
            if arg.starts_with("--") {
                if arg == "--ignore"
                    || arg.starts_with("--class=")
                    || arg.starts_with("--classdata=")
                {
                    i += 1;
                    continue;
                }
                if matches!(arg, "--class" | "--classdata") {
                    self.plain_arg(cmd, *word_nodes.get(i + 1)?)?;
                    i += 2;
                    continue;
                }
                return None;
            }
            let mut consumed_arg = false;
            let mut chars = arg[1..].chars();
            while let Some(ch) = chars.next() {
                match ch {
                    't' => {}
                    'c' | 'n' => {
                        if chars.as_str().is_empty() {
                            self.plain_arg(cmd, *word_nodes.get(i + 1)?)?;
                            consumed_arg = true;
                        }
                        break;
                    }
                    _ => return None,
                }
            }
            i += 1 + usize::from(consumed_arg);
        }
        (i < word_nodes.len()).then_some(i)
    }

    fn unwrap_taskset(self, cmd: Node<'_>, word_nodes: &[Node<'_>], start: usize) -> Option<usize> {
        let mut i = start + 1;
        while i < word_nodes.len() {
            let arg = self.plain_arg(cmd, word_nodes[i])?;
            if arg == "--" {
                i += 1;
                break;
            }
            if arg == "-" || !arg.starts_with('-') {
                break;
            }
            if matches!(arg, "--cpu-list" | "--all-tasks")
                || (!arg.starts_with("--")
                    && arg.len() > 1
                    && arg[1..].chars().all(|ch| matches!(ch, 'a' | 'c')))
            {
                i += 1;
                continue;
            }
            return None;
        }
        // Mask or CPU-list operand must be a plain static word.
        self.plain_arg(cmd, *word_nodes.get(i)?)?;
        i += 1;
        (i < word_nodes.len()).then_some(i)
    }

    fn unwrap_chrt(self, cmd: Node<'_>, word_nodes: &[Node<'_>], start: usize) -> Option<usize> {
        let mut i = start + 1;
        while i < word_nodes.len() {
            let arg = self.plain_arg(cmd, word_nodes[i])?;
            if arg == "--" {
                i += 1;
                break;
            }
            if arg == "-" || !arg.starts_with('-') {
                break;
            }
            if arg.starts_with("--") {
                if matches!(
                    arg,
                    "--all-tasks"
                        | "--batch"
                        | "--deadline"
                        | "--fifo"
                        | "--idle"
                        | "--other"
                        | "--reset-on-fork"
                        | "--rr"
                        | "--verbose"
                ) || arg.starts_with("--sched-runtime=")
                    || arg.starts_with("--sched-period=")
                    || arg.starts_with("--sched-deadline=")
                {
                    i += 1;
                    continue;
                }
                if matches!(
                    arg,
                    "--sched-runtime" | "--sched-period" | "--sched-deadline"
                ) {
                    self.plain_arg(cmd, *word_nodes.get(i + 1)?)?;
                    i += 2;
                    continue;
                }
                return None;
            }
            let mut consumed_arg = false;
            let mut chars = arg[1..].chars();
            while let Some(ch) = chars.next() {
                match ch {
                    'a' | 'b' | 'd' | 'f' | 'i' | 'o' | 'r' | 'R' | 'v' => {}
                    'T' | 'P' | 'D' => {
                        if chars.as_str().is_empty() {
                            self.plain_arg(cmd, *word_nodes.get(i + 1)?)?;
                            consumed_arg = true;
                        }
                        break;
                    }
                    _ => return None,
                }
            }
            i += 1 + usize::from(consumed_arg);
        }
        // Priority operand must be a plain static word.
        self.plain_arg(cmd, *word_nodes.get(i)?)?;
        i += 1;
        (i < word_nodes.len()).then_some(i)
    }

    fn unwrap_prlimit(self, cmd: Node<'_>, word_nodes: &[Node<'_>], start: usize) -> Option<usize> {
        let mut i = start + 1;
        while i < word_nodes.len() {
            let arg = self.plain_arg(cmd, word_nodes[i])?;
            if arg == "--" {
                i += 1;
                break;
            }
            if arg == "-" || !arg.starts_with('-') {
                break;
            }
            if arg.starts_with("--") {
                if matches!(arg, "--noheadings" | "--raw" | "--verbose")
                    || arg.starts_with("--output=")
                    || is_prlimit_resource_long(arg)
                {
                    i += 1;
                    continue;
                }
                if arg == "--output" {
                    self.plain_arg(cmd, *word_nodes.get(i + 1)?)?;
                    i += 2;
                    continue;
                }
                return None;
            }
            let mut consumed_arg = false;
            let mut chars = arg[1..].chars();
            let ch = chars.next()?;
            match ch {
                'o' => {
                    if chars.as_str().is_empty() {
                        self.plain_arg(cmd, *word_nodes.get(i + 1)?)?;
                        consumed_arg = true;
                    }
                }
                // All resource flags in `prlimit` accept optional attached args ONLY,
                // never consuming `word_nodes[i + 1]`.
                'c' | 'd' | 'e' | 'f' | 'i' | 'l' | 'm' | 'n' | 'q' | 'r' | 's' | 't' | 'u'
                | 'v' | 'w' | 'x' | 'y' => {}
                _ => return None,
            }
            i += 1 + usize::from(consumed_arg);
        }
        (i < word_nodes.len()).then_some(i)
    }

    fn unwrap_setarch(
        self,
        cmd: Node<'_>,
        word_nodes: &[Node<'_>],
        start: usize,
        is_setarch: bool,
    ) -> Option<usize> {
        let mut i = start + 1;
        let (next_i, saw_flags, saw_dashdash) = self.skip_setarch_flags(cmd, word_nodes, i)?;
        i = next_i;
        if is_setarch && !saw_dashdash {
            let arg = self.plain_arg(cmd, *word_nodes.get(i)?)?;
            if is_setarch_arch(arg) {
                i += 1;
                let (after_i, _, _) = self.skip_setarch_flags(cmd, word_nodes, i)?;
                i = after_i;
            } else if !saw_flags {
                return None;
            }
        }
        (i < word_nodes.len()).then_some(i)
    }

    fn skip_setarch_flags(
        self,
        cmd: Node<'_>,
        word_nodes: &[Node<'_>],
        mut i: usize,
    ) -> Option<(usize, bool, bool)> {
        let mut saw_flags = false;
        let mut saw_dashdash = false;
        while i < word_nodes.len() {
            let arg = self.plain_arg(cmd, word_nodes[i])?;
            if arg == "--" {
                saw_dashdash = true;
                i += 1;
                break;
            }
            if arg == "-" || !arg.starts_with('-') {
                break;
            }
            if matches!(
                arg,
                "--32bit"
                    | "--fdpic-funcptrs"
                    | "--short-inode"
                    | "--addr-compat-layout"
                    | "--addr-no-randomize"
                    | "--whole-seconds"
                    | "--sticky-timeouts"
                    | "--read-implies-exec"
                    | "--mmap-page-zero"
                    | "--3gb"
                    | "--4gb"
                    | "--uname-2.6"
                    | "--verbose"
            ) || (!arg.starts_with("--")
                && arg.len() > 1
                && arg[1..].chars().all(|ch| {
                    matches!(
                        ch,
                        'B' | 'F' | 'I' | 'L' | 'R' | 'S' | 'T' | 'X' | 'Z' | '3' | 'v'
                    )
                }))
            {
                saw_flags = true;
                i += 1;
                continue;
            }
            return None;
        }
        Some((i, saw_flags, saw_dashdash))
    }

    fn unwrap_flock(self, cmd: Node<'_>, word_nodes: &[Node<'_>], start: usize) -> Option<usize> {
        let mut i = start + 1;
        while i < word_nodes.len() {
            let arg = self.plain_arg(cmd, word_nodes[i])?;
            if arg == "--" {
                i += 1;
                break;
            }
            if arg == "-" || !arg.starts_with('-') {
                break;
            }
            if arg.starts_with("--") {
                if matches!(
                    arg,
                    "--shared"
                        | "--exclusive"
                        | "--nonblock"
                        | "--close"
                        | "--no-fork"
                        | "--verbose"
                ) || arg.starts_with("--timeout=")
                {
                    i += 1;
                    continue;
                }
                if arg == "--timeout" {
                    self.plain_arg(cmd, *word_nodes.get(i + 1)?)?;
                    i += 2;
                    continue;
                }
                return None;
            }
            let mut consumed_arg = false;
            let mut chars = arg[1..].chars();
            while let Some(ch) = chars.next() {
                match ch {
                    's' | 'x' | 'n' | 'o' | 'F' => {}
                    'w' => {
                        if chars.as_str().is_empty() {
                            self.plain_arg(cmd, *word_nodes.get(i + 1)?)?;
                            consumed_arg = true;
                        }
                        break;
                    }
                    _ => return None,
                }
            }
            i += 1 + usize::from(consumed_arg);
        }
        // Consume the `<file>` operand; reject dynamic/flag-like lock paths and
        // reject `-c` / `--command` (or any flag) appearing after `<file>`.
        let file_node = *word_nodes.get(i)?;
        if is_translated_string_arg(cmd, file_node)
            || has_unquoted_brace_or_glob(self.source, file_node)
            || has_unquoted_tilde(self.source, file_node, false)
        {
            return None;
        }
        let file_text = static_word_text(self.source, file_node)?;
        if file_text.starts_with('-') {
            return None;
        }
        i += 1;
        let next_cmd = self.plain_arg(cmd, *word_nodes.get(i)?)?;
        if next_cmd.starts_with('-') {
            return None;
        }
        Some(i)
    }
}

fn is_prlimit_resource_long(arg: &str) -> bool {
    let flag = arg.split_once('=').map_or(arg, |(name, _)| name);
    matches!(
        flag,
        "--as"
            | "--core"
            | "--cpu"
            | "--data"
            | "--fsize"
            | "--locks"
            | "--memlock"
            | "--msgqueue"
            | "--nice"
            | "--nofile"
            | "--nproc"
            | "--rss"
            | "--rtprio"
            | "--rttime"
            | "--sigpending"
            | "--stack"
    )
}

fn is_setarch_arch(arg: &str) -> bool {
    matches!(
        arg,
        "uname26"
            | "linux32"
            | "linux64"
            | "i386"
            | "i486"
            | "i586"
            | "i686"
            | "athlon"
            | "x86_64"
            | "aarch64"
            | "arm64"
            | "armv7l"
            | "armv8l"
            | "arm"
            | "ppc"
            | "ppc64"
            | "ppc64le"
            | "s390"
            | "s390x"
            | "sparc"
            | "sparc64"
            | "mips"
            | "mips64"
            | "riscv32"
            | "riscv64"
            | "ia64"
            | "alpha"
            | "parisc"
            | "parisc64"
            | "loongarch64"
    )
}

fn is_safe_find_unary_predicate(flag: &str) -> bool {
    matches!(
        flag,
        "-name"
            | "-iname"
            | "-path"
            | "-ipath"
            | "-wholename"
            | "-iwholename"
            | "-regex"
            | "-iregex"
            | "-regextype"
            | "-type"
            | "-xtype"
            | "-maxdepth"
            | "-mindepth"
            | "-newer"
            | "-anewer"
            | "-cnewer"
            | "-perm"
            | "-size"
            | "-user"
            | "-group"
            | "-mtime"
            | "-mmin"
            | "-atime"
            | "-amin"
            | "-ctime"
            | "-cmin"
            | "-printf"
            | "-lname"
            | "-ilname"
            | "-inum"
            | "-links"
            | "-samefile"
            | "-uid"
            | "-gid"
            | "-fstype"
    )
}

fn is_safe_test_runner_flag(text: &str, allow_short_p: bool) -> bool {
    (allow_short_p
        && (matches!(text, "-p" | "--test" | "--bin" | "--example")
            || text.starts_with("--test=")
            || text.starts_with("--bin=")
            || text.starts_with("--example=")))
        || matches!(
            text,
            "--" | "--nocapture"
                | "--exact"
                | "--ignored"
                | "--include-ignored"
                | "--show-output"
                | "--quiet"
                | "--verbose"
                | "--lib"
                | "--bins"
                | "--tests"
                | "--all-targets"
                | "--all-features"
                | "--no-default-features"
                | "--locked"
                | "--offline"
                | "--release"
                | "--test-threads"
                | "--color"
                | "--features"
                | "--package"
                | "-q"
                | "-v"
        )
        || text.starts_with("--test-threads=")
        || text.starts_with("--color=")
        || text.starts_with("--features=")
        || text.starts_with("--package=")
}

fn is_value_taking_test_runner_flag(text: &str, allow_short_p: bool) -> bool {
    (allow_short_p && matches!(text, "-p" | "--test" | "--bin" | "--example"))
        || matches!(
            text,
            "--test-threads" | "--color" | "--features" | "--package"
        )
}

fn judge_awk(
    source: &str,
    cmd_node: Node<'_>,
    arg_nodes: &[Node<'_>],
    is_mawk: bool,
    home_mutated: bool,
) -> Hidden {
    let mut args = Vec::with_capacity(arg_nodes.len());
    for &arg_node in arg_nodes {
        if is_translated_string_arg(cmd_node, arg_node)
            || has_unquoted_brace_or_glob(source, arg_node)
            || has_unquoted_tilde(source, arg_node, !home_mutated)
        {
            return UNCLEAR;
        }
        let Some(text) = static_word_text(source, arg_node) else {
            return UNCLEAR;
        };
        args.push(text);
    }
    let mut i = 0;
    let mut end_opts = false;
    let mut saw_program = false;
    let mut first_positional: Option<&str> = None;
    while i < args.len() {
        let arg = args[i].as_str();
        if !end_opts && arg == "--" {
            end_opts = true;
            i += 1;
            continue;
        }
        if !end_opts && arg.starts_with("--") {
            if is_mawk {
                return UNCLEAR;
            }
            let Some(step) =
                parse_awk_long_flag(source, arg, &args, arg_nodes, i, &mut saw_program)
            else {
                return UNCLEAR;
            };
            i += step;
            continue;
        }
        if !end_opts && arg.starts_with('-') && arg.len() > 1 {
            let Some(step) =
                parse_awk_short_flags(source, arg, &args, arg_nodes, i, is_mawk, &mut saw_program)
            else {
                return UNCLEAR;
            };
            i += step;
            continue;
        }
        if first_positional.is_none() {
            if !saw_program && has_unquoted_tilde(source, arg_nodes[i], false) {
                return UNCLEAR;
            }
            first_positional = Some(arg);
        }
        i += 1;
    }
    if !saw_program {
        let Some(prog) = first_positional else {
            return UNCLEAR;
        };
        if awk_script_can_exec(prog) {
            return UNCLEAR;
        }
    }
    None
}

fn parse_awk_long_flag(
    source: &str,
    arg: &str,
    args: &[String],
    arg_nodes: &[Node<'_>],
    i: usize,
    saw_program: &mut bool,
) -> Option<usize> {
    if matches!(
        arg,
        "--posix"
            | "--traditional"
            | "--re-interval"
            | "--characters-as-bytes"
            | "--bignum"
            | "--sandbox"
            | "--non-decimal-data"
            | "--csv"
    ) || arg.starts_with("--field-separator=")
        || arg.starts_with("--assign=")
    {
        return Some(1);
    }
    if matches!(arg, "--field-separator" | "--assign") {
        return (i + 1 < args.len()).then_some(2);
    }
    if let Some(prog) = arg.strip_prefix("--source=") {
        *saw_program = true;
        return (!awk_script_can_exec(prog)).then_some(1);
    }
    if arg == "--source" {
        let prog = args.get(i + 1)?;
        if has_unquoted_tilde(source, *arg_nodes.get(i + 1)?, false) {
            return None;
        }
        *saw_program = true;
        return (!awk_script_can_exec(prog)).then_some(2);
    }
    None
}

fn parse_awk_short_flags(
    source: &str,
    arg: &str,
    args: &[String],
    arg_nodes: &[Node<'_>],
    i: usize,
    is_mawk: bool,
    saw_program: &mut bool,
) -> Option<usize> {
    let mut consumed_arg = false;
    let mut chars = arg[1..].chars();
    while let Some(ch) = chars.next() {
        match ch {
            'b' | 'c' | 'k' | 'M' | 'n' | 'N' | 'O' | 'P' | 'S' | 't' if !is_mawk => {}
            'F' | 'v' => {
                if chars.as_str().is_empty() {
                    args.get(i + 1)?;
                    consumed_arg = true;
                }
                break;
            }
            'e' if !is_mawk => {
                let prog = if chars.as_str().is_empty() {
                    consumed_arg = true;
                    if has_unquoted_tilde(source, *arg_nodes.get(i + 1)?, false) {
                        return None;
                    }
                    args.get(i + 1)?.as_str()
                } else {
                    chars.as_str()
                };
                if awk_script_can_exec(prog) {
                    return None;
                }
                *saw_program = true;
                break;
            }
            _ => return None,
        }
    }
    Some(1 + usize::from(consumed_arg))
}

fn awk_script_can_exec(prog: &str) -> bool {
    prog.contains("system")
        || prog.contains("getline")
        || awk_has_pipe(prog)
        || awk_has_at_directive(prog)
}

fn awk_has_pipe(prog: &str) -> bool {
    let bytes = prog.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'|' {
            let run_start = i;
            while i < bytes.len() && bytes[i] == b'|' {
                i += 1;
            }
            let run_len = i - run_start;
            let followed_by_amp = bytes.get(i) == Some(&b'&');
            // Only an isolated `||` (logical OR) is safe; reject `|`, `|&`, `|||`, `||&`.
            if run_len != 2 || followed_by_amp {
                return true;
            }
            continue;
        }
        i += 1;
    }
    false
}

fn awk_has_at_directive(prog: &str) -> bool {
    let mut rest = prog;
    while let Some(pos) = rest.find('@') {
        rest = &rest[pos + 1..];
        let after = rest.trim_start_matches([' ', '\t', '\r', '\n', '\\']);
        if after.starts_with("include") || after.starts_with("load") {
            return true;
        }
        // GNU `gawk` indirect function calls (`@f(...)`, `@ f(...)`, `@arr[1](...)`)
        // can invoke `system()` through dynamically built strings.
        if after.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
            let mut tail = after
                .trim_start_matches(|c: char| c.is_ascii_alphanumeric() || c == '_' || c == ':');
            loop {
                tail = tail.trim_start_matches([' ', '\t', '\r', '\n', '\\']);
                if let Some(after_open) = tail.strip_prefix('[') {
                    let Some(after_close) = skip_awk_bracket_subscript(after_open) else {
                        return true;
                    };
                    tail = after_close;
                    continue;
                }
                break;
            }
            if tail.starts_with('(') {
                return true;
            }
        }
    }
    false
}

fn skip_awk_bracket_subscript(s: &str) -> Option<&str> {
    let mut depth = 1usize;
    let mut in_string = false;
    let mut chars = s.char_indices();
    while let Some((idx, ch)) = chars.next() {
        if in_string {
            if ch == '\\' {
                chars.next();
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '[' => depth += 1,
            ']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&s[idx + 1..]);
                }
            }
            _ => {}
        }
    }
    None
}

fn judge_sed(
    source: &str,
    cmd_node: Node<'_>,
    arg_nodes: &[Node<'_>],
    home_mutated: bool,
) -> Hidden {
    let mut args = Vec::with_capacity(arg_nodes.len());
    for &arg_node in arg_nodes {
        if is_translated_string_arg(cmd_node, arg_node)
            || has_unquoted_brace_or_glob(source, arg_node)
            || has_unquoted_tilde(source, arg_node, !home_mutated)
        {
            return UNCLEAR;
        }
        let Some(text) = static_word_text(source, arg_node) else {
            return UNCLEAR;
        };
        args.push(text);
    }
    let mut i = 0;
    let mut end_opts = false;
    let mut saw_expr = false;
    let mut first_positional: Option<&str> = None;
    while i < args.len() {
        let arg = args[i].as_str();
        if !end_opts && arg == "--" {
            end_opts = true;
            i += 1;
            continue;
        }
        if !end_opts && arg.starts_with("--") {
            let Some(step) = parse_sed_long_flag(source, arg, &args, arg_nodes, i, &mut saw_expr)
            else {
                return UNCLEAR;
            };
            i += step;
            continue;
        }
        if !end_opts && arg.starts_with('-') && arg.len() > 1 {
            let Some(step) = parse_sed_short_flags(source, arg, &args, arg_nodes, i, &mut saw_expr)
            else {
                return UNCLEAR;
            };
            i += step;
            continue;
        }
        if first_positional.is_none() {
            if !saw_expr && has_unquoted_tilde(source, arg_nodes[i], false) {
                return UNCLEAR;
            }
            first_positional = Some(arg);
        }
        i += 1;
    }
    if !saw_expr {
        let Some(script) = first_positional else {
            return UNCLEAR;
        };
        if sed_script_can_exec(script) {
            return UNCLEAR;
        }
    }
    None
}

fn parse_sed_long_flag(
    source: &str,
    arg: &str,
    args: &[String],
    arg_nodes: &[Node<'_>],
    i: usize,
    saw_expr: &mut bool,
) -> Option<usize> {
    if matches!(
        arg,
        "--quiet"
            | "--silent"
            | "--regexp-extended"
            | "--separate"
            | "--unbuffered"
            | "--null-data"
            | "--posix"
            | "--sandbox"
    ) || arg.starts_with("--line-length=")
    {
        return Some(1);
    }
    if arg == "--line-length" {
        return (i + 1 < args.len()).then_some(2);
    }
    if let Some(expr) = arg.strip_prefix("--expression=") {
        *saw_expr = true;
        return (!sed_script_can_exec(expr)).then_some(1);
    }
    if arg == "--expression" {
        let expr = args.get(i + 1)?;
        if has_unquoted_tilde(source, *arg_nodes.get(i + 1)?, false) {
            return None;
        }
        *saw_expr = true;
        return (!sed_script_can_exec(expr)).then_some(2);
    }
    None
}

fn parse_sed_short_flags(
    source: &str,
    arg: &str,
    args: &[String],
    arg_nodes: &[Node<'_>],
    i: usize,
    saw_expr: &mut bool,
) -> Option<usize> {
    let mut consumed_arg = false;
    let mut chars = arg[1..].chars();
    while let Some(ch) = chars.next() {
        match ch {
            'n' | 'E' | 'r' | 's' | 'u' | 'z' => {}
            'e' => {
                let expr = if chars.as_str().is_empty() {
                    consumed_arg = true;
                    if has_unquoted_tilde(source, *arg_nodes.get(i + 1)?, false) {
                        return None;
                    }
                    args.get(i + 1)?.as_str()
                } else {
                    chars.as_str()
                };
                if sed_script_can_exec(expr) {
                    return None;
                }
                *saw_expr = true;
                break;
            }
            _ => return None,
        }
    }
    Some(1 + usize::from(consumed_arg))
}

fn sed_script_can_exec(script: &str) -> bool {
    let mut rest = script;
    while !rest.is_empty() {
        rest = rest.trim_start_matches([' ', '\t', '\r', '\n', ';', '}']);
        if rest.is_empty() {
            return false;
        }
        if rest.starts_with('#') {
            rest = skip_to_newline(rest);
            continue;
        }
        if let Some(after_addr1) = skip_sed_address(rest) {
            let after_ws = after_addr1.trim_start_matches([' ', '\t']);
            if let Some(after_comma) = after_ws.strip_prefix(',') {
                let after_comma = after_comma.trim_start_matches([' ', '\t']);
                let Some(after_addr2) = skip_sed_address(after_comma) else {
                    return true;
                };
                rest = after_addr2;
            } else {
                rest = after_addr1;
            }
        }
        rest = rest.trim_start_matches([' ', '\t', '!']);
        let Some(cmd) = rest.chars().next() else {
            return false;
        };
        rest = &rest[cmd.len_utf8()..];
        match cmd {
            's' => {
                let Some((after, found_exec)) = skip_sed_subst(rest) else {
                    return true;
                };
                if found_exec {
                    return true;
                }
                rest = after;
            }
            'y' => {
                let Some(after) = skip_sed_translit(rest) else {
                    return true;
                };
                rest = after;
            }
            'a' | 'i' | 'c' => rest = skip_sed_text_arg(rest),
            'r' | 'R' | 'w' | 'W' => rest = skip_to_newline(rest),
            'b' | 't' | 'T' | ':' => rest = skip_sed_label(rest),
            '{' | 'd' | 'D' | 'g' | 'G' | 'h' | 'H' | 'n' | 'N' | 'p' | 'P' | 'x' | 'z' | '='
            | 'F' => {}
            'l' | 'L' | 'q' | 'Q' => {
                let trimmed = rest.trim_start_matches([' ', '\t', '\x0b', '\x0c']);
                if trimmed.starts_with(|c: char| c.is_ascii_digit()) {
                    rest = trimmed.trim_start_matches(|c: char| c.is_ascii_digit());
                }
            }
            'v' => {
                let trimmed = rest.trim_start_matches([' ', '\t', '\x0b', '\x0c']);
                if trimmed.starts_with(|c: char| c.is_ascii_digit()) {
                    let end = trimmed
                        .find([' ', '\t', '\x0b', '\x0c', '\r', '\n', ';', '}', '#'])
                        .unwrap_or(trimmed.len());
                    rest = &trimmed[end..];
                }
            }
            // Reject GNU `e` (execute command) and any unknown/unrecognized command.
            _ => return true,
        }
    }
    false
}

fn skip_to_newline(s: &str) -> &str {
    s.find('\n').map_or("", |nl| &s[nl + 1..])
}

fn skip_sed_label(s: &str) -> &str {
    let trimmed = s.trim_start_matches([' ', '\t', '\x0b', '\x0c']);
    let end = trimmed
        .find([' ', '\t', '\x0b', '\x0c', ';', '}', '\r', '\n', '#'])
        .unwrap_or(trimmed.len());
    &trimmed[end..]
}

fn skip_sed_text_arg(mut s: &str) -> &str {
    while !s.is_empty() {
        let Some(nl) = s.find('\n') else {
            return "";
        };
        // In GNU `sed`, `\` before `\r` escapes `\r` rather than `\n`, so count
        // trailing backslashes directly on `&s[..nl]` without stripping `\r`.
        let trailing_bs = s[..nl].bytes().rev().take_while(|&b| b == b'\\').count();
        s = &s[nl + 1..];
        if trailing_bs % 2 == 0 {
            return s;
        }
    }
    ""
}

fn skip_sed_address(s: &str) -> Option<&str> {
    if let Some(rest) = s.strip_prefix('$') {
        return Some(rest);
    }
    if s.starts_with(|c: char| c.is_ascii_digit()) {
        let mut rest = s.trim_start_matches(|c: char| c.is_ascii_digit());
        if let Some(after_tilde) = rest.strip_prefix('~') {
            let after_step = after_tilde.trim_start_matches(|c: char| c.is_ascii_digit());
            if after_step.len() < after_tilde.len() {
                rest = after_step;
            }
        }
        return Some(rest);
    }
    if let Some(after_prefix) = s.strip_prefix('+').or_else(|| s.strip_prefix('~')) {
        let rest = after_prefix.trim_start_matches(|c: char| c.is_ascii_digit());
        if rest.len() < after_prefix.len() {
            return Some(rest);
        }
        return None;
    }
    if let Some(after_slash) = s.strip_prefix('/') {
        let after = skip_sed_delimited(after_slash, '/', true)?;
        return Some(after.trim_start_matches(['I', 'i', 'M', 'm']));
    }
    if let Some(after_bs) = s.strip_prefix('\\') {
        let delim = after_bs.chars().next()?;
        if delim == '\n' {
            return None;
        }
        let after = skip_sed_delimited(&after_bs[delim.len_utf8()..], delim, true)?;
        return Some(after.trim_start_matches(['I', 'i', 'M', 'm']));
    }
    None
}

fn skip_sed_subst(s: &str) -> Option<(&str, bool)> {
    let delim = s.chars().next()?;
    if delim == '\n' {
        return None;
    }
    let after_pat = skip_sed_delimited(&s[delim.len_utf8()..], delim, true)?;
    let mut flags = skip_sed_delimited(after_pat, delim, false)?;
    while let Some(ch) = flags.chars().next() {
        match ch {
            'e' | 'E' => return Some((flags, true)),
            'w' | 'W' => return Some((skip_to_newline(&flags[ch.len_utf8()..]), false)),
            'g' | 'p' | 'i' | 'I' | 'm' | 'M' | '0'..='9' => flags = &flags[ch.len_utf8()..],
            ' ' | '\t' | '\r' | '\n' | ';' | '}' | '#' => return Some((flags, false)),
            _ => return None,
        }
    }
    Some((flags, false))
}

fn skip_sed_translit(s: &str) -> Option<&str> {
    let delim = s.chars().next()?;
    if delim == '\n' {
        return None;
    }
    let after_src = skip_sed_delimited(&s[delim.len_utf8()..], delim, false)?;
    skip_sed_delimited(after_src, delim, false)
}

fn skip_sed_delimited(s: &str, delim: char, char_classes: bool) -> Option<&str> {
    let mut chars = s.chars();
    let mut in_bracket = false;
    // 0 = immediately after `[`, 1 = immediately after `[^`, 2 = body of `[...]`
    let mut bracket_pos: u8 = 0;
    while let Some(ch) = chars.next() {
        if in_bracket {
            if bracket_pos == 0 && ch == '^' {
                bracket_pos = 1;
                continue;
            }
            if ch == '[' {
                if let Some(kind @ (':' | '.' | '=')) = chars.as_str().chars().next() {
                    chars.next();
                    let mut prev = '\0';
                    for inner in chars.by_ref() {
                        if prev == kind && inner == ']' {
                            break;
                        }
                        prev = inner;
                    }
                    bracket_pos = 2;
                    continue;
                }
            }
            if ch == ']' && bracket_pos == 2 {
                in_bracket = false;
            } else {
                bracket_pos = 2;
            }
            continue;
        }
        if ch == '\\' {
            chars.next()?;
            continue;
        }
        if char_classes && ch == '[' {
            in_bracket = true;
            bracket_pos = 0;
            continue;
        }
        if ch == delim {
            return Some(chars.as_str());
        }
    }
    None
}

fn command_word_nodes(node: Node<'_>) -> Vec<Node<'_>> {
    named(node)
        .into_iter()
        .filter(|word| word.kind() != "variable_assignment" && !word.kind().ends_with("_redirect"))
        .collect()
}

fn plain_word<'a>(source: &'a str, node: Node<'_>) -> Option<&'a str> {
    if node.kind() == "command_name" && has_preceding_dollar_sibling(node) {
        return None;
    }
    let node = if node.kind() == "command_name" {
        node.named_child(0)?
    } else {
        node
    };
    let raw = &source[node.byte_range()];
    match node.kind() {
        "word" => (!raw.contains(['\\', '\'', '"'])
            && !raw.starts_with('~')
            && !word_has_unescaped_brace_or_glob(raw, true))
        .then_some(raw),
        "number" => (named(node).is_empty() && !raw.contains(['\\', '\'', '"'])).then_some(raw),
        "raw_string" => (raw.len() >= 2 && raw.starts_with('\'') && raw.ends_with('\''))
            .then(|| &raw[1..raw.len() - 1]),
        "string" => (!has_preceding_dollar_sibling(node)
            && raw.len() >= 2
            && raw.starts_with('"')
            && raw.ends_with('"')
            && !raw.contains('\\')
            && named(node).is_empty())
        .then(|| &raw[1..raw.len() - 1]),
        _ => None,
    }
}

fn static_word_text(source: &str, node: Node<'_>) -> Option<String> {
    match node.kind() {
        "command_name" => (!has_preceding_dollar_sibling(node))
            .then(|| static_word_text(source, node.named_child(0)?))
            .flatten(),
        "word" => unescape_unquoted_word(&source[node.byte_range()]),
        "number" => named(node)
            .is_empty()
            .then(|| source[node.byte_range()].to_owned()),
        "raw_string" => {
            let raw = &source[node.byte_range()];
            (raw.len() >= 2 && raw.starts_with('\'') && raw.ends_with('\''))
                .then(|| raw[1..raw.len() - 1].to_owned())
        }
        "string" => {
            if has_preceding_dollar_sibling(node)
                || named(node)
                    .iter()
                    .any(|child| child.kind() != "string_content")
            {
                return None;
            }
            unescape_double_quoted(&source[node.byte_range()]).map(std::borrow::Cow::into_owned)
        }
        "concatenation" => {
            if contains_translated_string(node) || has_preceding_dollar_sibling(node) {
                return None;
            }
            let mut out = String::new();
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                if child.is_named() {
                    out.push_str(&static_word_text(source, child)?);
                } else {
                    match child.kind() {
                        "``" => {}
                        "$" => out.push('$'),
                        _ => return None,
                    }
                }
            }
            Some(out)
        }
        _ => None,
    }
}

/// Like `static_word_text`, but also decodes ANSI-C `$'...'` strings so obfuscated
/// command/shell names (`$'bash'`, `'s'$'h'`, `b$'\x61'sh`) are recognized in argument
/// scanners. Never used in `unquote_script`.
fn static_word_text_decoded(source: &str, node: Node<'_>) -> Option<String> {
    match node.kind() {
        "command_name" => (!has_preceding_dollar_sibling(node))
            .then(|| static_word_text_decoded(source, node.named_child(0)?))
            .flatten(),
        "ansi_c_string" => decode_ansi_c_string(&source[node.byte_range()]),
        "concatenation" => {
            if contains_translated_string(node) || has_preceding_dollar_sibling(node) {
                return None;
            }
            let mut out = String::new();
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                if child.is_named() {
                    out.push_str(&static_word_text_decoded(source, child)?);
                } else {
                    match child.kind() {
                        "``" => {}
                        "$" => out.push('$'),
                        _ => return None,
                    }
                }
            }
            Some(out)
        }
        _ => static_word_text(source, node),
    }
}

fn decode_ansi_c_string(raw: &str) -> Option<String> {
    if raw.len() < 3 || !raw.starts_with("$'") || !raw.ends_with('\'') {
        return None;
    }
    let inner = &raw[2..raw.len() - 1];
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\0' {
            break;
        }
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        let esc = chars.next()?;
        match esc {
            'a' => out.push('\x07'),
            'b' => out.push('\x08'),
            'e' | 'E' => out.push('\x1b'),
            'f' => out.push('\x0c'),
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            'v' => out.push('\x0b'),
            '\\' | '\'' | '"' | '?' => out.push(esc),
            'x' => {
                let Some(val) = take_hex_digits(&mut chars, 2) else {
                    out.push('\\');
                    out.push('x');
                    continue;
                };
                // Match GNU Bash `ansicstr`: truncate at the first NUL byte.
                if val == 0 {
                    break;
                }
                out.push(char::from_u32(val)?);
            }
            'u' => {
                let val = take_hex_digits(&mut chars, 4)?;
                if val == 0 {
                    break;
                }
                out.push(char::from_u32(val)?);
            }
            'U' => {
                let val = take_hex_digits(&mut chars, 8)?;
                if val == 0 {
                    break;
                }
                out.push(char::from_u32(val)?);
            }
            '0'..='7' => {
                let mut val = esc.to_digit(8)?;
                for _ in 0..2 {
                    let Some(digit) = chars.peek().and_then(|c| c.to_digit(8)) else {
                        break;
                    };
                    chars.next();
                    val = val * 8 + digit;
                }
                let byte = val & 0xff;
                if byte == 0 {
                    break;
                }
                out.push(char::from_u32(byte)?);
            }
            'c' => {
                let ctrl = chars.next()?;
                let code = if ctrl == '\\' {
                    0x1c
                } else {
                    u32::from(ctrl) & 0x1f
                };
                if code == 0 {
                    break;
                }
                out.push(char::from_u32(code)?);
            }
            other => {
                out.push('\\');
                out.push(other);
            }
        }
    }
    Some(out)
}

fn take_hex_digits(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    max: usize,
) -> Option<u32> {
    let mut val = 0u32;
    let mut count = 0;
    while count < max {
        let Some(digit) = chars.peek().and_then(|c| c.to_digit(16)) else {
            break;
        };
        chars.next();
        val = val * 16 + digit;
        count += 1;
    }
    (count > 0).then_some(val)
}

fn unescape_unquoted_word(raw: &str) -> Option<String> {
    if !raw.contains('\\') {
        return Some(raw.to_owned());
    }
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('\n') => {}
                Some('\r') if chars.as_str().starts_with('\n') => {
                    chars.next();
                }
                Some(escaped) => out.push(escaped),
                None => return None,
            }
        } else {
            out.push(ch);
        }
    }
    Some(out)
}

fn unescape_double_quoted(raw: &str) -> Option<std::borrow::Cow<'_, str>> {
    if raw.len() < 2 || !raw.starts_with('"') || !raw.ends_with('"') {
        return None;
    }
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
                Some('\r') if chars.as_str().starts_with('\n') => {
                    chars.next();
                }
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => return None,
            }
        } else {
            out.push(ch);
        }
    }
    Some(std::borrow::Cow::Owned(out))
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
            .any(|child| child.kind() != "string_content")
    {
        return None;
    }
    let raw = &source[node.byte_range()];
    match node.kind() {
        "raw_string" => (raw.len() >= 2 && raw.starts_with('\'') && raw.ends_with('\''))
            .then(|| std::borrow::Cow::Borrowed(&raw[1..raw.len() - 1])),
        "string" => (!has_preceding_dollar_sibling(node))
            .then(|| unescape_double_quoted(raw))
            .flatten(),
        "word" => (!raw.contains('\\')
            && !raw.starts_with('~')
            && !word_has_unescaped_brace_or_glob(raw, false))
        .then_some(std::borrow::Cow::Borrowed(raw)),
        "number" => Some(std::borrow::Cow::Borrowed(raw)),
        _ => None,
    }
}

fn base(name: &str) -> &str {
    name.rsplit(['/', '\\']).next().unwrap_or(name)
}

fn is_short(option: &str, flag: char) -> bool {
    option.starts_with('-') && !option.starts_with("--") && option.contains(flag)
}

fn is_exit_trap_signal(sig: &str) -> bool {
    sig == "0" || sig.eq_ignore_ascii_case("EXIT")
}

fn is_safe_trap_signal(sig: &str) -> bool {
    is_exit_trap_signal(sig)
        || matches!(sig, "1" | "2" | "3" | "15")
        || sig.eq_ignore_ascii_case("HUP")
        || sig.eq_ignore_ascii_case("SIGHUP")
        || sig.eq_ignore_ascii_case("INT")
        || sig.eq_ignore_ascii_case("SIGINT")
        || sig.eq_ignore_ascii_case("QUIT")
        || sig.eq_ignore_ascii_case("SIGQUIT")
        || sig.eq_ignore_ascii_case("TERM")
        || sig.eq_ignore_ascii_case("SIGTERM")
}

fn node_has_background(node: Node<'_>) -> bool {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if !child.is_named() && child.kind() == "&" {
            return true;
        }
        if child.is_named() && node_has_background(child) {
            return true;
        }
    }
    false
}

fn trap_action_can_mask_exit(action: &str, has_exit_sig: bool, inherited_flags: u16) -> bool {
    if action.contains('\0') {
        return true;
    }
    let mut parser = Parser::new();
    let tree = parser
        .set_language(&tree_sitter_bash::LANGUAGE.into())
        .ok()
        .and_then(|()| parser.parse(action, None))
        .filter(|tree| !tree.root_node().has_error());
    let Some(tree) = tree else {
        return true;
    };
    let root = tree.root_node();
    if has_mid_token_line_continuation(action, root)
        || node_has_background(root)
        || (inherited_flags & SHELL_NON_BASH != 0 && node_has_non_posix_redirect(root))
        || node_mutates_home(action, root)
        || node_mutates_path(action, root)
    {
        return true;
    }
    let shell = Shell {
        source: action,
        // Later statements in the outer script can mutate `HOME` before a registered
        // `EXIT`/signal trap fires, so evaluate trap actions with `SHELL_HOME_MUTATED`.
        flags: (inherited_flags
            & (SHELL_PIPED_STDOUT
                | SHELL_PIPED_STDERR
                | SHELL_PRELUDE_WROTE_FILE
                | SHELL_PATH_MUTATED
                | SHELL_RESOURCE_LIMITED
                | SHELL_FD_CLOSED
                | SHELL_NON_BASH
                | SHELL_NOGLOB
                | SHELL_NO_BRACEEXPAND
                | SHELL_PRELUDE_TAINT))
            | SHELL_HOME_MUTATED,
        ..Shell::default()
    };
    if node_can_mask_trap_exit(shell, root, has_exit_sig) {
        return true;
    }
    let statements = named(root);
    if statements.is_empty() {
        return true;
    }
    for stmt in statements {
        let allowed = if has_exit_sig {
            shell.quiet(stmt)
        } else {
            shell.quiet(stmt) || shell.fails(stmt)
        };
        if !allowed {
            return true;
        }
    }
    false
}

fn node_can_mask_trap_exit(shell: Shell<'_>, node: Node<'_>, has_exit_sig: bool) -> bool {
    match node.kind() {
        "command" => {
            if has_unexpected_command_child(node)
                || command_has_shell_hook(shell.source, node)
                || shell.invokes_shell(node)
            {
                return true;
            }
            let Some((start, word_nodes)) = shell.unwrap_exec_wrappers(node) else {
                return true;
            };
            if let Some(&first_node) = word_nodes.get(start) {
                let Some(first) = shell.plain_arg(node, first_node) else {
                    return true;
                };
                let name = base(first);
                let arg_nodes = &word_nodes[start + 1..];
                let cmd_shell = shell.with_command_mutations(node, &word_nodes[..start]);
                if (name == "exit" && (has_exit_sig || !shell.fails(node)))
                    || matches!(name, "coproc" | "return" | "trap")
                    || is_rejected_builtin(name)
                    || is_posix_shell(name)
                    || is_opaque_shell(name)
                    || (is_awk(name)
                        && judge_awk(
                            shell.source,
                            node,
                            arg_nodes,
                            is_mawk(name),
                            cmd_shell.home_mutated(),
                        )
                        .is_some())
                    || (is_sed(name)
                        && judge_sed(shell.source, node, arg_nodes, cmd_shell.home_mutated())
                            .is_some())
                    || (is_find(name) && cmd_shell.judge_find(node, arg_nodes).is_some())
                    || (name == "printf" && !cmd_shell.is_safe_printf(node, arg_nodes))
                    || (name == "wait" && !cmd_shell.is_safe_wait(node, arg_nodes))
                    || (is_rg(name) && !cmd_shell.is_safe_rg(node, arg_nodes))
                    || (is_sort(name) && !cmd_shell.is_safe_sort(node, arg_nodes))
                    || (is_split(name) && !cmd_shell.is_safe_split(node, arg_nodes))
                    || (matches!(name, "test" | "[")
                        && test_args_can_exec(
                            shell.source,
                            node,
                            arg_nodes,
                            cmd_shell.home_mutated(),
                        ))
                {
                    return true;
                }
            }
        }
        "test_command" if test_command_can_exec(shell.source, node, shell.home_mutated()) => {
            return true;
        }
        "arithmetic_expansion" => return true,
        "subscript" if subscript_can_exec(shell.source, node) => return true,
        "expansion" if expansion_can_exec(shell.source, node) => return true,
        "array" if array_has_non_literal_subscript(shell.source, node) => return true,
        "heredoc_redirect" if heredoc_has_unparsed_substitution(shell.source, node) => return true,
        "variable_assignment" if assignment_has_shell_hook(shell.source, node) => return true,
        "declaration_command" if declaration_has_shell_hook(shell.source, node) => return true,
        "unset_command" if !is_safe_unset(shell.source, node) => return true,
        _ => {}
    }
    named(node)
        .into_iter()
        .any(|child| node_can_mask_trap_exit(shell, child, has_exit_sig))
}
