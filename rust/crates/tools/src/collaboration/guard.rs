//! What members must not read or write with their file tools, although it is in the workspace.
use super::{agent_store_dir, lexical_clean_path, one_spelling, resolved};
use runtime::{
    collaboration::{artifact_path, path_within, Binding},
    fs_backend::FsBackend,
    session_control::saved_sessions,
    ToolError,
};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// They hold the states and the evidence of the run.
const SESSIONS: &str = "is in the saved sessions of Sudo Code, which no member changes, so put what others have to know into your result.";
/// Another member continues from what it finds there.
const AGENTS: &str = "is in the saved histories of the agents, which no member changes, so put what others have to know into your result.";
/// The host runs programs that they name with its next Git command.
const GIT: &str = "is Git's own data, whose settings can start programs, so make a change there with a git command in the shell, or name it in your result.";

fn working_root(fs: &dyn FsBackend) -> Result<PathBuf, ToolError> {
    let root = fs.working_root();
    root.map(PathBuf::from)
        .map_err(|error| ToolError::new(error.to_string()))
}

/// Where the sessions and the histories of the agents are saved.
fn saved(
    root: &Path,
    binding: &Binding,
    fs: &dyn FsBackend,
) -> Result<Vec<(PathBuf, &'static str)>, ToolError> {
    let mut places = vec![
        (saved_sessions(root, fs), SESSIONS),
        (agent_store_dir(fs).map_err(ToolError::new)?, AGENTS),
    ];
    let saved = binding.saved_in().map_err(ToolError::new)?;
    places.extend(saved.into_iter().map(|file| (file, SESSIONS)));
    Ok(places)
}

/// The same places under every name that a file tool can use for them.
pub(super) fn histories(binding: &Binding, fs: &dyn FsBackend) -> Result<Vec<PathBuf>, ToolError> {
    let places = saved(&working_root(fs)?, binding, fs)?;
    let names = places.into_iter().flat_map(|(place, _)| {
        let real = resolved(&place);
        [Some(place), real].into_iter().flatten()
    });
    Ok(names.collect())
}

/// Normalized, case-folded, slash-separated path key for matching against `withheld`.
fn clean_guard_path(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    let bare = raw.strip_prefix("//?/").unwrap_or(&raw);
    let bare = bare.strip_prefix("UNC/").unwrap_or(bare);
    let absolute = bare.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in bare.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if !parts.is_empty() && parts.last() != Some(&"..") {
                    parts.pop();
                } else if !absolute {
                    parts.push("..");
                }
            }
            part => parts.push(part),
        }
    }
    let joined = if absolute {
        format!("/{}", parts.join("/"))
    } else {
        parts.join("/")
    };
    joined.to_lowercase()
}

fn withheld_keys(withheld: &[PathBuf]) -> Vec<String> {
    withheld
        .iter()
        .flat_map(|place| [Some(place.clone()), resolved(place)].into_iter().flatten())
        .map(|place| clean_guard_path(&place))
        .filter(|key| !key.is_empty())
        .collect()
}

fn matches_withheld(candidate: &Path, keys: &[String]) -> bool {
    let key = clean_guard_path(candidate);
    keys.iter().any(|place| {
        place == &key
            || (place == "/" && key.starts_with('/'))
            || key
                .strip_prefix(place.as_str())
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

fn check_read_str(raw: &str, withheld: &[PathBuf], fs: &dyn FsBackend) -> Result<(), ToolError> {
    let keys = withheld_keys(withheld);
    if !keys.is_empty() {
        let root = working_root(fs)?;
        let host_root = fs.host_workspace_root().and_then(|r| r.canonicalize().ok());
        let slash = raw.replace('\\', "/");
        for spelling in [raw, slash.as_str()] {
            let p = Path::new(spelling);
            let mut candidates: Vec<PathBuf> = Vec::new();
            let joined = if p.is_absolute() {
                p.to_path_buf()
            } else {
                root.join(p)
            };
            let lexical = lexical_clean_path(&joined);
            candidates.push(joined.clone());
            candidates.push(lexical.clone());
            if let Some(real) = resolved(&joined) {
                candidates.push(real);
            }
            if let Some(real) = resolved(&lexical) {
                candidates.push(real);
            }
            if !p.is_absolute() {
                if let Some(host) = &host_root {
                    let host_joined = host.join(p);
                    let host_lexical = lexical_clean_path(&host_joined);
                    candidates.push(host_joined.clone());
                    candidates.push(host_lexical.clone());
                    if let Some(real) = resolved(&host_joined) {
                        candidates.push(real);
                    }
                    if let Some(real) = resolved(&host_lexical) {
                        candidates.push(real);
                    }
                }
            }
            if let Ok(norm) = fs.normalize_allow_missing(spelling) {
                candidates.push(PathBuf::from(norm));
            }
            if candidates.iter().any(|cand| matches_withheld(cand, &keys)) {
                return Err(ToolError::policy_denied(format!(
                    "Not allowed: {} is in the saved histories of this run, which are withheld from members. Ask the coordinator for what you need.",
                    json!(raw)
                )));
            }
        }
    }
    one_spelling(raw).map_err(ToolError::invalid_input)?;
    Ok(())
}

/// Refuse to read `path` if it is in one of the `withheld` places.
pub(super) fn check_read(
    path: &Value,
    withheld: &[PathBuf],
    fs: &dyn FsBackend,
) -> Result<(), ToolError> {
    let Some(raw) = path.as_str() else {
        return Ok(());
    };
    check_read_str(raw, withheld, fs)
}

/// Refuse `grep_search` when an explicit `path` targets one of the `withheld` places.
pub(super) fn check_grep(
    input: &Value,
    withheld: &[PathBuf],
    fs: &dyn FsBackend,
) -> Result<(), ToolError> {
    check_read(&input["path"], withheld, fs)
}

fn expand_braces(pattern: &str) -> Vec<String> {
    let Some(open) = pattern.find('{') else {
        return vec![pattern.to_owned()];
    };
    let Some(close) = pattern[open..].find('}').map(|i| open + i) else {
        return vec![pattern.to_owned()];
    };
    let prefix = &pattern[..open];
    let suffix = &pattern[close + 1..];
    let alternatives = &pattern[open + 1..close];
    alternatives
        .split(',')
        .flat_map(|alt| expand_braces(&format!("{prefix}{alt}{suffix}")))
        .collect()
}

fn glob_walk_prefix(pattern: &str) -> String {
    let mut prefix = Vec::new();
    for comp in pattern.split('/') {
        if comp.contains('*') || comp.contains('?') || comp.contains('[') {
            break;
        }
        prefix.push(comp);
    }
    if prefix.iter().any(|c| !c.is_empty()) {
        prefix.join("/")
    } else {
        String::new()
    }
}

/// Refuse `glob_search` when `path` or a `pattern` prefix targets one of the `withheld` places.
pub(super) fn check_glob(
    input: &Value,
    withheld: &[PathBuf],
    fs: &dyn FsBackend,
) -> Result<(), ToolError> {
    check_read(&input["path"], withheld, fs)?;
    let Some(pattern) = input["pattern"].as_str() else {
        return Ok(());
    };
    let base = input["path"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let working = working_root(fs)?;
    let base_dir = match base {
        Some(p) if p.starts_with('/') || Path::new(p).is_absolute() => p.to_owned(),
        Some(p) => format!(
            "{}/{}",
            working.to_string_lossy().trim_end_matches(['/', '\\']),
            p
        ),
        None => working.to_string_lossy().into_owned(),
    };
    for expanded in expand_braces(&pattern.replace('\\', "/")) {
        let full = if expanded.starts_with('/') || Path::new(&expanded).is_absolute() {
            expanded
        } else {
            format!("{}/{}", base_dir.trim_end_matches(['/', '\\']), expanded)
        };
        let prefix = glob_walk_prefix(&full);
        if !prefix.is_empty() {
            check_read_str(&prefix, withheld, fs)?;
        }
    }
    Ok(())
}

/// Refuse a workspace-relative `path` that no member may write.
pub(super) fn check(path: &str, binding: &Binding, fs: &dyn FsBackend) -> Result<(), ToolError> {
    let root = working_root(fs)?;
    let root = root.as_path();
    let mut places = saved(root, binding, fs)?;
    places.push((root.join(".git"), GIT));
    let refused = reason(&root.join(path), root, &places).or_else(|| {
        // One file can have several names, by a link or by the rules of its file
        // system, so ask the host for the real ones too.
        let host = fs.host_workspace_root()?.canonicalize().ok()?;
        let real = |path: &Path| resolved(&host.join(path));
        let places = places
            .iter()
            .filter_map(|(dir, why)| Some((real(dir)?, *why)));
        reason(&real(Path::new(path))?, &host, &places.collect::<Vec<_>>())
    });
    match refused {
        Some(why) => Err(ToolError::policy_denied(format!(
            "Not allowed: {} {why}",
            json!(path)
        ))),
        None => Ok(()),
    }
}

/// Why `file` is refused. A place outside the workspace at `root` refuses nothing.
fn reason(file: &Path, root: &Path, places: &[(PathBuf, &'static str)]) -> Option<&'static str> {
    // Every platform can mount a file system that ignores case, and not each of
    // them then tells the real name.
    let inside = |path: &Path| Some(artifact_path(path.strip_prefix(root).ok()?)?.to_lowercase());
    let file = inside(file)?;
    if file.split('/').any(|part| part == ".git") {
        return Some(GIT);
    }
    let within = |dir: &Path| inside(dir).is_some_and(|dir| path_within(&dir, &file));
    places
        .iter()
        .find(|(dir, _)| within(dir))
        .map(|(_, why)| *why)
}
