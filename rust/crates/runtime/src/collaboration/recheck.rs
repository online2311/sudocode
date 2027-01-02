//! Repeat a check under its name. It goes back to the queue, so it starts as a
//! new check does and judges the files as they are then.
use super::{check_assignment, path_key, pause::PAUSED, Binding, Member, NewMember, Run};

impl Run {
    /// Whether this check may run again, and whether only with a revised brief.
    /// Only a verdict on the present work needs one, so that the same call twice
    /// does not repeat the check.
    pub(super) fn retries(&self, member: &Member) -> Option<bool> {
        match member.status.as_str() {
            _ if member.role == "worker" => None,
            // A retired check can be needed again, as one that was stopped to
            // return the work is after the correction.
            "failed" | "environment_blocked" | "killed" | PAUSED => Some(false),
            "delivered" => Some(self.is_current(member)),
            _ => None,
        }
    }

    /// Whether adding `member` with this role and brief repeats it.
    pub(super) fn repeats(&self, member: &Member, role: &str, brief: &str) -> bool {
        let revised = self.retries(member).filter(|_| member.role == role);
        revised.is_some_and(|revised| !revised || member.brief != brief)
    }

    /// Why no further attempt of this check can begin now.
    pub(super) fn check_attempt(&self, member: &Member) -> Result<(), String> {
        if member.stopping {
            return Err(
                "Wait until the stopped attempt of this check ended, then add it again".into(),
            );
        }
        if self.prior_checks.len() >= 64 {
            return Err("This run has repeated 64 checks. Add a check with a new name.".into());
        }
        // A retired check gave up its place.
        if member.status == "killed" {
            self.check_places(&member.role)?;
        }
        Ok(())
    }
}

impl Binding {
    /// Queue the check `spec.name` again. What it approved before stops counting
    /// at once, and what it found stays open until an attempt answers it.
    pub fn recheck(&self, spec: &NewMember) -> Result<(), String> {
        check_assignment(spec)?;
        self.update(|run| {
            run.check_limit()?;
            run.permits()?;
            let previous = run.members.get(&spec.name).ok_or("Unknown member")?;
            if !run.repeats(previous, &spec.role, &spec.brief) {
                return Err("Member name already reserved".into());
            }
            run.check_attempt(previous)?;
            let keys = |files: &[String]| -> Vec<_> {
                files.iter().map(|f| path_key(f).into_owned()).collect()
            };
            if keys(&previous.files) != keys(&spec.files) {
                return Err(
                    "A repeated check keeps its files. Omit files, or add a check with a new name."
                        .into(),
                );
            }
            run.check_repeated(&spec.name)?;
            let previous = previous.clone();
            // It ran before, so a member that was retired since does not hold it up.
            let mut depends_on = previous.depends_on.clone();
            depends_on.retain(|dep| run.members.get(dep).is_some_and(|m| m.status != "killed"));
            let member = Member {
                files: previous.files.clone(),
                depends_on,
                agent_id: previous.agent_id.clone(),
                past_agent_ids: previous.past_agent_ids.clone(),
                revision: previous.revision,
                generation: previous.generation,
                failed_launches: previous.failed_launches,
                checkpoint: previous.checkpoint.clone(),
                // What a retired check found was given up with it.
                findings: previous
                    .findings
                    .clone()
                    .filter(|_| previous.status != "killed"),
                unread_results: previous.unread_results.clone(),
                queued_results: previous.queued_results.clone(),
                ..Member::new(spec, run.revision, run.board_head())
            };
            run.members.insert(spec.name.clone(), member);
            if !previous.paused() {
                let prior = Member {
                    brief: String::new(),
                    artifacts: None,
                    findings: None,
                    unread_results: Vec::new(),
                    queued_results: Vec::new(),
                    ..previous
                };
                run.prior_checks.push((spec.name.clone(), prior));
            }
            run.check_room()
        })
    }
}
