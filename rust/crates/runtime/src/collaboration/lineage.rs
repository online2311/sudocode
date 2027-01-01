//! Member lineage: forking a worker checkpoint (`add(from=...)`) and replacing
//! an inactive member (`add(succeeds=...)`) atomically.
use super::{check_assignment, paths_overlap, wake, Binding, Member, NewMember, Run};
use serde_json::json;
use std::collections::BTreeSet;

fn push_unique(target: &mut Vec<String>, paths: impl IntoIterator<Item = String>) {
    let mut seen: BTreeSet<String> = target
        .iter()
        .map(|path| super::path_key(path).into_owned())
        .collect();
    for path in paths {
        let key = super::path_key(&path).into_owned();
        if seen.insert(key) {
            target.push(path);
        }
    }
}

impl Binding {
    /// Reuse an existing member only when role, brief, model, channel, and
    /// lineage match; repeat a finished check when its brief changes.
    pub fn existing_assignment_in_with_lineage(
        &self,
        spec: &NewMember,
        channel: Option<&str>,
        from: Option<&str>,
        succeeds: Option<&str>,
    ) -> Result<Option<String>, String> {
        self.existing_member(
            &spec.name,
            &spec.role,
            &spec.brief,
            spec.model.as_deref(),
            channel,
            (from, succeeds),
        )
    }

    pub(super) fn existing_member(
        &self,
        name: &str,
        role: &str,
        brief: &str,
        model: Option<&str>,
        channel: Option<&str>,
        (from, succeeds): (Option<&str>, Option<&str>),
    ) -> Result<Option<String>, String> {
        let channel = super::brief::normalize_channel(channel);
        self.update(|run| match run.members.get(name) {
            Some(member)
                if from.is_none() && succeeds.is_none() && run.repeats(member, role, brief) =>
            {
                run.check_limit().map(|()| None)
            }
            Some(member)
                if member.brief == brief
                    && member.role == role
                    && member.forked_from.as_deref() == from
                    && member.succeeded.as_deref() == succeeds
                    && run
                        .brief_posts
                        .get(name)
                        .is_none_or(|post| post.channel == channel) =>
            {
                member.check_model(name, model)?;
                Ok(Some(
                    json!({
                        "member": name,
                        "status": run.shown_status(name, member),
                        "model": member.present_model(),
                        "existing_agent": member.agent_id
                    })
                    .to_string(),
                ))
            }
            Some(_) => Err("Member name already reserved".into()),
            None => Ok(None),
        })
    }

    /// Reuse an existing member only when role, brief, model, and lineage
    /// match; repeat a finished check when its brief changes.
    pub fn existing_assignment_with_lineage(
        &self,
        name: &str,
        role: &str,
        brief: &str,
        model: Option<&str>,
        from: Option<&str>,
        succeeds: Option<&str>,
    ) -> Result<Option<String>, String> {
        self.existing_member(name, role, brief, model, None, (from, succeeds))
    }

    /// Whether `name` is a freshly forked worker launching with its source
    /// checkpoint before settling its own first turn.
    pub fn is_fork_start(&self, name: &str) -> Result<bool, String> {
        self.update(|run| {
            let member = run.members.get(name).ok_or("Unknown member")?;
            Ok(member.role == "worker" && member.checkpoint.is_some() && !member.has_settled())
        })
    }

    /// Fork a new worker from `from`'s saved checkpoint with a new read position
    /// and without carrying over `from`'s requests.
    pub fn fork(&self, spec: &NewMember, from: &str) -> Result<(), String> {
        check_assignment(spec)?;
        self.update(|run| {
            run.check_limit()?;
            if let Some(dep) = spec
                .depends_on
                .iter()
                .find(|dep| !run.members.contains_key(*dep))
            {
                return Err(format!("Unknown dependency: {dep}"));
            }
            if run.members.contains_key(&spec.name) {
                return Err("Member name already reserved".into());
            }
            if spec.role != "worker" {
                return Err(
                    "Only a worker can be created by forking with `from`. Nothing was saved."
                        .into(),
                );
            }
            let source = run
                .members
                .get(from)
                .ok_or_else(|| format!("Unknown member {from:?}. Nothing was saved."))?;
            if source.role != "worker" {
                return Err(format!(
                    "Cannot fork from {} {from}: only workers can be forked. Nothing was saved.",
                    source.role
                ));
            }
            let Some(checkpoint) = source.checkpoint.clone() else {
                return Err(format!(
                    "Worker {from} has no saved checkpoint to fork from. Nothing was saved."
                ));
            };
            if run.knows_more(from, &spec.name) {
                return Err(format!(
                    "Cannot fork from {from}, because {from} may have read restricted channel posts that {} may not see. Nothing was saved.",
                    spec.name
                ));
            }
            run.permits()?;
            run.check_capacity(&spec.role)?;
            let mut member = Member::new(spec, run.revision, run.board_head());
            member.checkpoint = Some(checkpoint);
            member.forked_from = Some(from.to_owned());
            run.members.insert(spec.name.clone(), member);
            run.check_asked(&spec.name)?;
            run.check_room()
        })
    }

    /// Replace an inactive member `old` with `spec` in one atomic state change,
    /// transferring files, legacy writes/holds, open requests, and downstream
    /// `depends_on` edges, then retiring `old`.
    pub fn succeed(&self, spec: &NewMember, old: &str) -> Result<(), String> {
        check_assignment(spec)?;
        self.check_record()?;
        self.update(|run| {
            let old_member = validate_successor(run, spec, old)?;
            let (files, written) = transfer_files(run, spec, old, &old_member)?;
            let questions = load_recipient_questions(&self.store, run, old)?;

            let mut new_member = Member::new(spec, run.revision, run.board_head());
            new_member.files = files;
            new_member.written = written;
            new_member.findings = (spec.role != "worker" && old_member.status != "killed")
                .then(|| old_member.findings.clone())
                .flatten();
            new_member.succeeded = Some(old.to_owned());

            if let Some(retired) = run.members.get_mut(old) {
                retired.status = "killed".into();
                retired.pending = None;
                retired.held = None;
                retired.work = wake::Work::default();
            }
            run.check_places(&spec.role)?;
            run.members.insert(spec.name.clone(), new_member);

            retarget_dependencies(run, old, &spec.name);
            run.transfer_requests_for_successor(old, &spec.name, &questions)?;
            run.check_asked(&spec.name)?;
            run.settle_blocks();
            run.check_room()
        })
    }
}

fn validate_successor(run: &Run, spec: &NewMember, old: &str) -> Result<Member, String> {
    run.check_limit()?;
    if spec.name == old {
        return Err(
            "Expected a new member name to succeed an earlier one. Nothing was saved.".into(),
        );
    }
    if run.members.contains_key(&spec.name) {
        return Err("Member name already reserved".into());
    }
    let downstream = run.downstream_closure(old);
    if let Some(dep) = spec
        .depends_on
        .iter()
        .find(|dep| *dep == old || downstream.contains(*dep))
    {
        return Err(if dep == old {
            format!("A successor cannot depend on {old}, which it replaces. Nothing was saved.")
        } else {
            format!(
                "A successor cannot depend on {dep}, which depends on {old} (would create a depends_on cycle). Nothing was saved."
            )
        });
    }
    if let Some(dep) = spec
        .depends_on
        .iter()
        .find(|dep| !run.members.contains_key(*dep))
    {
        return Err(format!("Unknown dependency: {dep}"));
    }
    run.permits()?;
    if run.members.len() >= 256 {
        return Err("Member name reserved or run capacity reached".into());
    }
    if let Some((successor, _)) = run
        .members
        .iter()
        .find(|(_, m)| m.succeeded.as_deref() == Some(old))
    {
        return Err(format!(
            "{old} was already succeeded by {successor}; succeed {successor} instead. Nothing was saved."
        ));
    }
    let old_member = run
        .members
        .get(old)
        .ok_or_else(|| format!("Unknown member {old:?}. Nothing was saved."))?
        .clone();
    if let Some(parent) = old_member.parent.as_deref() {
        return Err(format!(
            "Cannot succeed helper {old} of {parent}; manage or retire it through its parent instead. Nothing was saved."
        ));
    }
    if old_member.role != spec.role {
        return Err(format!(
            "Cannot succeed {} {old} with a {}. Role must match. Nothing was saved.",
            old_member.role, spec.role
        ));
    }
    if old_member.at_work() {
        return Err(format!(
            "Cannot succeed {old} while it is at work ({}). Stop or wait for it first. Nothing was saved.",
            old_member.status
        ));
    }
    if run.knows_more(old, &spec.name) {
        return Err(format!(
            "Cannot succeed {old}, because {old} may have read restricted channel posts that {} may not see. Nothing was saved.",
            spec.name
        ));
    }
    Ok(old_member)
}

fn transfer_files(
    run: &Run,
    spec: &NewMember,
    old: &str,
    old_member: &Member,
) -> Result<(Vec<String>, Vec<String>), String> {
    let mut files = old_member.files.clone();
    push_unique(&mut files, spec.files.iter().cloned());
    if files.len() > 64 {
        return Err("Expected up to 64 relative files paths. Nothing was saved.".into());
    }
    let mut written = old_member.written.clone();
    push_unique(&mut written, old_member.held.iter().flatten().cloned());

    for (other_name, other) in &run.members {
        if other_name == old || !(other.at_work() || other.holding()) {
            continue;
        }
        if files
            .iter()
            .chain(&written)
            .any(|path| other.paths().any(|owned| paths_overlap(path, owned)))
        {
            return Err(format!(
                "Cannot succeed {old}: transferred files conflict with {other_name}. Nothing was saved."
            ));
        }
    }
    Ok((files, written))
}

type RecipientQuestion = (u64, String, String, Vec<super::attachments::Attachment>);

fn load_recipient_questions(
    store: &crate::session_tasks::TaskStore,
    run: &Run,
    old: &str,
) -> Result<Vec<RecipientQuestion>, String> {
    let refs = run.question_refs_for_recipient(old);
    if refs.is_empty() {
        return Ok(Vec::new());
    }
    let event_refs: Vec<_> = refs.iter().map(|(_, _, event, _)| event).collect();
    let events = store.events(&run.record, &event_refs)?;
    Ok(refs
        .into_iter()
        .zip(events)
        .map(|((number, actor, _, files), event)| {
            let text = event.body["text"].as_str().unwrap_or_default().to_owned();
            (number, actor, text, files)
        })
        .collect())
}

fn retarget_dependencies(run: &mut Run, old: &str, new: &str) {
    for (name, member) in &mut run.members {
        if name == old || name == new || !member.depends_on.iter().any(|dep| dep == old) {
            continue;
        }
        let mut updated = Vec::with_capacity(member.depends_on.len());
        let mut seen = BTreeSet::new();
        for dep in &member.depends_on {
            let target = if dep == old { new } else { dep.as_str() };
            if seen.insert(target.to_owned()) {
                updated.push(target.to_owned());
            }
        }
        member.depends_on = updated;
    }
}
