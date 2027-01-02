//! Findings of a check stay open for the content that they judged. An approval
//! of the same content does not outweigh them, whichever came first.
use super::{path_key, Artifacts, Binding, Member, Mode, Observed, Run};
use crate::agent_mailbox::untrusted_json;
use crate::fs_backend::FsBackend;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt::Write;

/// How to get a check of the whole.
pub(super) const OMIT_FILES: &str = "Omit files, so that it checks all deliverables.";

/// What a check judged when it ended without an approval.
///
/// Only a check of the same role can end them. The rules below name reviewers and
/// are the same for verifiers.
///
/// Findings are free text, so the run cannot tell which of several files they
/// mean. They end once one reviewer approves everything that they cover, after
/// some of it changed. If all of it changed, approvals of the single files are as
/// good. For a reviewer of named files, a change of another file
/// does not count. A reviewer without files covers all deliverables, so for it a
/// file that a worker changed and delivered since then is a change as well. A
/// worker that failed, a new spec or a new Git HEAD changes nothing, and
/// neither does a file that became a deliverable, or stopped being one, because a
/// member joined or left. A retry of the check that passes also ends them. One
/// that does not finish leaves them open.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Findings {
    /// Digest by path. Once `ended`, only the content that was corrected, so
    /// that nobody can bring it back on an earlier approval.
    judged: Digests,
    /// The revision of the run at that time.
    #[serde(default)]
    revision: u64,
    #[serde(default)]
    ended: bool,
    /// The check gave no evidence, but reported no problem either.
    #[serde(default)]
    silent: bool,
    /// For each worker that started since then, the files that these findings did
    /// not see, as they were before it worked on them.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    before: BTreeMap<String, Digests>,
}

/// Digest by path. `None` records an absent file.
type Digests = BTreeMap<String, Option<String>>;

impl Findings {
    /// Whether `now` has a file with the content that these findings judged.
    fn judged_in(&self, now: &Artifacts) -> bool {
        let mut judged = self.judged.iter();
        judged.any(|(file, digest)| now.digest_of(file) == Some(digest))
    }

    /// Whether a worker created, changed or deleted a file of `delivery` that
    /// these findings did not see.
    fn misses(&self, delivery: &Delivery, now: &Artifacts) -> bool {
        let Some(before) = self.before.get(&delivery.worker) else {
            return false;
        };
        delivery.revision > self.revision
            && delivery.files.iter().any(|file| {
                digest_of(before, file)
                    .zip(now.digest_of(file))
                    .is_some_and(|(before, now)| before != now)
            })
    }
}

fn digest_of<'a>(digests: &'a Digests, file: &str) -> Option<&'a Option<String>> {
    let key = path_key(file);
    let mut digests = digests.iter();
    digests
        .find(|(path, _)| path_key(path) == key)
        .map(|(_, digest)| digest)
}

/// The latest result of a worker.
struct Delivery {
    worker: String,
    revision: u64,
    files: Vec<String>,
}

/// Files that a text names.
pub(super) const SHOWN: usize = 8;

/// File names for a refusal. A peer can choose them.
pub(super) fn quote_files<'a>(files: impl IntoIterator<Item = &'a String>) -> String {
    let files: Vec<_> = files.into_iter().map(|file| untrusted_json(file)).collect();
    let mut text = files
        .iter()
        .take(SHOWN)
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    if files.len() > SHOWN {
        let _ = write!(text, " and {} more", files.len() - SHOWN);
    }
    text
}

impl Member {
    pub(super) fn covers(&self, file: &str) -> bool {
        let key = path_key(file);
        self.files.is_empty() || self.files.iter().any(|own| path_key(own) == key)
    }

    /// Whether this check has findings that nobody has resolved yet.
    pub(super) fn has_findings(&self) -> bool {
        self.status != "killed" && self.findings.as_ref().is_some_and(|f| !f.ended)
    }

    /// Whether this check said that something is wrong with the work. A verifier
    /// can also have findings because it gave no evidence.
    pub(super) fn found_problems(&self) -> bool {
        self.findings.as_ref().is_some_and(|f| !f.silent)
    }

    /// The findings of a reviewer of all deliverables that nobody has resolved yet.
    fn open_on_everything(&self) -> Option<&Findings> {
        let findings = self.findings.as_ref();
        findings.filter(|_| self.has_findings() && self.files.is_empty())
    }

    /// Whether `observed` has content that this check rejected.
    pub(super) fn found_in(&self, observed: &Observed) -> bool {
        let findings = self.findings.as_ref().filter(|_| self.status != "killed");
        findings.is_some_and(|findings| findings.judged_in(&observed.artifacts))
    }

    /// The files that this check covers, for a sentence.
    pub(super) fn checked_files(&self) -> String {
        if self.files.is_empty() {
            "all deliverables".to_owned()
        } else {
            quote_files(&self.files)
        }
    }

    /// Whether this check only remembers which content must not come back.
    pub(super) fn findings_ended(&self) -> bool {
        self.findings.as_ref().is_some_and(|f| f.ended)
    }

    fn delivery(&self, name: &str) -> Option<Delivery> {
        Some(Delivery {
            worker: name.to_owned(),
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

impl Binding {
    /// Remember what the worker `pid` finds before it works, in its own files or in
    /// the one that a file tool is about to change. Only findings on everything
    /// ask for it, and only for files that they did not see. A file that cannot be
    /// read is left out, so it never counts as changed.
    pub fn record_before(
        &self,
        pid: &str,
        claimed: Option<&str>,
        fs: &dyn FsBackend,
    ) -> Result<(), String> {
        let unseen = self.update(|run| {
            let Some((name, worker)) = run.members.iter().find(|(_, m)| m.agent_id == pid) else {
                return Ok(BTreeMap::new());
            };
            let files: Vec<_> = match claimed {
                Some(path) => vec![path.to_owned()],
                None => worker
                    .files
                    .iter()
                    .chain(&worker.written)
                    .cloned()
                    .collect(),
            };
            let open = run.members.values().filter_map(Member::open_on_everything);
            let unseen = open.flat_map(|findings| {
                let known = findings.before.get(name);
                files.iter().filter(move |file| {
                    digest_of(&findings.judged, file).is_none()
                        && known.is_none_or(|known| digest_of(known, file).is_none())
                })
            });
            Ok(unseen.map(|file| (file.clone(), true)).collect())
        })?;
        if unseen.is_empty() {
            return Ok(());
        }
        let Ok(found) = Artifacts::capture(fs, 0, unseen, None) else {
            return Ok(());
        };
        self.update(|run| {
            let worker = run.members.iter().find(|(_, m)| m.agent_id == pid);
            let Some(name) = worker.map(|(name, _)| name.clone()) else {
                return Ok(());
            };
            for member in run.members.values_mut() {
                if member.open_on_everything().is_none() {
                    continue;
                }
                let Some(findings) = &mut member.findings else {
                    continue;
                };
                let before = findings.before.entry(name.clone()).or_default();
                for (file, digest) in found.digests() {
                    if digest_of(&findings.judged, file).is_none()
                        && digest_of(before, file).is_none()
                    {
                        before.insert(file.clone(), digest.clone());
                    }
                }
            }
            Ok(())
        })
    }
}

impl Run {
    /// Record what the check `name` that just finished means for findings. One that
    /// was `silent` does not take back the problem that it reported before.
    pub(super) fn judge(&mut self, name: &str, silent: bool) {
        let revision = self.revision;
        let deliveries: Vec<_> = self
            .members
            .iter()
            .filter_map(|(name, m)| m.delivery(name))
            .collect();
        let Some(review) = self.members.get_mut(name) else {
            return;
        };
        let passed = review.evidence.is_some();
        let checked = review.artifacts.clone();
        if passed {
            review.findings = None;
        } else if let Some(checked) = &checked {
            let judged = checked.digests().iter();
            let silent = silent && !(review.has_findings() && review.found_problems());
            review.findings = Some(Findings {
                judged: judged
                    .filter(|(file, _)| review.covers(file))
                    .map(|(file, digest)| (file.clone(), digest.clone()))
                    .collect(),
                revision,
                ended: false,
                silent,
                before: BTreeMap::new(),
            });
        }
        let Some(checked) = checked.filter(|_| passed) else {
            return;
        };
        let review = review.clone();
        let approvals: Vec<_> = self
            .members
            .values()
            .filter(|m| m.role == review.role && m.delivered() && m.evidence.is_some())
            .cloned()
            .collect();
        let approved = |file: &String| {
            approvals.iter().any(|m| {
                let artifacts = m.artifacts.as_ref().filter(|_| m.covers(file));
                artifacts.is_some_and(|a| a.digest_of(file) == checked.digest_of(file))
            })
        };
        for other in self.members.values_mut().filter(|m| m.role == review.role) {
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
            let mut judged = findings.judged.iter();
            let together = !unscoped && judged.all(|(f, d)| corrected(f, d) && approved(f));
            if changed && (covers_all || together) {
                findings
                    .judged
                    .retain(|file, digest| corrected(file, digest));
                findings.ended = true;
                findings.before.clear();
            }
        }
    }

    /// Refuse to finish while findings of a `role` are open for the present
    /// content.
    pub(super) fn check_findings(&self, role: &str, observed: &Observed) -> Result<(), String> {
        let verifies = role == "verifier";
        let open: Vec<_> = self
            .members
            .iter()
            .filter(|(_, m)| {
                m.role == role
                    && m.status != "killed"
                    && m.findings.as_ref().is_some_and(|findings| {
                        // `finish` wants a review of new content anyway, but
                        // only one verifier, which can cover other files.
                        findings.judged_in(&observed.artifacts)
                            || ((m.files.is_empty() || verifies) && !findings.ended)
                    })
            })
            .collect();
        if open.is_empty() {
            return Ok(());
        }
        let otherwise = match self.mode {
            Mode::Teamwork => String::new(),
            Mode::Swarm => format!(", or kill that {role}"),
        };
        if !open.iter().any(|(_, m)| m.found_problems()) {
            let names: Vec<_> = open.iter().map(|(name, _)| name.as_str()).collect();
            return Err(format!(
                "Verifier {} gave no evidence, but reported no failure. Add it again under its name with a revised brief{otherwise}. Its result says what was missing. Return the work to its worker only if that shows a problem in the work.",
                names.join(", ")
            ));
        }
        // The run needs a review of everything, and a repeat keeps its files.
        let partial = !verifies && open.iter().any(|(_, m)| !m.files.is_empty());
        let recheck = if self.mode == Mode::Teamwork && partial {
            format!("add a reviewer with a new name. {OMIT_FILES}")
        } else {
            "add each of these checks again under its name.".to_owned()
        };
        let open: Vec<_> = open
            .into_iter()
            .map(|(name, m)| {
                if !m.found_problems() {
                    return format!("Verifier {name} gave no evidence.");
                }
                let files = m.checked_files();
                format!("{} {name} has open findings on {files}.", m.title())
            })
            .collect();
        // A command can fail for a reason that no digest shows.
        let doubt = if verifies {
            "do not hold or depend on anything but the declared files"
        } else {
            "do not hold or concern files that no member declared"
        };
        Err(format!(
            "{} Return the work to its worker, then {recheck} If the findings {doubt}, add the same {role} again with a revised brief{otherwise}.",
            open.join(" ")
        ))
    }

    /// Require a valid review of every deliverable. In Teamwork one reviewer has
    /// to approve all of them, so that somebody has judged the whole.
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
        self.check_findings("reviewer", observed)?;
        let missing = || {
            format!(
                "Missing or failed reviewer evidence for revision {}. Address findings, then add a reviewer, or the same one again under its name.",
                self.revision
            )
        };
        let files = observed.artifacts.digests();
        let approves_any = |m: &Member| files.keys().any(|file| m.approves(file, observed));
        let approves_all = |m: &Member| {
            // The name does not matter to a reviewer of everything.
            (m.files.is_empty() && m.approves("", observed))
                || (approves_any(m) && self.to_review(observed).all(|f| m.approves(f, observed)))
        };
        let full_reviewer = reviewers
            .iter()
            .any(|m| m.files.is_empty() && m.approves("", observed));
        let deleted = self.deleted_in_declared_dirs(files);
        let deleted_reviewed = full_reviewer
            || deleted.values().all(|path| {
                reviewers.iter().any(|m| {
                    m.delivered()
                        && m.evidence.is_some()
                        && m.files.iter().any(|file| super::path_within(file, path))
                        && m.artifacts.as_ref().is_some_and(|a| {
                            !observed.head_moved(a)
                                && a.digest_of(path).is_some_and(Option::is_none)
                        })
                })
            });
        if deleted_reviewed && reviewers.iter().any(|m| approves_all(m)) {
            return Ok(());
        }
        let any_reviewed = reviewers.iter().any(|m| approves_any(m));
        let uncovered = self.unreviewed(observed);
        if self.mode == Mode::Swarm && any_reviewed && uncovered.is_empty() && deleted_reviewed {
            return Ok(());
        }
        if let Some(outdated) = self.outdated_verdict("reviewer", observed) {
            return Err(outdated);
        }
        if reviewers.is_empty() || (uncovered.is_empty() && !any_reviewed) {
            return Err(missing());
        }
        let gap = if uncovered.is_empty() {
            "Each valid review covers only some of the deliverables.".to_owned()
        } else {
            format!(
                "No valid review covers {} at revision {}.",
                quote_files(uncovered),
                self.revision
            )
        };
        Err(match self.mode {
            Mode::Teamwork => format!(
                "{gap} One reviewer has to approve all deliverables together. Once the work is done, add a reviewer with a new name. {OMIT_FILES} One that had none can also judge again under its name."
            ),
            Mode::Swarm => format!(
                "{gap} Once a run has a reviewer, every deliverable needs a valid review, unless you kill all reviewers. Add a reviewer for these files, or omit files to check all deliverables."
            ),
        })
    }

    /// The deliverables that need a review.
    fn to_review<'a>(&'a self, observed: &'a Observed) -> impl Iterator<Item = &'a String> {
        let files = observed.artifacts.digests().iter();
        files
            .filter(|(file, digest)| digest.is_some() || !self.only_planned(file))
            .map(|(file, _)| file)
    }

    /// Those that no reviewer has approved as they are.
    pub(super) fn unreviewed<'a>(&'a self, observed: &'a Observed) -> Vec<&'a String> {
        let reviewers = self.members.values().filter(|m| m.status != "killed");
        let approved = |file: &str| reviewers.clone().any(|m| m.approves(file, observed));
        let files = self.to_review(observed);
        files.filter(|file| !approved(file)).collect()
    }

    /// Whether nobody ever saw or changed `file`, so that its absence is no
    /// deletion to review.
    fn only_planned(&self, file: &str) -> bool {
        let key = path_key(file);
        let peer = self.remote.as_ref().filter(|remote| remote.confirmed());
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
    }

    /// Whether `reviewer` looked at all deliverables, by the saved state. Only
    /// `finish` compares their content.
    pub(super) fn reviewed_all(&self, reviewer: &Member) -> bool {
        if reviewer.files.is_empty() {
            return self.is_current(reviewer);
        }
        let peer = self.remote.as_ref().filter(|remote| remote.confirmed());
        let mut delivered = peer.into_iter().flat_map(super::peer::Remote::files);
        delivered.all(|file| reviewer.covers(file))
            && self.deliverables().iter().all(|(file, may_be_absent)| {
                reviewer.covers(file) || (*may_be_absent && self.only_planned(file))
            })
    }
}
