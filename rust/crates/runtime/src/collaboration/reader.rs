//! The board as its participants read it, in pages that fit a tool result.
use super::record::{Call, EventRef, Record};
use super::requests::TEXT_BYTES;
use super::{exact, field, Binding, Mode, Phase, Run, TaskStore};
use crate::agent_mailbox::neutralize_untrusted_markup;
use crate::background_tasks::Event;
use crate::conversation::OFFLOAD_THRESHOLD_DEFAULT;
use crate::{ContentBlock, ToolDispatchContext};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fmt::Write as _;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

pub(super) const COORDINATOR: &str = "coordinator";
/// The largest page. A longer tool result reaches the model only as a preview,
/// and hooks can still add text to this one.
pub(super) const PAGE_BYTES: usize = OFFLOAD_THRESHOLD_DEFAULT / 5 * 4;

/// Tells the reader of a cut page how to go on.
pub(crate) const CUT_PAGE: &str = "[This result does not hold the complete board page, so its posts stay unread. Read again, with a smaller `limit` if text from hooks made the result too long.]";

/// Whether `block` is the result of a tool that returns board pages.
pub(crate) fn is_page(block: &ContentBlock) -> bool {
    matches!(block, ContentBlock::ToolResult { tool_name, .. }
        if matches!(tool_name.as_str(), "swarm_read_board" | "swarm_wait"))
}

/// The number of the first post on the page in `result`.
pub(crate) fn first_post(result: &str) -> Option<u64> {
    let page = result.find('{').map(|start| &result[start..])?;
    let page = serde_json::Deserializer::from_str(page).into_iter::<Value>();
    page.flatten().next()?["messages"][0]["seq"].as_u64()
}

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

impl Post {
    /// Whether it calls `name`, which did not write it.
    fn calls(&self, name: &str) -> bool {
        self.actor != name && self.calls.iter().any(|call| call == name || call == "all")
    }
}

/// How far the coordinator has read. A member has the same state, but it counts
/// only once the member's session is saved as well.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct Reader {
    read: u64,
    /// Where it was when it last waited, if that was for any new post and not only
    /// for a call. The wait is over once it has read on from there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    any_post_from: Option<u64>,
}

/// A page on its way to the reader.
#[derive(Debug, Clone)]
struct Receipt {
    page: String,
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
pub struct PageSlot(Arc<Mutex<Slot>>);

#[derive(Debug, Default)]
struct Slot {
    /// The result of the call is final. A tool that a cancelled turn left
    /// running can still return a page, which nobody gets.
    settled: bool,
    /// The page holds posts, also earlier ones that move no position.
    posts: bool,
    receipt: Option<Receipt>,
}

impl PageSlot {
    fn slot(&self) -> MutexGuard<'_, Slot> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn set(&self, posts: bool, receipt: Option<Receipt>) {
        let mut slot = self.slot();
        if !slot.settled {
            slot.posts = posts;
            slot.receipt = receipt;
        }
    }

    /// Whether the call returned posts, which the model then has to see.
    pub(crate) fn holds_posts(&self) -> bool {
        self.slot().posts
    }

    /// The call ends with `result`, whatever hooks made of it. Its page counts
    /// only if the result still holds all of it. Returns whether it was cut.
    pub(crate) fn settle(&self, result: &str) -> bool {
        let mut slot = self.slot();
        slot.settled = true;
        let cut = slot
            .receipt
            .take_if(|receipt| !result.contains(&receipt.page));
        cut.is_some()
    }

    /// The result is saved. The run can have ended since, which is no reason to
    /// fail the turn.
    pub(crate) fn confirm(&self) {
        let receipt = self.slot().receipt.take();
        if let Some(Err(error)) = receipt.map(|receipt| receipt.apply()) {
            tracing::warn!(%error, "the board page stays unread");
        }
    }
}

impl Run {
    pub(super) fn board_head(&self) -> u64 {
        self.post_index.len() as u64
    }

    pub(super) fn participant(&self, pid: Option<&str>) -> Result<String, String> {
        let Some(pid) = pid else {
            return Ok(COORDINATOR.into());
        };
        let mut members = self.members.iter();
        members
            .find(|(_, m)| m.agent_id == pid && m.status == "working")
            .map(|(name, _)| name.clone())
            .ok_or_else(|| "Inactive member".into())
    }

    pub(super) fn read_position(&self, actor: &str) -> u64 {
        self.members
            .get(actor)
            .map_or(self.coordinator.read, |m| m.staged_read.unwrap_or(m.read))
    }

    /// The posts that call the coordinator and that it has not read, with their
    /// senders. While it waits for any post, each one of a member calls it.
    pub(super) fn coordinator_calls(&self) -> impl Iterator<Item = (u64, &str)> {
        let read = self.read_position(COORDINATOR);
        let any_post = self.coordinator.any_post_from == Some(read);
        let unread = self.post_index.iter().filter(move |post| post.seq > read);
        unread
            .filter(move |post| post.calls(COORDINATOR) || (any_post && post.actor != COORDINATOR))
            .map(|post| (post.seq, post.actor.as_str()))
    }

    pub(super) fn post_calls_coordinator(&self, seq: u64) -> bool {
        let mut posts = self.post_index.iter();
        posts.any(|post| post.seq == seq && post.calls(COORDINATOR))
    }

    /// The posts that the coordinator has not read, with their senders.
    pub(super) fn unread_posts(&self) -> impl Iterator<Item = (u64, &str)> {
        let read = self.read_position(COORDINATOR);
        let unread = self.post_index.iter().filter(move |post| post.seq > read);
        unread.map(|post| (post.seq, post.actor.as_str()))
    }

    /// A run of an earlier version kept the texts of its board in the snapshot.
    /// Stop it openly instead of going on with an empty board.
    pub(crate) fn stop_unreadable(&mut self) {
        if self.old_posts.take().is_none() || self.mode != Mode::Swarm {
            return;
        }
        if self.phase == Phase::Running {
            self.phase = Phase::Stopped;
            self.stop_unreported = true;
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
        for (_, member) in workers.iter_mut().filter(|(_, m)| m.hears_all()) {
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

/// The posts that `/swarm board` shows, without their texts.
pub(super) struct BoardView {
    record: Record,
    posts: Vec<Post>,
    /// How the listing goes on.
    end: String,
}

impl Run {
    pub(super) fn view_board(&self, args: &str) -> Result<BoardView, String> {
        if self.mode != Mode::Swarm {
            return Err("Use /swarm board".into());
        }
        if let Some(reason) = &self.unreadable {
            return Err(reason.clone());
        }
        let posts = &self.post_index;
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
        let next = (since + limit).min(posts.len());
        Ok(BoardView {
            record: self.record.clone(),
            posts: posts[since..next].to_vec(),
            end: if next < posts.len() {
                format!("\n\nNext: /swarm board {next} {limit}")
            } else {
                format!("\n\nBoard end #{next}")
            },
        })
    }
}

impl TaskStore {
    /// The coordinator loses what it read from post `first` on, before it saw
    /// it. Returns whether this session has a board. A member has none, and the
    /// posts of a failed member turn become unread by themselves.
    pub(crate) fn unread_from(&self, first: u64) -> Result<bool, String> {
        self.update_run(|slot| {
            let run = slot.as_mut().filter(|run| run.mode == Mode::Swarm);
            Ok(run
                .map(|run| {
                    let reader = &mut run.coordinator;
                    reader.read = reader.read.min(first.saturating_sub(1));
                })
                .is_some())
        })
    }

    /// What `/swarm board` shows. It moves nobody's read position.
    pub(super) fn board_page(&self, view: &BoardView) -> Result<String, String> {
        let mut page = String::new();
        for (post, text) in self.texts(&view.record, &view.posts)? {
            // A member wrote this text. It must not control the terminal, hide
            // anything or look like another post, so only the head of a post
            // starts at the margin. As a list item, its wrapped rows do not. A
            // tab is wider on the terminal than where its rows are measured.
            let text = text.replace("\r\n", "\n").replace('\t', "    ");
            let text = exact::reveal(&text);
            let (first, rest) = text.split_once('\n').unwrap_or((&text, ""));
            let _ = write!(page, "\n- #{} {} {first}", post.seq, post.actor);
            if !rest.is_empty() {
                page.push('\n');
                // Two more spaces make it a block of the item in Markdown.
                for line in exact::code_block(rest).lines() {
                    let indent = if line.is_empty() { "" } else { "  " };
                    let _ = write!(page, "\n{indent}{line}");
                }
            }
        }
        page.push_str(&view.end);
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

/// What a board tool returns.
struct Page {
    text: String,
    posts: bool,
    receipt: Option<Receipt>,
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
        if let Some(pid) = pid.filter(|_| tool != "swarm_read_board") {
            self.keep_report(pid)?;
        }
        if tool == "swarm_post_message" {
            return self.post(pid, field(input, "text")?, ctx);
        }
        let page = self.page(pid, input, tool == "swarm_wait")?;
        ctx.page.set(page.posts, page.receipt);
        Ok(page.text)
    }

    /// The first unread page for a member that continues its session. It becomes
    /// part of the member's prompt and counts once that session is saved.
    pub fn unread_page(&self, pid: &str) -> Result<String, String> {
        let page = self.page(Some(pid), &json!({}), false)?;
        if let Some(receipt) = page.receipt {
            receipt.apply()?;
        }
        Ok(page.text)
    }

    /// Nobody can read past a damaged event, so nobody should write behind one. Damage to
    /// what this process has checked before shows only when somebody reads it.
    pub(super) fn check_record(&self) -> Result<(), String> {
        let run = self.store.collaboration()?;
        let Some(run) = run.filter(|run| run.id == self.id) else {
            return Ok(());
        };
        let posts = run.post_index.iter().map(|post| &post.event);
        let events = posts.chain(run.requests.events()).collect();
        self.store.check_events(&run.record, events)
    }

    fn post(
        &self,
        pid: Option<&str>,
        text: &str,
        ctx: &ToolDispatchContext,
    ) -> Result<String, String> {
        let call = Call::of(ctx)?;
        self.check_record()?;
        let mut calls_coordinator = false;
        let mut receipt = self.update(|run| {
            let actor = run.participant(pid)?;
            let event = run.event(&actor, &call, "post", json!({ "text": text }));
            let mut posts = run.post_index.iter();
            if let Some(post) = posts.find(|post| post.event.id == event.id) {
                return Ok(json!({"seq": post.seq}));
            }
            if text.len() > TEXT_BYTES {
                return Err(format!(
                    "A post has at most {TEXT_BYTES} bytes, and this text has {}. Nothing was saved.",
                    text.len()
                ));
            }
            let seq = run.board_head() + 1;
            let (calls, unmatched) = run.call_members(&actor, text, seq);
            let mut receipt = json!({ "seq": seq });
            if !unmatched.is_empty() {
                receipt["unmatched"] = json!(unmatched);
            }
            let event = run.record.append(event);
            let post = Post {
                seq,
                actor,
                calls,
                event,
            };
            run.post_index.push(post);
            calls_coordinator = run.coordinator_calls().any(|(call, _)| call == seq);
            run.check_room()?;
            Ok(receipt)
        })?;
        if let Some(seq) = receipt["seq"].as_u64().filter(|_| calls_coordinator) {
            let tasks = ctx.background_tasks.as_ref();
            if let Some(reason) = self.call_coordinator(Event::Post(seq), tasks) {
                receipt["wakes"] =
                    json!([{"name": COORDINATOR, "status": "queued", "reason": reason}]);
            }
        }
        Ok(receipt.to_string())
    }

    fn page(&self, pid: Option<&str>, input: &Value, waits: bool) -> Result<Page, String> {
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
                    Some(member) => member.any_post_for = any_post.then_some(member.generation),
                    None => run.coordinator.any_post_from = any_post.then_some(read),
                }
                // Nobody may be at work who could wake the coordinator later, so
                // it waits only once it has read what the others posted.
                let any_post = any_post || !run.members.contains_key(&actor);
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
            Err(text) => {
                return Ok(Page {
                    text,
                    posts: false,
                    receipt: None,
                })
            }
        };
        let texts = self.store.texts(&record, &posts)?;
        let (text, next) = fit(&texts, since, head)?;
        // Looking back at earlier posts leaves the position alone.
        let receipt = (since == read && next > read).then(|| Receipt {
            page: text.clone(),
            binding: self.clone(),
            pid: pid.map(str::to_owned),
            from: since,
            next,
        });
        Ok(Page {
            text,
            posts: next > since,
            receipt,
        })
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
        .find(|post| post.calls(name) || (any_post && post.actor != name))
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
