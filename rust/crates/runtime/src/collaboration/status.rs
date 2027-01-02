//! Structured business status sections (C12): requests, progress posts,
//! `[done]` completion posts, and verification evidence.
use super::evidence::Observed;
use super::reader::{Post, PostKind};
use super::{exact, Member, Mode, Run, TaskStore};
use std::fmt::Write as _;

const EXCERPT_BYTES: usize = 96;
const SHOWN_POSTS: usize = 3;

impl Run {
    /// Structured board post summaries (Swarm only): progress vs `[done]` completion posts.
    pub(super) fn describe_posts(&self, status: &mut String) {
        if self.mode != Mode::Swarm {
            return;
        }
        let progress: Vec<_> = self
            .post_index
            .iter()
            .filter(|post| post.kind == PostKind::Progress)
            .collect();
        let done: Vec<_> = self
            .post_index
            .iter()
            .filter(|post| post.kind == PostKind::Done)
            .collect();
        format_post_bucket("Progress posts", &progress, status);
        format_post_bucket("Completion posts ([done])", &done, status);
    }

    /// Structured verification summary: per-check status, evidence, findings, and outdated reason.
    pub(super) fn describe_verification(&self, status: &mut String) {
        let checks: Vec<_> = self
            .members
            .iter()
            .filter(|(_, m)| m.role != "worker" && m.status != "killed")
            .collect();
        if checks.is_empty() && self.prior_checks.is_empty() {
            status.push_str("\nVerification: none yet");
            return;
        }
        status.push_str("\nVerification:");
        for (name, m) in checks {
            let state = self
                .left_status(m)
                .unwrap_or_else(|| self.shown_status(name, m));
            let _ = write!(status, "\n  - {name} ({}) {state}", m.role);
            if matches!(m.status.as_str(), "delivered" | "waiting") {
                let scoped = m.role == "reviewer" && !m.files.is_empty();
                let evidence = match &m.evidence {
                    Some(evidence) if scoped || self.is_current(m) => {
                        format!("evidence {evidence}")
                    }
                    Some(_) => format!("evidence outdated (since revision {})", self.assigned()),
                    None if self.is_current(m) => "evidence missing or failed".into(),
                    None if m.has_findings() && m.found_problems() => {
                        "evidence open findings".into()
                    }
                    None if m.has_findings() => "evidence missing or failed".into(),
                    None => "evidence outdated".into(),
                };
                let _ = write!(status, " · {evidence}");
                if let Some(reason) = self.outdated_check_reason(m) {
                    let _ = write!(status, " · outdated: {reason}");
                }
            }
            if m.has_findings() {
                let kind = if m.found_problems() {
                    "open findings"
                } else {
                    "open silent findings"
                };
                let _ = write!(status, " · {kind}");
            } else if m.findings_ended() {
                status.push_str(" · findings resolved");
            }
        }
        for (name, m) in &self.prior_checks {
            let _ = write!(
                status,
                "\n  - {name} ({}) prior attempt {} · {}",
                m.role, m.generation, m.status
            );
        }
    }

    fn outdated_check_reason(&self, m: &Member) -> Option<String> {
        let checked = m.artifacts.as_ref()?;
        let observed = Observed::as_checked(checked, self);
        let scoped = m.role == "reviewer" && !m.files.is_empty();
        if scoped {
            observed.scoped_outdates(checked, &m.files, |_, _| false)
        } else {
            observed.outdates(checked)
        }
    }
}

fn format_post_bucket(label: &str, posts: &[&Post], status: &mut String) {
    let _ = write!(status, "\n{label}: {}", posts.len());
    if posts.is_empty() {
        return;
    }
    let skipped = posts.len().saturating_sub(SHOWN_POSTS);
    let shown: Vec<_> = posts[skipped..]
        .iter()
        .map(|post| match post.channel_opt() {
            Some(ch) => format!("#{} @{} in #{ch}", post.seq, post.actor),
            None => format!("#{} @{}", post.seq, post.actor),
        })
        .collect();
    if skipped > 0 {
        let _ = write!(status, " (latest: {}; {skipped} earlier)", shown.join(", "));
    } else {
        let _ = write!(status, " ({})", shown.join(", "));
    }
}

fn excerpt(text: &str) -> String {
    let mut line = exact::name(text);
    if line.len() > EXCERPT_BYTES {
        line.truncate(line.floor_char_boundary(EXCERPT_BYTES));
        line.push('…');
    }
    line
}

impl TaskStore {
    /// Insert one-line board excerpts directly under the `Progress posts:` and
    /// `Completion posts ([done]):` sections when reading status from the store
    /// (best-effort if the record is unavailable).
    pub(super) fn enrich_status(&self, run: &Run, status: &mut String) {
        if run.mode != Mode::Swarm || run.post_index.is_empty() {
            return;
        }
        let mut recent = Vec::new();
        for kind in [PostKind::Progress, PostKind::Done] {
            let matching: Vec<_> = run
                .post_index
                .iter()
                .filter(|post| post.kind == kind)
                .collect();
            let start = matching.len().saturating_sub(SHOWN_POSTS);
            for post in &matching[start..] {
                recent.push((*post).clone());
            }
        }
        if recent.is_empty() {
            return;
        }
        let Ok(texts) = self.texts(&run.record, &recent) else {
            return;
        };
        let mut progress_lines = Vec::new();
        let mut done_lines = Vec::new();
        for (post, text) in texts {
            let where_ = post
                .channel_opt()
                .map_or_else(String::new, |ch| format!(" in #{ch}"));
            match post.kind {
                PostKind::Done => done_lines.push(format!(
                    "  [done] #{} @{}{where_}: {}",
                    post.seq,
                    post.actor,
                    excerpt(&text)
                )),
                PostKind::Progress => progress_lines.push(format!(
                    "  [progress] #{} @{}{where_}: {}",
                    post.seq,
                    post.actor,
                    excerpt(&text)
                )),
                PostKind::Brief => {}
            }
        }
        insert_under_section(status, "\nProgress posts:", &progress_lines);
        insert_under_section(status, "\nCompletion posts ([done]):", &done_lines);
    }
}

fn insert_under_section(status: &mut String, heading: &str, lines: &[String]) {
    if lines.is_empty() {
        return;
    }
    let Some(start) = status.find(heading) else {
        return;
    };
    let line_end = status[start + 1..]
        .find('\n')
        .map_or(status.len(), |offset| start + 1 + offset);
    let block = format!("\n{}", lines.join("\n"));
    status.insert_str(line_end, &block);
}
