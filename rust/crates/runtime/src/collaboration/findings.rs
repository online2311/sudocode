//! Findings of a reviewer stay open for the content that they judged. An
//! approval of the same content does not outweigh them, whichever came first.
use super::{path_key, Artifacts, Member, Mode, Observed, Run};
use crate::agent_mailbox::neutralize_untrusted_markup;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use std::fmt::Write;

/// What a reviewer judged when it reported problems.
///
/// Findings are free text, so the run cannot tell which of several files they
/// mean. They end once one reviewer approves everything that they cover, after
/// some of it changed. For a reviewer of named files, a change of another file
/// does not count. A reviewer without files covers all deliverables, so for it a
/// file that a worker delivered since then is a change as well. A worker that
/// failed or changed nothing, a new spec or a new Git HEAD changes nothing, and
/// neither does a file that became a deliverable, or stopped being one, because a
/// member joined or left. A retry of the check that passes also ends them. One
/// that does not finish leaves them open.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Findings {
    /// Digest by path. Once `ended`, only the content that was corrected, so
    /// that nobody can bring it back on an earlier approval.
    judged: BTreeMap<String, Option<String>>,
    /// The revision of the run at that time.
    #[serde(default)]
    revision: u64,
    #[serde(default)]
    ended: bool,
}

impl Findings {
    /// Whether `now` has a file with the content that these findings judged.
    fn judged_in(&self, now: &Artifacts) -> bool {
        let mut judged = self.judged.iter();
        judged.any(|(file, digest)| now.digest_of(file) == Some(digest))
    }

    /// Whether `now` has a file of `delivery` that these findings did not see.
    fn misses(&self, delivery: &Delivery, now: &Artifacts) -> bool {
        delivery.revision > self.revision
            && delivery.files.iter().any(|file| {
                let key = path_key(file);
                now.digest_of(file).is_some_and(Option::is_some)
                    && !self.judged.keys().any(|judged| path_key(judged) == key)
            })
    }
}

/// The latest result of a worker.
struct Delivery {
    revision: u64,
    files: Vec<String>,
}

/// File names for a refusal. A peer can choose them.
fn quote_files<'a>(files: impl IntoIterator<Item = &'a String>) -> String {
    const SHOWN: usize = 8;
    let files: Vec<_> = files.into_iter().map(|file| json!(file)).collect();
    let mut text = files
        .iter()
        .take(SHOWN)
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    if files.len() > SHOWN {
        let _ = write!(text, " and {} more", files.len() - SHOWN);
    }
    neutralize_untrusted_markup(&text)
}

impl Member {
    fn covers(&self, file: &str) -> bool {
        let key = path_key(file);
        self.files.is_empty() || self.files.iter().any(|own| path_key(own) == key)
    }

    /// Whether this check has findings that nobody has resolved yet.
    pub(super) fn has_findings(&self) -> bool {
        self.status != "killed" && self.findings.as_ref().is_some_and(|f| !f.ended)
    }

    /// Whether this reviewer only remembers which content must not come back.
    pub(super) fn findings_ended(&self) -> bool {
        self.findings.as_ref().is_some_and(|f| f.ended)
    }

    fn delivery(&self) -> Option<Delivery> {
        Some(Delivery {
            revision: self.delivered_revision?,
            files: self.files.iter().chain(&self.written).cloned().collect(),
        })
    }

    /// Whether this reviewer approved the present content of `file`. A reviewer
    /// without files judged everything together, so for it all must be as it was.
    fn approves(&self, file: &str, observed: &Observed) -> bool {
        if self.role != "reviewer" || !self.delivered() || self.evidence.is_none() {
            return false;
        }
        self.artifacts.as_ref().is_some_and(|checked| {
            if self.files.is_empty() {
                return observed.outdates(checked).is_none();
            }
            let now = observed.artifacts.digest_of(file);
            self.covers(file)
                && now.is_some()
                && checked.digest_of(file) == now
                && !observed.head_moved(checked)
        })
    }
}

impl Run {
    /// Record what the review by `name` that just finished means for findings.
    pub(super) fn judge(&mut self, name: &str) {
        let revision = self.revision;
        let deliveries: Vec<_> = self.members.values().filter_map(Member::delivery).collect();
        let Some(review) = self.members.get_mut(name) else {
            return;
        };
        let passed = review.evidence.is_some();
        let checked = review.artifacts.clone();
        if passed {
            review.findings = None;
        } else if let Some(checked) = &checked {
            let judged = checked.digests().iter();
            review.findings = Some(Findings {
                judged: judged
                    .filter(|(file, _)| review.covers(file))
                    .map(|(file, digest)| (file.clone(), digest.clone()))
                    .collect(),
                revision,
                ended: false,
            });
        }
        let Some(checked) = checked.filter(|_| passed) else {
            return;
        };
        let review = review.clone();
        for other in self.members.values_mut() {
            let unscoped = other.files.is_empty();
            let Some(findings) = other.findings.as_mut().filter(|f| !f.ended) else {
                continue;
            };
            let covers_all = findings.judged.keys().all(|file| review.covers(file))
                && (!unscoped || checked.digests().keys().all(|file| review.covers(file)));
            // A deleted deliverable has an empty digest. Without an entry the
            // file is no deliverable of this review, which corrects nothing.
            let corrected = |file: &str, digest: &Option<String>| {
                checked.digest_of(file).is_some_and(|now| now != digest)
            };
            let changed = findings.judged.iter().any(|(f, d)| corrected(f, d))
                || (unscoped && deliveries.iter().any(|d| findings.misses(d, &checked)));
            if covers_all && changed {
                findings
                    .judged
                    .retain(|file, digest| corrected(file, digest));
                findings.ended = true;
            }
        }
    }

    /// Refuse to finish while findings are open for the present content.
    fn check_findings(&self, observed: &Observed) -> Result<(), String> {
        let open: Vec<_> = self
            .members
            .iter()
            .filter(|(_, m)| {
                m.status != "killed"
                    && m.findings.as_ref().is_some_and(|findings| {
                        // `finish` wants an approval of new content anyway.
                        findings.judged_in(&observed.artifacts)
                            || (m.files.is_empty() && !findings.ended)
                    })
            })
            .map(|(name, m)| {
                let files = if m.files.is_empty() {
                    "all deliverables".to_owned()
                } else {
                    quote_files(&m.files)
                };
                format!("Reviewer {name} has open findings on {files}.")
            })
            .collect();
        if open.is_empty() {
            return Ok(());
        }
        let otherwise = match self.mode {
            Mode::Teamwork => "add the same reviewer again with the same files and a revised brief",
            Mode::Swarm => "kill that reviewer",
        };
        Err(format!(
            "{} Return the work to its worker. Then add a reviewer with a new name that checks all of these files, or omit files to check all deliverables. If the findings do not hold or concern files that no member declared, {otherwise}.",
            open.join(" ")
        ))
    }

    /// Require a valid review of every deliverable.
    pub(super) fn check_reviews(&self, observed: &Observed) -> Result<(), String> {
        let reviewers: Vec<&Member> = self
            .members
            .values()
            .filter(|m| m.role == "reviewer" && m.status != "killed")
            .collect();
        // A swarm needs no reviewer, but one that it has must approve.
        if self.mode == Mode::Swarm && reviewers.is_empty() {
            return Ok(());
        }
        self.check_findings(observed)?;
        let missing = || {
            format!(
                "Missing or failed reviewer evidence for revision {}. Address findings and recheck.",
                self.revision
            )
        };
        // Runs saved by an earlier version did not record what was judged.
        if reviewers
            .iter()
            .any(|m| m.revision == self.revision && m.evidence.is_none() && m.findings.is_none())
        {
            return Err(missing());
        }
        let reviewed = |file: &str| reviewers.iter().any(|m| m.approves(file, observed));
        // The name does not matter to a reviewer of everything.
        let all_reviewed = reviewers
            .iter()
            .any(|m| m.files.is_empty() && m.approves("", observed));
        // An absent path that no peer delivered, no file tool touched and no
        // check saw was only planned. Otherwise its absence is a deletion to
        // review.
        let peer = self.remote.as_ref().filter(|remote| remote.confirmed());
        let only_planned = |file: &str| {
            let key = path_key(file);
            if peer.is_some_and(|remote| remote.files().any(|path| path_key(path) == key)) {
                return false;
            }
            !self.members.values().any(|m| {
                let seen = m
                    .artifacts
                    .as_ref()
                    .is_some_and(|a| a.digest_of(file).is_some_and(Option::is_some));
                seen || m.written.iter().any(|w| path_key(w) == key)
            })
        };
        let files = observed.artifacts.digests();
        let uncovered: Vec<_> = files
            .iter()
            .filter(|(file, digest)| !reviewed(file) && (digest.is_some() || !only_planned(file)))
            .map(|(file, _)| file)
            .collect();
        if all_reviewed || (uncovered.is_empty() && files.keys().any(|file| reviewed(file))) {
            return Ok(());
        }
        if let Some(outdated) = self.outdated_verdict("reviewer", observed) {
            return Err(outdated);
        }
        if reviewers.is_empty() || uncovered.is_empty() {
            return Err(missing());
        }
        let rule = match self.mode {
            Mode::Teamwork => "Every deliverable needs a valid review.",
            Mode::Swarm => {
                "Once a run has a reviewer, every deliverable needs a valid review, unless you kill all reviewers."
            }
        };
        Err(format!(
            "No valid review covers {} at revision {}. {rule} Add a reviewer for these files, or omit files to check all deliverables.",
            quote_files(uncovered),
            self.revision
        ))
    }
}
