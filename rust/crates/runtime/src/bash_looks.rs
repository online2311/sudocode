//! The `bash` calls that need no approval in `workspace-write`: the whole command only
//! looks at files inside the workspace.
//!
//! This is narrower than what may run in parallel (`tool_concurrency`). A program that
//! can start another one or write a file by an option or by its configuration is not
//! here: `git` runs the pager, the diff tools and the file monitor that `.git/config`
//! names, and file tools can write that file. What this does not know asks as before.
use crate::tool_concurrency::{command_is_read_only, literal_call, LiteralCall};
use serde_json::Value;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Fields of the call that change neither where nor how the command runs.
const PLAIN_FIELDS: [&str; 3] = ["command", "description", "timeout"];

/// Programs without an option that writes, deletes or starts a program, and programs
/// whose such options `command_is_read_only` refuses (`find`, `sort`, `diff`). `printf`
/// is not one: `%n` sets a variable of the shell, `PATH` for one.
const LOOKERS: [&str; 20] = [
    "basename", "cat", "cut", "diff", "dirname", "du", "echo", "false", "find", "head", "ls",
    "pwd", "readlink", "realpath", "sort", "stat", "tail", "tr", "true", "wc",
];

/// The operators of `test` that look at a file or at text as it is written. One that
/// is not here asks.
const TEST_OPERATORS: [&str; 26] = [
    "-a", "-b", "-c", "-d", "-e", "-ef", "-f", "-g", "-h", "-k", "-n", "-nt", "-o", "-ot", "-p",
    "-r", "-s", "-u", "-w", "-x", "-z", "-G", "-L", "-N", "-O", "-S",
];

/// Whether the `bash` call with this JSON input only looks at files inside `root`, the
/// directory in which it runs.
pub(crate) fn looks_inside(input: &str, root: &Path) -> bool {
    let Ok(Value::Object(fields)) = serde_json::from_str::<Value>(input) else {
        return false;
    };
    let plain = fields.iter().all(|(field, value)| {
        PLAIN_FIELDS.contains(&field.as_str())
            || (field == "run_in_background" && value == &Value::Bool(false))
    });
    let command = fields.get("command").and_then(Value::as_str);
    // For some texts scode itself starts Git before the command, whatever the command is.
    let own = |command: &&str| crate::bash::own_programs(command).is_empty();
    let Some(call) = command.filter(|_| plain).filter(own).and_then(look) else {
        return false;
    };
    let Ok(root) = root.canonicalize() else {
        return false;
    };
    // The shell runs the file that one of these names before the command, or reads
    // configuration from it. A name that the shell fills in, or that does not surely
    // lead out of the workspace, asks.
    let mut startup = ["ENV", "BASH_ENV", "XDG_CONFIG_HOME"]
        .into_iter()
        .filter_map(std::env::var_os);
    if startup.any(|file| {
        !file
            .to_str()
            .is_some_and(|file| file.is_empty() || leads_out(file, &root))
    }) {
        return false;
    }
    if !crate::bash::has_outside_temp_dir(&root) {
        return false;
    }
    // What the shell starts must be no file of the workspace: the programs of the
    // command, and the shell and its launcher, which `bash` starts by name too.
    let mut started = vec![crate::bash::posix_shell(), crate::sandbox::LAUNCHER.into()];
    started.extend(call.commands.iter().map(|words| (&words[0]).into()));
    if !from_the_system(&started, &root) {
        return false;
    }
    let inside = |word: &String| stays_inside(word, &root);
    // The programs are judged by the words as written. A name that a pattern matches
    // is no option only when the pattern begins with other text than `-`.
    let names = |pattern: &String| !pattern.starts_with(['-', '*', '?', '[']);
    let mut commands = call.commands.iter();
    commands.all(|words| words[1..].iter().all(inside))
        && call.inputs.iter().all(inside)
        && call.patterns.iter().all(names)
}

/// Whether no entry of `PATH` resolves inside the workspace or holds one of `names` as a
/// file of the workspace, also through a link or Windows `PATHEXT` extension. An entry
/// that is empty or relative is a directory of the workspace for the shell, and bash 3.2
/// reads `~` in an entry as the home, so those ask.
fn from_the_system(names: &[OsString], root: &Path) -> bool {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let dir_outside = |dir: &Path| {
        if !dir.is_absolute() {
            return false;
        }
        let broken_link = dir.ancestors().any(|above| {
            above
                .symlink_metadata()
                .is_ok_and(|meta| meta.file_type().is_symlink())
                && above.canonicalize().is_err()
        });
        if broken_link {
            return false;
        }
        let mut resolved = dir
            .ancestors()
            .filter_map(|above| above.canonicalize().ok());
        let Some(nearest) = resolved.next() else {
            return false;
        };
        !nearest.starts_with(root) && !resolved.any(|above| above.starts_with(root))
    };
    let file_outside = |file: PathBuf| match file.canonicalize() {
        Ok(file) => !file.starts_with(root),
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    };
    let pathext = windows_pathext();
    let mut dirs = std::env::split_paths(&path);
    dirs.all(|dir| {
        dir_outside(&dir)
            && names.iter().all(|name| {
                file_outside(dir.join(name))
                    && pathext
                        .iter()
                        .all(|ext| file_outside(dir.join(with_ext(name, ext))))
            })
    })
}

fn windows_pathext() -> Vec<OsString> {
    if !cfg!(windows) {
        return Vec::new();
    }
    let mut exts: Vec<OsString> = [".com", ".exe", ".bat", ".cmd"]
        .into_iter()
        .map(OsString::from)
        .collect();
    if let Some(pathext) = std::env::var_os("PATHEXT") {
        for ext in pathext
            .to_string_lossy()
            .split(';')
            .filter(|ext| !ext.is_empty())
        {
            let normalized = if ext.starts_with('.') {
                OsString::from(ext)
            } else {
                OsString::from(format!(".{ext}"))
            };
            if !exts
                .iter()
                .any(|known| known.eq_ignore_ascii_case(&normalized))
            {
                exts.push(normalized);
            }
        }
    }
    exts
}

fn with_ext(name: &OsString, ext: &OsString) -> OsString {
    let mut full = name.clone();
    full.push(ext);
    full
}

/// Whether the text of this command only looks, wherever its names lead. `bash` starts
/// such a command with an empty home. Nothing that changes between the question and the
/// start changes this answer, which the text alone gives.
pub(crate) fn only_looks(command: &str) -> bool {
    look(command).is_some()
}

fn look(command: &str) -> Option<LiteralCall> {
    literal_call(command).filter(|call| call.commands.iter().all(|words| program_looks(words)))
}

fn program_looks(words: &[String]) -> bool {
    let args = &words[1..];
    match words[0].as_str() {
        // A shell evaluates the operand of some operators, which can run a command:
        // bash the name after `-v`, other shells the numbers that `-eq` compares.
        "test" => args.iter().all(|arg| {
            !arg.starts_with('-') || arg == "-" || TEST_OPERATORS.contains(&arg.as_str())
        }),
        // A second name is a file that it writes, so it gets options only: `--` and
        // `-` make a name of the next word.
        "uniq" => args
            .iter()
            .all(|arg| arg.starts_with('-') && arg != "-" && arg != "--"),
        // It waits for more text and ends with the timeout only.
        "tail" => !args.iter().any(|arg| follows(arg)),
        // `GREP_OPTIONS` injects extra flags on macOS BSD grep and older GNU grep.
        "grep" => {
            let configured =
                std::env::var_os("GREP_OPTIONS").is_some_and(|options| !options.is_empty());
            !configured && command_is_read_only(words)
        }
        // `-z` starts the programs that unpack archives, and the file that this
        // variable names holds options, `--pre` for one.
        "rg" => {
            let unpacks = |arg: &String| {
                arg == "--search-zip" || (!arg.starts_with("--") && is_option(arg, 'z'))
            };
            let configured =
                std::env::var_os("RIPGREP_CONFIG_PATH").is_some_and(|file| !file.is_empty());
            !configured && !args.iter().any(unpacks) && command_is_read_only(words)
        }
        name => LOOKERS.contains(&name) && command_is_read_only(words),
    }
}

/// Whether this argument of `tail` makes it wait: `-f`, `-F`, also after a number
/// (`-5f`, `+5f`), and `--follow`, `--retry` and `--pid`, also shortened.
fn follows(arg: &str) -> bool {
    let flag = arg.split('=').next().unwrap_or(arg);
    match flag.strip_prefix("--") {
        Some(long) => {
            let waits = ["follow", "retry", "pid"];
            !long.is_empty() && waits.iter().any(|name| name.starts_with(long))
        }
        None => arg.starts_with(['-', '+']) && arg.contains(['f', 'F']),
    }
}

/// Whether `arg` is a group of one-letter options with `letter` in it.
fn is_option(arg: &str, letter: char) -> bool {
    arg.strip_prefix('-')
        .is_some_and(|letters| letters.contains(letter))
}

/// Whether this word names nothing outside the workspace, also as the value of an
/// option (`--file=x`, `-fx`): no absolute path, no home directory, no parent directory,
/// no pattern that can match `..`, and no link that leads out.
fn stays_inside(word: &str, root: &Path) -> bool {
    let letters = word.strip_prefix('-').filter(|rest| !rest.starts_with('-'));
    let value = letters.map_or(word, |letters| {
        letters.trim_start_matches(|c: char| c.is_ascii_alphanumeric())
    });
    let leaves =
        |part: &str| part == ".." || (part.starts_with('.') && part.contains(['*', '?', '[']));
    let has_drive = |name: &str| {
        let bytes = name.as_bytes();
        bytes.first().is_some_and(u8::is_ascii_alphabetic) && bytes.get(1) == Some(&b':')
    };
    let named = |name: &str| {
        !name.starts_with(['/', '~'])
            && !(cfg!(windows) && (name.starts_with('\\') || has_drive(name)))
            && !name.split(['/', '\\']).any(leaves)
            && !leads_out(name, root)
    };
    // The name of a link can follow the letter of its option at once (`-flink`).
    let tails = if letters.is_some() { word.len() } else { 1 };
    let mut tails = word.char_indices().take(tails).map(|(at, _)| &word[at..]);
    value.split('=').all(named)
        && tails.all(|name| !(leads_out(name, root) || cfg!(windows) && has_drive(name)))
}

/// Whether a link puts `name`, or the nearest directory above it that is there, outside
/// the workspace. What a pattern matches below that directory is not followed: file
/// tools read through such a link too.
fn leads_out(name: &str, root: &Path) -> bool {
    let path = root.join(name);
    let found = path.ancestors().find_map(|above| above.canonicalize().ok());
    found.is_none_or(|found| !found.starts_with(root))
}
