//! A member that stopped because the user took control of the tools. It did
//! nothing wrong, so it continues by itself once the user returns them.
use super::{
    evidence::{digest, DIGEST_BUDGET},
    path_key,
    wake::GENERATIONS,
    Binding, Member, Pause, Run,
};
use crate::agent_mailbox::{neutralize_untrusted_markup, untrusted_json};
use crate::fs_backend::FsBackend;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{Display, Formatter, Write as _};

/// What a stopped member needs to continue.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TakeOver {
    /// The digests of a worker's files when it stopped, or `None` for an absent
    /// file. A path without one could not be read.
    #[serde(default)]
    files: BTreeMap<String, Option<String>>,
    /// Why the coordinator had returned the work, if this was a return.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    returned: Option<String>,
}

/// What a worker learned about its files since it last delivered. An attempt
/// after another pause starts from the same checkpoint, which shows none of it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Changes {
    by_user: Vec<String>,
    unknown: Vec<String>,
}

impl Changes {
    pub(super) fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// The same for the worker, or nothing if nothing changed.
    fn told(&self) -> String {
        let names =
            |paths: &[String]| -> Value { paths.iter().map(|path| untrusted_json(path)).collect() };
        let mut text = String::new();
        if !self.by_user.is_empty() {
            let _ = write!(text, " These of your files changed meanwhile: {}. Keep what the user changed unless your task requires otherwise.", names(&self.by_user));
        }
        if !self.unknown.is_empty() {
            let _ = write!(
                text,
                " These could not be compared: {}.",
                names(&self.unknown)
            );
        }
        text
    }
}

impl Display for TakeOver {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str("the user took control of the tools")
    }
}

pub(super) const RETURNED: &str = "returned: ";

/// The files that can be compared. A directory has no digest.
fn digests<'a>(
    fs: &dyn FsBackend,
    paths: impl Iterator<Item = &'a String>,
) -> BTreeMap<String, Option<String>> {
    let Ok(root) = fs.working_root() else {
        return BTreeMap::new();
    };
    let host_root = fs.host_workspace_root();
    let mut budget = DIGEST_BUDGET;
    let mut found = BTreeMap::new();
    for path in paths {
        let digest = digest(fs, &root, host_root.as_deref(), path, true, &mut budget);
        let Ok(digest) = digest else { continue };
        if digest.is_some() || fs.stat(&fs.join_path(&root, path)).is_err() {
            found.insert(path.clone(), digest);
        }
    }
    found
}

impl Member {
    /// Whether this member is paused only because the user took control.
    pub(super) fn taken_over(&self) -> bool {
        self.paused() && matches!(self.pause, Some(Pause::User(_)))
    }

    /// Whether it starts again without the coordinator.
    pub(super) fn comes_back(&self) -> bool {
        self.taken_over() && self.work_generations() < GENERATIONS
    }

    /// What becomes of it, for the reason of its pause.
    pub(super) fn after_return(&self) -> &'static str {
        match (self.taken_over(), self.comes_back()) {
            (_, true) => ", and it continues by itself after their return",
            (true, false) => ", and it has no attempts left to continue by itself",
            (false, _) => "",
        }
    }

    /// Whether the present generation continues what the user interrupted.
    pub(super) fn continues(&self) -> bool {
        self.status == "working" && matches!(self.pause, Some(Pause::User(_)))
    }

    /// Everything that this member may have changed, each path once.
    fn touched(&self) -> impl Iterator<Item = &String> {
        let scope = self.return_scope.iter().chain(&self.held).flatten();
        let mut seen = BTreeSet::new();
        let all = self.files.iter().chain(&self.written).chain(scope);
        all.filter(move |path| seen.insert(path_key(path)))
    }

    /// What it has to know about its files, which were as in `taken` when the user
    /// took control. This reads them.
    fn changes_since(&self, taken: &TakeOver, fs: &dyn FsBackend) -> Changes {
        let now = digests(fs, self.touched());
        let mut changes = self.changes.clone();
        for path in self.touched() {
            let list = match (taken.files.get(path), now.get(path)) {
                (Some(before), Some(now)) if before == now => continue,
                (Some(_), Some(_)) => &mut changes.by_user,
                _ => &mut changes.unknown,
            };
            if !list.contains(path) {
                list.push(path.clone());
            }
        }
        changes
    }
}

impl Run {
    /// Whether members remain that only the process that ran them continues.
    pub(super) fn left_members(&self) -> bool {
        self.working() || self.members.values().any(Member::taken_over)
    }

    /// What keeps a member that the user interrupted from starting again.
    pub(super) fn held_back(&self, name: &str, member: &Member) -> Option<String> {
        let waits = member.comes_back();
        waits
            .then(|| self.can_continue(name, member).err())
            .flatten()
    }

    /// Whether a member that the user interrupted can start again. A worker
    /// already had its files, so what a failed one holds does not matter.
    pub(super) fn can_continue(&self, name: &str, member: &Member) -> Result<(), String> {
        if !member.taken_over() {
            return Err("Member does not wait for the user".into());
        }
        if !member.comes_back() {
            return Err("Member wake budget exhausted".into());
        }
        self.check_limit()?;
        self.permits()?;
        let cand = Some((name, member.parent.as_deref()));
        self.admits_beside_work(cand, &member.role, &member.paths())?;
        if member.role == "worker" {
            return Ok(());
        }
        self.check_holds(cand, &member.role, &member.paths())
    }
}

impl Binding {
    /// The pause of the agent `pid`, which stopped because the user took control.
    /// Call this before the user can change files.
    #[must_use]
    pub fn take_over(&self, pid: &str, fs: &dyn FsBackend) -> Pause {
        let run = self.store.collaboration().ok().flatten();
        let run = run.filter(|run| run.id == self.id);
        let mut members = run.iter().flat_map(|run| run.members.values());
        // A check starts over, so it compares nothing.
        let worker = members.find(|m| m.agent_id == pid && m.role == "worker");
        Pause::User(worker.map_or_else(TakeOver::default, |member| {
            let reason = member
                .reason
                .as_ref()
                .filter(|_| member.return_scope.is_some());
            TakeOver {
                files: digests(fs, member.touched()),
                returned: reason
                    .map(|reason| reason.strip_prefix(RETURNED).unwrap_or(reason).to_owned()),
            }
        }))
    }

    #[must_use]
    pub fn is_taken_over(&self, name: &str) -> bool {
        self.update(|run| Ok(run.members.get(name).is_some_and(Member::taken_over)))
            .unwrap_or(false)
    }

    /// Whether the agent `pid` is a worker that continues after the user had
    /// control.
    #[must_use]
    pub fn is_continuing(&self, pid: &str) -> bool {
        self.update(|run| {
            let mut members = run.members.values();
            Ok(members.any(|m| m.agent_id == pid && m.role == "worker" && m.continues()))
        })
        .unwrap_or(false)
    }

    /// Start a member again after the user had control. A worker takes up what it
    /// did, and a check starts over. Returns the checkpoint to continue from.
    pub fn continue_member(&self, name: &str, pid: &str) -> Result<Option<String>, String> {
        self.update(|run| {
            let member = run.members.get(name).ok_or("Unknown member")?;
            run.can_continue(name, member)?;
            let mut member = member.clone();
            let worker = member.role == "worker";
            if worker {
                run.wake_worker();
            }
            let pause = member.pause.clone();
            member.start(pid, run.revision);
            let checkpoint = if worker {
                member.return_scope = member.held.clone().filter(|scope| !scope.is_empty());
                if let Some(Pause::User(TakeOver {
                    returned: Some(reason),
                    ..
                })) = &pause
                {
                    member.reason = Some(format!("{RETURNED}{reason}"));
                }
                member.checkpoint.clone()
            } else {
                member.written = Vec::new();
                member.read = run.board_head();
                None
            };
            member.pause = pause;
            run.members.insert(name.to_owned(), member);
            Ok(checkpoint)
        })
    }

    /// What the worker `pid` has to know if it continues after the user had
    /// control, or `None` for any other generation.
    pub fn since_take_over(&self, pid: &str, fs: &dyn FsBackend) -> Result<Option<String>, String> {
        let member = self.update(|run| {
            let mut members = run.members.values();
            let member = members.find(|m| m.agent_id == pid && m.continues());
            Ok(member.filter(|m| m.role == "worker").cloned())
        })?;
        let Some((member, Pause::User(taken))) =
            member.and_then(|member| Some((member.clone(), member.pause?)))
        else {
            return Ok(None);
        };
        let changes = member.changes_since(&taken, fs);
        self.update(|run| {
            let mut members = run.members.values_mut();
            let member = members.find(|m| m.agent_id == pid && m.continues());
            member.ok_or("Stale member generation")?.changes = changes.clone();
            Ok(())
        })?;
        let mut text = "The user took control of the tools while you worked, which stopped you, and returned it now.".to_owned();
        if changes.is_empty() {
            text.push_str(" None of your files changed meanwhile.");
        }
        text.push_str(&changes.told());
        text.push_str(" A command that you ran when you were stopped may have written something, so check the present state before you continue.");
        if let Some(scope) = &member.return_scope {
            let reason = taken.returned.as_deref().unwrap_or("not recorded");
            let _ = write!(
                text,
                "\nYou were correcting returned work. Reason: {reason}\nModify only these files: {}",
                scope.join(", ")
            );
        }
        Ok(Some(neutralize_untrusted_markup(&text)))
    }

    /// What the user changed in the files of the worker `name` since it last
    /// delivered, for its return, or nothing. Call this before the claim, which
    /// forgets how the files were when the user took control.
    pub fn changed_by_user(&self, name: &str, fs: &dyn FsBackend) -> Result<String, String> {
        let member = self.update(|run| {
            let member = run.members.get(name).cloned();
            member.ok_or_else(|| "Unknown member".into())
        })?;
        let changes = match &member.pause {
            Some(Pause::User(taken)) => member.changes_since(taken, fs),
            _ => member.changes,
        };
        if changes.is_empty() {
            return Ok(String::new());
        }
        self.update(|run| {
            let current = run.members.get_mut(name);
            // Otherwise somebody else started it, and the claim fails.
            if let Some(current) = current.filter(|m| m.agent_id == member.agent_id) {
                current.changes = changes.clone();
            }
            Ok(())
        })?;
        let told = changes.told();
        let text =
            format!("The user took control of the tools during an earlier attempt of yours.{told}");
        Ok(neutralize_untrusted_markup(&text))
    }
}
