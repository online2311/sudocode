//! Stop a run whose checks keep failing although the work changes.
use super::{path_key, pause::PAUSED, Phase, Run};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

/// Rounds in a row that one check may fail, and rounds that a run may take.
const MAX_STREAK: u32 = 4;
const MAX_ROUNDS: u32 = 32;

/// A round is a check without evidence, then changed work, then again a check
/// without evidence. Further failed checks of the same work belong to it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Rework {
    rounds: u32,
    /// The work that the latest failed check judged.
    failed: Option<u64>,
    /// The work that closed the latest round.
    closed: Option<u64>,
    streaks: Vec<Streak>,
    /// The checks whose latest attempt ended without a verdict, by [`check_key`].
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    undecided: BTreeSet<String>,
    /// Why nothing new starts until the user resumes the run or approves a
    /// revised task.
    stopped: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Streak {
    /// Role and files. The name of a check changes between revisions.
    check: String,
    rounds: u32,
    /// The work that this check failed on last.
    closed: u64,
    /// The work that this check passed since. It ends the streak only once that
    /// work is over, because another check with this key can still fail on it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    passed: Option<u64>,
}

impl Rework {
    /// The user allows more rounds. Work that already failed is not a new one.
    pub(super) fn resume(&mut self) {
        if self.stopped.is_some() {
            *self = Self {
                failed: self.failed,
                ..Self::default()
            };
        }
    }
}

/// One digest, so that long file lists do not fill the saved run.
fn check_key(role: &str, files: &[String]) -> String {
    let mut files: Vec<_> = files.iter().map(|file| path_key(file)).collect();
    files.sort_unstable();
    files.dedup();
    format!("{:x}", Sha256::digest(json!([role, files]).to_string()))
}

impl Run {
    /// Counts the changes of the work. A worker that never ran changed nothing.
    pub(super) fn work(&self) -> u64 {
        let workers = self.members.values().filter(|m| m.role == "worker");
        let idle: u64 = workers.map(|m| u64::from(m.failed_launches)).sum();
        self.revision.saturating_sub(idle)
    }

    /// Count a completed review or verification.
    pub(super) fn count_check(&mut self, role: &str, files: &[String], passed: bool) {
        let work = self.work();
        let check = check_key(role, files);
        let rework = &mut self.rework;
        rework.undecided.remove(&check);
        let over = |streak: &Streak| streak.passed.is_some_and(|passed| passed != work);
        rework.streaks.retain(|streak| !over(streak));
        if passed {
            let mut streaks = rework.streaks.iter_mut();
            if let Some(streak) = streaks.find(|s| s.check == check && s.closed != work) {
                streak.passed = Some(work);
            }
            return;
        }
        if rework.failed.is_some_and(|failed| failed < work) {
            rework.rounds += 1;
            rework.closed = Some(work);
        }
        rework.failed = Some(work);
        if rework.closed != Some(work) {
            return;
        }
        let rounds = if let Some(streak) = rework.streaks.iter_mut().find(|s| s.check == check) {
            if streak.closed != work {
                streak.closed = work;
                streak.rounds += 1;
            }
            streak.passed = None;
            streak.rounds
        } else {
            rework.streaks.push(Streak {
                check,
                rounds: 1,
                closed: work,
                passed: None,
            });
            1
        };
        let reason = if rounds >= MAX_STREAK {
            format!("the same {role} check failed in {rounds} rounds in a row")
        } else if rework.rounds >= MAX_ROUNDS {
            format!("checks failed in {} rounds", rework.rounds)
        } else {
            return;
        };
        rework.stopped.get_or_insert(reason);
    }

    /// Count a check that ended without a verdict. It is no round, because nobody
    /// knows whether the work is right, but twice in a row would go on for ever.
    pub(super) fn count_undecided(&mut self, role: &str, files: &[String]) {
        let rework = &mut self.rework;
        if !rework.undecided.insert(check_key(role, files)) {
            let reason = format!("the same {role} check gave no verdict twice in a row");
            rework.stopped.get_or_insert(reason);
        }
    }

    /// Why nothing new may start, once the rework limit is reached. Only a running
    /// task can resume. The approval of a revised one lifts the limit as well.
    pub(super) fn limit(&self) -> Option<String> {
        let running = self.phase == Phase::Running;
        let reason = self.rework.stopped.as_ref().filter(|_| running)?;
        let open: Vec<&str> = self
            .members
            .iter()
            .filter(|(_, m)| {
                m.role != "worker"
                    && m.revision == self.revision
                    && m.evidence.is_none()
                    && matches!(
                        m.status.as_str(),
                        "delivered" | "failed" | "environment_blocked" | PAUSED
                    )
            })
            .map(|(name, _)| name.as_str())
            .collect();
        let open = if open.is_empty() {
            String::new()
        } else {
            format!(" Unresolved checks: {}.", open.join(", "))
        };
        Some(format!(
            "Rework limit reached: {reason}.{open} The work stays unverified and nothing new starts. Report the open findings to the user. Only the user can continue, with {} resume.",
            self.mode.slash()
        ))
    }

    pub(super) fn check_limit(&self) -> Result<(), String> {
        self.limit().map_or(Ok(()), Err)
    }
}
