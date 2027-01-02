//! The user takes control of the tools and returns them. Members stop for it
//! without a failure and continue by themselves.
use super::launch::{start_ready, Starter};
use super::{AgentJob, Assignment, FsBackend, NewMember, PermissionMode};
use runtime::background_tasks::BackgroundTasks;
use std::fmt::Write as _;
use std::sync::Arc;

/// Whether the user's pause, and nothing else, stopped this job.
pub(super) fn taken_over(job: &AgentJob, a: &Assignment) -> bool {
    let tasks = job.subagent.as_ref().and_then(|s| s.tasks.as_ref());
    tasks.is_some_and(|tasks| tasks.taken_over(&a.pid))
}

/// If the user has control now, evaluate the members once the tools are
/// returned. That covers those that stopped and those that could not start.
pub(super) fn start_on_return(
    a: &Assignment,
    mode: Option<PermissionMode>,
    fs: &Arc<dyn FsBackend>,
    tasks: &BackgroundTasks,
) -> bool {
    let (member, fs, registry) = (a.clone(), Arc::clone(fs), tasks.clone());
    tasks.on_return(move |returning| {
        // The one who returns the tools does not wait for files and launches.
        let runtime = member.route.runtime.clone();
        runtime.spawn_blocking(move || loop {
            let _returning = &returning;
            // The next pause ends only after this evaluation, so nothing starts
            // while the user has control again.
            let operation = registry.begin_operation();
            if operation.is_ok() {
                start_ready(&member.binding, &Starter::Member(&member, mode), &fs);
            }
            // A pause that began meanwhile refused members. Its return tries
            // again, unless that has come already.
            if start_on_return(&member, mode, &fs, &registry) || operation.is_ok() {
                return;
            }
        });
    })
}

/// What a worker is told when it continues. `work` tells what called it after its
/// latest result, or is `None` without a saved session.
pub(super) fn brief(member: &NewMember, news: &str, work: Option<&str>) -> String {
    let session = work.map_or_else(
        || "This is a new session, which does not show the attempt that was stopped.".to_owned(),
        |work| format!("This continues your last saved session, which does not show the attempt that was stopped. {work}"),
    );
    let mut brief = format!(
        "{news}\n{session} Continue the work, and read your files again before you rely on them."
    );
    if work.is_none() {
        let _ = write!(brief, "\nOriginal assignment: {}", member.brief);
    }
    brief
}
