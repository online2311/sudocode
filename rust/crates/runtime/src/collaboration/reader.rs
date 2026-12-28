//! The board as its participants read it, in pages that fit a tool result.
use super::record::{Call, EventRef, Record};
use super::{field, Binding, Mode, Phase, Run, TaskStore};
use crate::agent_mailbox::neutralize_untrusted_markup;
use crate::conversation::OFFLOAD_THRESHOLD_DEFAULT;
use crate::ToolDispatchContext;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fmt::Write as _;
use std::sync::{Arc, Mutex, PoisonError};

const COORDINATOR: &str = "coordinator";
/// The largest page. A longer tool result reaches the model only as a preview,
/// and hooks can still add text to this one.
const PAGE_BYTES: usize = OFFLOAD_THRESHOLD_DEFAULT / 5 * 4;

/// A post as the snapshot keeps it. The text is in the record.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Post {
    seq: u64,
    actor: String,
    /// The members that the text calls, `all` and `coordinator`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    calls: Vec<String>,
    #[serde(flatten)]
    event: EventRef,
}

/// How far the coordinator has read. A member has the same state, but it counts
/// only once the member's session is saved as well.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct Reader {
    read: u64,
    /// Its last wait asked for any new post and not only for a call.
    any_post: bool,
}

/// A page on its way to the reader.
#[derive(Debug, Clone)]
struct Receipt {
    binding: Binding,
    pid: Option<String>,
    from: u64,
    next: u64,
}

impl Receipt {
    /// The reader has this page, so its next one starts behind it.
    fn apply(&self) -> Result<(), String> {
        self.binding.update(|run| {
            let actor = run.participant(self.pid.as_deref())?;
            // Pages count only without a gap between them.
            let read = run.read_position(&actor);
            if self.from <= read && read < self.next {
                match run.members.get_mut(&actor) {
                    Some(member) => member.staged_read = Some(self.next),
                    None => run.coordinator.read = self.next,
                }
            }
            Ok(())
        })
    }
}

/// The board page that one tool call returned. The runtime confirms it after the
/// complete result is saved. Otherwise the reader gets the page again.
#[derive(Debug, Clone, Default)]
pub struct PageSlot(Arc<Mutex<Option<Receipt>>>);

impl PageSlot {
    fn set(&self, receipt: Option<Receipt>) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = receipt;
    }

    /// The model did not get the complete page.
    pub fn discard(&self) {
        self.set(None);
    }

    /// The model got the page and its result is saved. The run can have ended
    /// since, which is no reason to fail the turn.
    pub fn confirm(&self) {
        let receipt = self.0.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some(Err(error)) = receipt.map(|receipt| receipt.apply()) {
            tracing::warn!(%error, "the board page stays unread");
        }
    }
}

impl Run {
    pub(super) fn board_head(&self) -> u64 {
        self.post_index.len() as u64
    }

    fn participant(&self, pid: Option<&str>) -> Result<String, String> {
        let Some(pid) = pid else {
            return Ok(COORDINATOR.into());
        };
        let mut members = self.members.iter();
        members
            .find(|(_, m)| m.agent_id == pid && m.status == "working")
            .map(|(name, _)| name.clone())
            .ok_or_else(|| "Inactive member".into())
    }

    fn read_position(&self, actor: &str) -> u64 {
        self.members
            .get(actor)
            .map_or(self.coordinator.read, |m| m.staged_read.unwrap_or(m.read))
    }

    /// A run of an earlier version kept the texts of its board in the snapshot.
    /// Stop it openly instead of going on with an empty board.
    pub(crate) fn stop_unreadable(&mut self) {
        if self.old_posts.take().is_none() || self.mode != Mode::Swarm {
            return;
        }
        if self.phase == Phase::Running {
            self.phase = Phase::Stopped;
            for member in self.members.values_mut() {
                if matches!(member.status.as_str(), "working" | "queued" | "blocked") {
                    member.status = "stopped".into();
                }
            }
        }
        self.unreadable = Some(
            "An earlier version saved this run, and its board cannot be read. Start a new run with /swarm <task>."
                .into(),
        );
    }

    /// Note post `seq` for each member that it calls. Returns the names it calls
    /// and those that call nobody.
    fn call_members<'a>(
        &mut self,
        actor: &str,
        text: &'a str,
        seq: u64,
    ) -> (Vec<String>, Vec<&'a str>) {
        let mut workers = self
            .members
            .iter_mut()
            .filter(|(name, m)| *name != actor && m.role == "worker" && m.status != "killed")
            .collect::<Vec<_>>();
        for (_, member) in workers.iter_mut().filter(|(_, m)| m.any_post) {
            member.pending = Some(seq);
        }
        let mut calls: Vec<String> = Vec::new();
        let mut unmatched = Vec::new();
        for target in mentions(text) {
            if target == actor || calls.iter().any(|name| name == target) {
                continue;
            }
            let mut found = matches!(target, "all" | COORDINATOR);
            for (name, member) in &mut workers {
                if target == "all" || target == *name {
                    member.pending = Some(seq);
                    found = true;
                }
            }
            if found {
                calls.push(target.to_owned());
            } else if !unmatched.contains(&target) {
                unmatched.push(target);
            }
        }
        (calls, unmatched)
    }
}

impl TaskStore {
    /// What `/swarm board` shows. It moves nobody's read position.
    pub(super) fn board_page(&self, run: &Run, args: &str) -> Result<String, String> {
        if run.mode != Mode::Swarm {
            return Err("Use /swarm board".into());
        }
        if let Some(reason) = &run.unreadable {
            return Err(reason.clone());
        }
        let posts = &run.post_index;
        let usage = "Usage: /swarm board [since [limit: 1-50]]";
        let mut bounds = args.split_whitespace().skip(1);
        let since = bounds
            .next()
            .map(str::parse::<usize>)
            .transpose()
            .map_err(|_| usage)?
            .unwrap_or_else(|| posts.len().saturating_sub(50));
        let limit = bounds
            .next()
            .map(str::parse::<usize>)
            .transpose()
            .map_err(|_| usage)?
            .unwrap_or(50);
        if bounds.next().is_some() || !(1..=50).contains(&limit) || since > posts.len() {
            return Err(usage.into());
        }
        let mut page = String::new();
        let next = (since + limit).min(posts.len());
        for (post, text) in self.texts(&run.record, &posts[since..next])? {
            // A member wrote this text. It must not control the terminal.
            let text = text.replace(|ch: char| ch.is_control() && !matches!(ch, '\n' | '\t'), "");
            let _ = write!(page, "\n#{} {} {text}", post.seq, post.actor);
        }
        if next < posts.len() {
            let _ = write!(page, "\nNext: /swarm board {next} {limit}");
        } else {
            let _ = write!(page, "\nBoard end #{next}");
        }
        Ok(page)
    }

    fn texts<'a>(
        &self,
        record: &Record,
        posts: &'a [Post],
    ) -> Result<Vec<(&'a Post, String)>, String> {
        let references: Vec<_> = posts.iter().map(|post| &post.event).collect();
        let events = self.events(record, &references)?;
        posts
            .iter()
            .zip(events)
            .map(|(post, event)| Ok((post, field(&event.body, "text")?.to_owned())))
            .collect()
    }
}

impl Binding {
    /// Use the board as the member `pid`, or as the coordinator without one.
    pub fn board(
        &self,
        pid: Option<&str>,
        tool: &str,
        input: &Value,
        ctx: &ToolDispatchContext,
    ) -> Result<String, String> {
        if self.mode != Mode::Swarm {
            return Err("A swarm is required".into());
        }
        if tool == "swarm_post_message" {
            return self.post(pid, field(input, "text")?, &Call::of(ctx)?);
        }
        let (page, receipt) = self.page(pid, input, tool == "swarm_wait")?;
        ctx.page.set(receipt);
        Ok(page)
    }

    /// The first unread page for a member that continues its session. It becomes
    /// part of the member's prompt and counts once that session is saved.
    pub fn unread_page(&self, pid: &str) -> Result<String, String> {
        let (page, receipt) = self.page(Some(pid), &json!({}), false)?;
        if let Some(receipt) = receipt {
            receipt.apply()?;
        }
        Ok(page)
    }

    fn post(&self, pid: Option<&str>, text: &str, call: &Call<'_>) -> Result<String, String> {
        self.update(|run| {
            let actor = run.participant(pid)?;
            let event = run.event(&actor, call, "post", json!({ "text": text }));
            let mut posts = run.post_index.iter();
            if let Some(post) = posts.find(|post| post.event.id == event.id) {
                return Ok(json!({"seq": post.seq}).to_string());
            }
            if text.len() > 4096 || run.post_index.len() >= 256 {
                return Err("Board capacity exceeded (256 posts, 4096 bytes each)".into());
            }
            let seq = run.board_head() + 1;
            let (calls, unmatched) = run.call_members(&actor, text, seq);
            let mut receipt = json!({ "seq": seq });
            if !unmatched.is_empty() {
                receipt["unmatched"] = json!(unmatched);
            }
            let event = run.record.append(event);
            run.post_index.push(Post {
                seq,
                actor,
                calls,
                event,
            });
            run.check_room()?;
            Ok(receipt.to_string())
        })
    }

    fn page(
        &self,
        pid: Option<&str>,
        input: &Value,
        waits: bool,
    ) -> Result<(String, Option<Receipt>), String> {
        let selected = self.update(|run| {
            let actor = run.participant(pid)?;
            let read = run.read_position(&actor);
            let mut since = input["since"].as_u64().unwrap_or(read);
            if waits {
                if since > read {
                    return Err(format!(
                        "Cannot wait beyond the last page read. You have read up to #{read}."
                    ));
                }
                since = read;
                let any_post = input["mentions_only"].as_bool() == Some(false);
                match run.members.get_mut(&actor) {
                    Some(member) => member.any_post = any_post,
                    None => run.coordinator.any_post = any_post,
                }
                if pending_post(&run.post_index, &actor, read, any_post).is_none() {
                    return Ok(Err(json!({"parked": true, "since": read}).to_string()));
                }
            }
            let head = run.board_head();
            if since > head {
                return Err("Cursor exceeds board head".into());
            }
            let limit = input["limit"].as_u64().unwrap_or(20).clamp(1, 50);
            let posts = run.post_index.iter().filter(|post| post.seq > since);
            let posts: Vec<_> = posts
                .take(usize::try_from(limit).unwrap_or(50))
                .cloned()
                .collect();
            Ok(Ok((run.record.clone(), posts, since, read, head)))
        })?;
        let (record, posts, since, read, head) = match selected {
            Ok(selected) => selected,
            Err(parked) => return Ok((parked, None)),
        };
        let texts = self.store.texts(&record, &posts)?;
        let (page, next) = fit(&texts, since, head)?;
        // Looking back at earlier posts leaves the position alone.
        let receipt = (since == read && next > read).then(|| Receipt {
            binding: self.clone(),
            pid: pid.map(str::to_owned),
            from: since,
            next,
        });
        Ok((page, receipt))
    }
}

/// The posts that fit into one result, all complete, and the last one's number.
fn fit(posts: &[(&Post, String)], since: u64, head: u64) -> Result<(String, u64), String> {
    let render = |messages: &[Value], next: u64| {
        json!({
            "messages": messages, "next": next,
            "has_more": next < head, "remaining": head - next
        })
        .to_string()
    };
    let mut size = render(&[], since).len();
    let mut messages = Vec::new();
    let mut next = since;
    for (post, text) in posts {
        // Another agent wrote this text. It must not look like the harness.
        let text = neutralize_untrusted_markup(text);
        let message = json!({"seq": post.seq, "actor": post.actor, "text": text});
        // With the comma between two posts.
        size += message.to_string().len() + 1;
        if size > PAGE_BYTES {
            break;
        }
        messages.push(message);
        next = post.seq;
    }
    if let (true, Some((post, _))) = (messages.is_empty(), posts.first()) {
        return Err(format!(
            "Post #{0} is too large for one page. The user can see it with /swarm board {since} 1. Read on behind it with since={0}.",
            post.seq
        ));
    }
    Ok((render(&messages, next), next))
}

/// The latest post behind `read` that `name` waits for.
pub(super) fn pending_post(posts: &[Post], name: &str, read: u64, any_post: bool) -> Option<u64> {
    posts
        .iter()
        .rev()
        .take_while(|post| post.seq > read)
        .find(|post| {
            post.actor != name
                && (any_post || post.calls.iter().any(|call| call == name || call == "all"))
        })
        .map(|post| post.seq)
}

/// The names that `text` calls with `@`, outside of code.
fn mentions(text: &str) -> Vec<&str> {
    // Match whole delimiter runs so a single backtick inside a fence
    // cannot expose the code that follows it as a real mention.
    let mut fence = None;
    let mut targets = Vec::new();
    for line in text.lines() {
        let mut rest = line;
        while !rest.is_empty() {
            let end = rest.find(['`', '~']).unwrap_or(rest.len());
            let (plain, tail) = rest.split_at(end);
            if fence.is_none() {
                targets.extend(called_names(plain));
            }
            let Some(marker) = tail.chars().next() else {
                break;
            };
            rest = tail.trim_start_matches(marker);
            let run = &tail[..tail.len() - rest.len()];
            if fence == Some(run) {
                fence = None;
            } else if fence.is_none() && run.len() >= 3 {
                fence = Some(run);
            } else if fence.is_none() && marker == '`' {
                // A backtick that nothing closes on its line is text.
                rest = after_code(rest, run.len()).unwrap_or(rest);
            }
        }
    }
    targets
}

/// What follows the inline code that starts `text` and ends with `len` backticks.
fn after_code(text: &str, len: usize) -> Option<&str> {
    let mut rest = text;
    loop {
        let tail = &rest[rest.find('`')?..];
        rest = tail.trim_start_matches('`');
        if tail.len() - rest.len() == len {
            return Some(rest);
        }
    }
}

fn called_names(text: &str) -> impl Iterator<Item = &str> {
    text.match_indices('@').filter_map(|(at, _)| {
        // `a@b`, `x/@b` and `@scope/package` name something else.
        let joined = |ch: char| ch.is_ascii_alphanumeric() || "_-./@".contains(ch);
        let part = |ch: char| ch.is_ascii_alphanumeric() || "_-".contains(ch);
        let rest = &text[at + 1..];
        let end = rest.find(|ch| !part(ch)).unwrap_or(rest.len());
        let (name, after) = rest.split_at(end);
        let mut after = after.chars();
        let continues = match after.next() {
            Some('/' | '@') => true,
            Some('.') => after.next().is_some_and(part),
            _ => false,
        };
        (!name.is_empty() && !text[..at].ends_with(joined) && !continues).then_some(name)
    })
}
