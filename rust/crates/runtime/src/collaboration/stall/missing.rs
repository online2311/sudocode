//! What a run still needs until it can finish, and how it gets that.
//!
//! As for requests, a step is named only if the check of the action itself allows
//! it.
use super::super::evidence::Observed;
use super::super::findings::{quote_files, SHOWN};
use super::super::peer::Remote;
use super::super::requests::{judges, Room};
use super::super::{Member, Mode, Run};

/// More files than this do not fit beside a step.
const NAMED_BYTES: usize = 240;

/// Why the run is not finished, and what the coordinator can do about it.
type Need = (String, String);

/// Why `finish` still refuses work that a verifier approved.
enum Lack<'a> {
    /// What this check did not approve is there again.
    Rejected(&'a String),
    /// These files need a review, or without any, all of them together.
    Review(Vec<&'a String>),
}

impl Run {
    /// What is left if nobody can be added any more.
    fn start_over(&self) -> String {
        format!("tell the user that this run has no place for more work, and that only {} stop and a new run lead on", self.mode.slash())
    }

    /// The way on without the member `name`, which cannot run again.
    pub(super) fn go_without(&self, name: &str, room: &Room<'_>) -> String {
        if self.check_retire(name).is_err() {
            return self.correct_work(name, room);
        }
        // A check that still needs an answer only ends its present attempt.
        if self.unanswered(name) || !room.takes_member() {
            format!("kill {name}")
        } else {
            format!("kill {name}, and add its work under a new name if it is still needed")
        }
    }

    fn check_again(&self, name: &str, room: &Room<'_>) -> String {
        self.repeat(name, room)
            .unwrap_or_else(|| self.go_without(name, room))
    }

    /// Have the work corrected that the check `name` judged, and judged again.
    fn correct_work(&self, name: &str, room: &Room<'_>) -> String {
        self.try_correct_work(name, room)
            .unwrap_or_else(|| self.start_over())
    }

    fn try_correct_work(&self, name: &str, room: &Room<'_>) -> Option<String> {
        let check = self.members.get(name)?;
        let again = if self.repeat(name, room).is_some() {
            format!("add the check {name} again")
        } else {
            let new = format!("add a {} with a new name and without files", check.role);
            self.try_add(&check.role, &new, room)?
        };
        let mut workers = self.members.iter().filter(|(_, m)| m.role == "worker");
        let correct = if workers.any(|(name, m)| judges(&check.paths(), m) && self.can_return(name))
        {
            "return the work to its worker".to_owned()
        } else {
            self.try_add("worker", "add a worker to correct it", room)?
        };
        Some(format!("{correct}, then {again}"))
    }

    /// How the coordinator gets another `role`. If there is a place for it, `new`
    /// says that.
    fn add(&self, role: &str, new: &str, room: &Room<'_>) -> String {
        self.try_add(role, new, room)
            .unwrap_or_else(|| self.start_over())
    }

    fn try_add(&self, role: &str, new: &str, room: &Room<'_>) -> Option<String> {
        if !room.takes_member() {
            return None;
        }
        if self.check_capacity(role).is_ok() {
            return Some(new.to_owned());
        }
        // A repeated check keeps its place.
        let mut checks = self.members.iter().filter(|(_, m)| {
            m.role == role && (role == "verifier" || (role == "reviewer" && m.files.is_empty()))
        });
        if let Some(step) = checks.find_map(|(name, _)| self.repeat(name, room)) {
            return Some(step);
        }
        let (name, unseen) = self.dispensable(role)?;
        let loss = if unseen {
            ", whose files then need no approval,"
        } else {
            ","
        };
        Some(format!(
            "kill a member that is not needed any more, such as {name}{loss} then {new}"
        ))
    }

    /// A member whose place another `role` can take, and whether files that no
    /// check approved are no deliverables any more without it.
    fn dispensable(&self, role: &str) -> Option<(&String, bool)> {
        let files = self.deliverables();
        let mut run = self.clone();
        let mut takes = Vec::new();
        for (name, m) in &self.members {
            if m.status == "killed" || run.retire(name).is_err() {
                continue;
            }
            if run.check_capacity(role).is_ok() {
                let left = run.deliverables();
                let mut lost = files.keys().filter(|file| !left.contains_key(*file));
                let unseen = lost.any(|file| !self.saw(file, m));
                let valid = m.evidence.is_some() && self.is_current(m);
                // The step after this can be to add the check with findings again.
                let needed = valid || m.findings.is_some();
                takes.push(((needed, unseen, m.role == "worker"), name));
            }
            run.members.insert(name.clone(), m.clone());
        }
        let ((_, unseen, _), name) = takes.into_iter().min()?;
        Some((name, unseen))
    }

    /// Whether a check approved `file` as the latest work of `worker` left it.
    fn saw(&self, file: &str, worker: &Member) -> bool {
        self.members.values().any(|m| {
            let seen = m.artifacts.as_ref().and_then(|seen| seen.digest_of(file));
            m.delivered()
                && m.evidence.is_some()
                && m.covers(file)
                && (self.is_current(m) || Some(m.revision) >= worker.delivered_revision)
                && seen.is_some()
        })
    }

    /// The first check for which `test` holds. One that found problems goes before
    /// one that only gave no evidence.
    fn worst(&self, test: &dyn Fn(&Member) -> bool) -> Option<(&String, &Member)> {
        let mut checks: Vec<_> = self.members.iter().filter(|(_, m)| test(m)).collect();
        checks.sort_by_key(|(_, m)| !m.found_problems());
        checks.into_iter().next()
    }

    /// The first thing that is missing in a run in which no member is stuck.
    pub(super) fn missing(&self, room: &Room<'_>) -> Need {
        let find = |test: &dyn Fn(&Member) -> bool| self.members.iter().find(|(_, m)| test(m));
        let check = |m: &Member| m.role != "worker" && m.delivered();
        let silent = |m: &Member| m.evidence.is_none() && !m.findings_ended();
        if let Some((name, m)) = self.worst(&|m| check(m) && self.is_current(m) && silent(m)) {
            if m.found_problems() {
                let why = format!("Check {name} found problems.");
                return (why, self.correct_work(name, room));
            }
            let why = format!("Check {name} gave no evidence.");
            return (why, self.check_again(name, room));
        }
        if let Some((why, Some(step))) = self.paused(room, |m| m.role != "worker") {
            return (why, step);
        }
        if let Some((name, _)) = find(&|m| m.status == "queued") {
            let why = format!("Member {name} is queued and cannot start.");
            return (why, self.go_without(name, room));
        }
        if find(&|m| m.role == "worker" && m.delivered()).is_none()
            && !self.remote.as_ref().is_some_and(Remote::confirmed)
        {
            let why = "No worker has delivered a result.";
            return (why.into(), self.add("worker", "add a worker", room));
        }
        // The work went on since, but nobody has looked whether it is right now.
        if let Some((name, m)) = self.worst(&|m| check(m) && m.has_findings()) {
            let result = if m.found_problems() {
                "found problems"
            } else {
                "gave no evidence"
            };
            return (
                format!("Check {name} {result} and has not approved the work since."),
                self.check_again(name, room),
            );
        }
        let approved = |m: &Member| m.role == "reviewer" && check(m) && m.evidence.is_some();
        if self.mode == Mode::Teamwork && find(&|m| approved(m) && self.reviewed_all(m)).is_none() {
            return self.needs_review(&[], room);
        }
        let verified = self.approvals("verifier");
        if verified.is_empty() {
            return (
                "No verifier has approved the work yet.".into(),
                self.add("verifier", "add a verifier", room),
            );
        }
        // `finish` is next as soon as one of them lacks nothing.
        let lacks = verified.iter().map(|(_, seen)| self.lacks(seen));
        let first = lacks.collect::<Option<Vec<_>>>();
        match first.and_then(|lacks| lacks.into_iter().next()) {
            Some(Lack::Rejected(name)) if !self.members[name].found_problems() => (
                format!("The work is again as when check {name} gave no evidence."),
                self.check_again(name, room),
            ),
            Some(Lack::Rejected(name)) => (
                format!("What check {name} found problems in is there again."),
                self.correct_work(name, room),
            ),
            Some(Lack::Review(files)) => self.needs_review(&files, room),
            None => (
                "The work is delivered but not finished.".into(),
                format!("call {}(action=finish)", self.mode.tool()),
            ),
        }
    }

    /// Have `files` reviewed, or everything together without any.
    fn needs_review(&self, files: &[&String], room: &Room<'_>) -> Need {
        let named = quote_files(files.iter().copied());
        // Without a free place, one reviewer has to cover what another one did.
        if self.mode == Mode::Teamwork
            || files.is_empty()
            || files.len() > SHOWN
            || named.len() > NAMED_BYTES
            || self.check_capacity("reviewer").is_err()
        {
            return (
                "No reviewer has approved all deliverables together yet.".into(),
                self.add("reviewer", "add a reviewer without files", room),
            );
        }
        (
            format!("No reviewer has approved {named}."),
            self.add("reviewer", "add a reviewer for these files", room),
        )
    }

    /// Whoever approved the present work as a `role`, and the deliverables as it saw
    /// them. Only `finish` reads them, so what the user changed since is not known.
    fn approvals(&self, role: &str) -> Vec<(&Member, Observed)> {
        let approved = self
            .members
            .values()
            .filter(|m| m.role == role && m.delivered() && m.evidence.is_some());
        let present = approved.filter_map(|m| {
            let seen = m.artifacts.as_ref()?;
            let observed = Observed::as_checked(seen, self);
            observed.outdates(seen).is_none().then_some((m, observed))
        });
        present.collect()
    }

    /// Why `finish` still refuses the work that a verifier approved as in
    /// `observed`. `None` if it can accept it, or if a reviewer approved the present
    /// work with other content. Then only `finish` can tell which one is outdated,
    /// because it reads the files.
    fn lacks<'a>(&'a self, observed: &'a Observed) -> Option<Lack<'a>> {
        if self.check_finish(observed).is_ok() {
            return None;
        }
        let reviewed = self.approvals("reviewer");
        let rejected = self
            .worst(&|m| m.found_in(observed) && reviewed.iter().all(|(_, seen)| m.found_in(seen)));
        if let Some((name, _)) = rejected {
            return Some(Lack::Rejected(name));
        }
        let mut files = self.unreviewed(observed);
        files.retain(|file| !reviewed.iter().any(|(m, _)| m.covers(file)));
        let everything = reviewed.iter().any(|(m, _)| self.reviewed_all(m));
        if files.is_empty() && (everything || (self.mode == Mode::Swarm && !reviewed.is_empty())) {
            return None;
        }
        Some(Lack::Review(files))
    }
}
