//! The board as its participants read it, in pages that fit a tool result.
use super::attachments::{self, Attachment, Verifier};
use super::channels::{self, Channels, Hears, MAIN};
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

/// The number of the first post on the page in `result`, if it moved a reading
/// position forward and may become unread again on compaction.
pub(crate) fn first_post(result: &str) -> Option<u64> {
    let page = result.find('{').map(|start| &result[start..])?;
    let page = serde_json::Deserializer::from_str(page).into_iter::<Value>();
    let page = page.flatten().next()?;
    if page.get("next").is_none() || page["lookback"].as_bool().unwrap_or(false) {
        return None;
    }
    page["messages"][0]["seq"].as_u64()
}

/// Result of resolving `@mentions` in a post.
struct CalledIn<'a> {
    calls: Vec<String>,
    unmatched: Vec<&'a str>,
    ambiguous: Vec<AmbiguousMention<'a>>,
    broadcast_recipients: usize,
}

#[derive(Serialize)]
struct AmbiguousMention<'a> {
    mention: &'a str,
    candidates: Vec<String>,
}

/// Category of a board post for structured status reporting.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum PostKind {
    #[default]
    Progress,
    Done,
    Brief,
}

impl PostKind {
    #[allow(clippy::trivially_copy_pass_by_ref)]
    const fn is_progress(&self) -> bool {
        matches!(self, Self::Progress)
    }
}

/// A post as the snapshot keeps it. The text is in the record.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Post {
    pub(super) seq: u64,
    pub(super) actor: String,
    /// The members that the text calls, `all` and `coordinator`, and with `#` the
    /// channels whose subscribers it calls.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) calls: Vec<String>,
    /// Without one it is in the main channel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    channel: Option<String>,
    /// Attached workspace files with persisted size and SHA-256 digest.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) files: Vec<Attachment>,
    #[serde(default, skip_serializing_if = "PostKind::is_progress")]
    pub(super) kind: PostKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) created_at: Option<u64>,
    #[serde(flatten)]
    pub(super) event: EventRef,
}

impl Post {
    pub(super) fn new_brief(
        seq: u64,
        actor: String,
        channel: Option<String>,
        event: EventRef,
    ) -> Self {
        Self {
            seq,
            actor,
            calls: Vec::new(),
            channel,
            files: Vec::new(),
            kind: PostKind::Brief,
            created_at: Some(super::limits::now_ms()),
            event,
        }
    }

    pub(super) fn channel(&self) -> &str {
        self.channel.as_deref().unwrap_or(MAIN)
    }

    pub(super) fn channel_opt(&self) -> Option<&str> {
        self.channel.as_deref()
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
    /// The only channel that this wait is about.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    any_post_in: Option<String>,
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
        self.board_seq
            .max(self.post_index.last().map_or(0, |p| p.seq))
            .max(self.post_index.len() as u64)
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
        let hears = match self.coordinator.any_post_from {
            Some(from) if from == read => Hears::any(self.coordinator.any_post_in.as_ref()),
            _ => Hears::Calls,
        };
        let unread = self.post_index.iter().filter(move |post| post.seq > read);
        unread
            .filter(move |post| self.channels.reaches(post, COORDINATOR, hears))
            .map(|post| (post.seq, post.actor.as_str()))
    }

    pub(super) fn post_calls_coordinator(&self, seq: u64) -> bool {
        let mut posts = self.post_index.iter();
        posts.any(|post| post.seq == seq && self.channels.calls(post, COORDINATOR))
    }

    /// The posts that the coordinator gets and has not read, with their senders.
    pub(super) fn unread_posts(&self) -> impl Iterator<Item = (u64, &str)> {
        let read = self.read_position(COORDINATOR);
        let unread = self.post_index.iter().filter(move |post| post.seq > read);
        unread
            .filter(|post| self.channels.sees(COORDINATOR, post))
            .map(|post| (post.seq, post.actor.as_str()))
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

    /// Whom a post of `actor` with this text in `channel` calls, the names in it
    /// that call nobody, and any ambiguous case-insensitive mentions. An error if
    /// somebody is called who may not see it.
    fn called_in<'a>(
        &self,
        actor: &str,
        channel: &str,
        text: &'a str,
    ) -> Result<CalledIn<'a>, String> {
        let mut calls: Vec<String> = Vec::new();
        let mut unmatched = Vec::new();
        let mut ambiguous: Vec<AmbiguousMention<'a>> = Vec::new();
        let mut seen_ambiguous = Vec::new();
        let mut broadcast_recipients = std::collections::BTreeSet::new();
        for target in mentions(text) {
            if let Some(ch_name) = target.strip_prefix('#') {
                let lower = ch_name.to_ascii_lowercase();
                let call = format!("#{lower}");
                if calls.contains(&call) {
                    continue;
                }
                if self.check_channel_call(actor, &lower, channel)? {
                    self.collect_channel_broadcast(actor, &lower, &mut broadcast_recipients);
                    calls.push(call);
                } else if !unmatched.contains(&target) {
                    unmatched.push(target);
                }
                continue;
            }
            match self.resolve_mention(target) {
                super::groups::MentionMatch::Coordinator => {
                    if actor != COORDINATOR && !calls.iter().any(|c| c == COORDINATOR) {
                        calls.push(COORDINATOR.to_owned());
                    }
                }
                super::groups::MentionMatch::All => {
                    if channel != MAIN {
                        return Err(format!("@all is only for the main channel. Use @#{channel} to call everybody who gets the posts of this one. Nothing was saved."));
                    }
                    self.collect_all_broadcast(actor, &mut broadcast_recipients);
                    if !calls.iter().any(|c| c == "all") {
                        calls.push("all".to_owned());
                    }
                }
                super::groups::MentionMatch::Member { name, active, role } => {
                    if name == actor {
                        continue;
                    }
                    if !active {
                        if !unmatched.contains(&target) {
                            unmatched.push(target);
                        }
                        continue;
                    }
                    if role != "worker" {
                        // Existing non-retired reviewers/verifiers are valid known participants,
                        // so do not report them as unmatched, and never wake them on @mention.
                        continue;
                    }
                    if !self.channels.may_read(name, channel) {
                        return Err(channels::cannot_see(name, channel));
                    }
                    if !calls.iter().any(|c| c == name) {
                        calls.push(name.to_owned());
                    }
                }
                super::groups::MentionMatch::Group { members } => {
                    if members.is_empty() {
                        if !unmatched.contains(&target) {
                            unmatched.push(target);
                        }
                        continue;
                    }
                    for name in members {
                        if name == actor {
                            continue;
                        }
                        if !self.channels.may_read(name, channel) {
                            return Err(channels::cannot_see(name, channel));
                        }
                        if self.is_active_worker(name) {
                            broadcast_recipients.insert(name.to_owned());
                        }
                        if !calls.iter().any(|c| c == name) {
                            calls.push(name.to_owned());
                        }
                    }
                }
                super::groups::MentionMatch::Ambiguous(candidates) => {
                    if !seen_ambiguous.contains(&target) {
                        seen_ambiguous.push(target);
                        ambiguous.push(AmbiguousMention {
                            mention: target,
                            candidates: candidates.into_iter().map(str::to_owned).collect(),
                        });
                    }
                }
                super::groups::MentionMatch::Unmatched => {
                    if !unmatched.contains(&target) {
                        unmatched.push(target);
                    }
                }
            }
        }
        Ok(CalledIn {
            calls,
            unmatched,
            ambiguous,
            broadcast_recipients: broadcast_recipients.len(),
        })
    }

    fn is_active_worker(&self, name: &str) -> bool {
        self.members
            .get(name)
            .is_some_and(|m| m.role == "worker" && m.status != "killed")
    }

    fn collect_all_broadcast(
        &self,
        actor: &str,
        recipients: &mut std::collections::BTreeSet<String>,
    ) {
        for (name, m) in &self.members {
            if name != actor && m.role == "worker" && m.status != "killed" {
                recipients.insert(name.clone());
            }
        }
    }

    fn collect_channel_broadcast(
        &self,
        actor: &str,
        channel: &str,
        recipients: &mut std::collections::BTreeSet<String>,
    ) {
        for (name, m) in &self.members {
            if name != actor
                && m.role == "worker"
                && m.status != "killed"
                && self.channels.is_current_subscriber(name, channel)
            {
                recipients.insert(name.clone());
            }
        }
    }

    /// Note `post` for each worker that waits for it.
    fn call_members(&mut self, post: &Post) {
        for (name, member) in &mut self.members {
            if member.role == "worker"
                && member.status != "killed"
                && self.channels.reaches(post, name, member.hears())
            {
                member.pending = Some(post.seq);
            }
        }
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
        let usage = "Usage: /swarm board [#channel] [since [limit: 1-50]]";
        let mut words = args.split_whitespace().skip(1).peekable();
        let channel = words.next_if(|word| word.starts_with('#'));
        let channel = channel.map(|name| name[1..].to_ascii_lowercase());
        if let Some(name) = &channel {
            self.channels.check(COORDINATOR, name)?;
        }
        let shown = |post: &&Post| channel.as_ref().is_none_or(|name| post.channel() == name);
        let mut bounds = words.map(|word| word.parse::<u64>().map_err(|_| usage));
        let since = bounds.next().transpose()?;
        let limit = bounds.next().transpose()?.unwrap_or(50);
        let head = self.board_head();
        if bounds.next().is_some()
            || !(1..=50).contains(&limit)
            || since.is_some_and(|since| since > head)
        {
            return Err(usage.into());
        }
        let limit = usize::try_from(limit).unwrap_or(50);
        let posts: Vec<_> = self.post_index.iter().filter(shown).collect();
        let first = match since {
            Some(since) => posts.partition_point(|post| post.seq <= since),
            None => posts.len().saturating_sub(50),
        };
        let page = &posts[first..posts.len().min(first + limit)];
        let next = match page.last() {
            Some(post) if first + page.len() < posts.len() => Some(post.seq),
            _ => None,
        };
        let name = channel.map_or_else(String::new, |name| format!("#{name} "));
        Ok(BoardView {
            record: self.record.clone(),
            posts: page.iter().map(|post| (*post).clone()).collect(),
            end: match next {
                Some(next) => format!("\n\nNext: /swarm board {name}{next} {limit}"),
                None => format!("\n\nBoard end #{head}"),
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
        let mut verifier = Verifier::new(self.collaboration_fs(), self.workspace());
        let mut page = String::new();
        for (post, text) in self.texts(&view.record, &view.posts)? {
            // A member wrote this text. It must not control the terminal, hide
            // anything or look like another post, so only the head of a post
            // starts at the margin. As a list item, its wrapped rows do not. A
            // tab is wider on the terminal than where its rows are measured.
            let text = text.replace("\r\n", "\n").replace('\t', "    ");
            let text = exact::reveal(&text);
            let (first, rest) = text.split_once('\n').unwrap_or((&text, ""));
            let _ = write!(page, "\n- #{} {} ", post.seq, post.actor);
            if let Some(channel) = &post.channel {
                let _ = write!(page, "in #{channel}: ");
            }
            page.push_str(first);
            if !rest.is_empty() {
                page.push('\n');
                // Two more spaces make it a block of the item in Markdown.
                for line in exact::code_block(rest).lines() {
                    let indent = if line.is_empty() { "" } else { "  " };
                    let _ = write!(page, "\n{indent}{line}");
                }
            }
            if let Some(created_at) = post.created_at {
                let ts = super::limits::format_utc_timestamp(created_at);
                let _ = write!(page, "\n  Time: {ts}");
            }
            for file in &post.files {
                let status = verifier.status(file);
                let path = exact::reveal(&file.path);
                let short = &file.sha256[..file.sha256.len().min(12)];
                let _ = write!(
                    page,
                    "\n  File: {path} ({} bytes, sha256:{short}, {})",
                    file.size,
                    status.as_str()
                );
            }
        }
        page.push_str(&view.end);
        Ok(page)
    }

    pub(super) fn texts<'a>(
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
        let reads = tool == "swarm_read_board"
            || (tool == "swarm_channel" && input["action"].as_str().map(str::trim) == Some("list"));
        if let Some(pid) = pid.filter(|_| !reads) {
            self.keep_report(pid)?;
        }
        if tool == "swarm_channel" {
            return self.channel(pid, input);
        }
        if tool == "swarm_post_message" {
            let channel = channels::named(input, "channel")?;
            let channel = channel.filter(|name| name != MAIN);
            let files = attachments::parse_files(input)?;
            return self.post(pid, field(input, "text")?, channel, &files, ctx);
        }
        let page = match input["seq"].as_u64() {
            Some(seq) if tool == "swarm_read_board" => self.referred(pid, seq)?,
            _ => self.page(pid, input, tool == "swarm_wait")?,
        };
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

    fn post_event_body(text: &str, channel: Option<&str>, files: &[Attachment]) -> Value {
        let mut body = json!({ "text": text });
        if let Some(channel) = channel {
            body["channel"] = json!(channel);
        }
        if !files.is_empty() {
            body["files"] = json!(files);
        }
        body
    }

    fn post(
        &self,
        pid: Option<&str>,
        text: &str,
        channel: Option<String>,
        raw_files: &[String],
        ctx: &ToolDispatchContext,
    ) -> Result<String, String> {
        let call = Call::of(ctx)?;
        self.check_record()?;
        let files = if raw_files.is_empty() {
            Vec::new()
        } else {
            if let Some(pid) = pid {
                self.actor(pid)?;
            }
            attachments::collect(
                self.store.collaboration_fs(),
                self.store.workspace(),
                pid.is_some(),
                self.saved_in().ok().as_deref(),
                raw_files,
            )?
        };
        let now = super::limits::now_ms();
        let cfg = super::limits::config_for(self.store.workspace());
        let mut calls_coordinator = false;
        let mut receipt = self.update(|run| {
            let actor = run.participant(pid)?;
            let body = Self::post_event_body(text, channel.as_deref(), &files);
            let event = run.event(&actor, &call, "post", body);
            let mut posts = run.post_index.iter();
            if let Some(post) = posts.find(|post| post.event.id == event.id) {
                let mut existing = json!({"seq": post.seq});
                if !post.files.is_empty() {
                    existing["files"] = json!(post.files);
                }
                return Ok(existing);
            }
            if text.len() > TEXT_BYTES {
                return Err(format!(
                    "A post has at most {TEXT_BYTES} bytes, and this text has {}. Nothing was saved.",
                    text.len()
                ));
            }
            if !files.is_empty() {
                check_post_page_fit(run, &actor, channel.as_deref(), text, &files)?;
            }
            let seq = run.board_head() + 1;
            let name = channel.as_deref().unwrap_or(MAIN);
            run.channels.check_post(&actor, name)?;
            let CalledIn {
                calls,
                unmatched,
                ambiguous,
                broadcast_recipients,
            } = run.called_in(&actor, name, text)?;
            let kind = if text.contains("[done]") {
                PostKind::Done
            } else {
                PostKind::Progress
            };
            run.rate_limits
                .check_and_record_post(&actor, broadcast_recipients, now, &cfg)?;
            if let Some(member) = run.members.get_mut(&actor) {
                member.catchup_eligible = false;
            }
            let mut receipt = json!({ "seq": seq });
            if !unmatched.is_empty() {
                receipt["unmatched"] = json!(unmatched);
            }
            if !ambiguous.is_empty() {
                receipt["ambiguous"] = json!(ambiguous);
            }
            if !files.is_empty() {
                receipt["files"] = json!(files);
            }
            let event = run.record.append(event);
            let post = Post {
                seq,
                actor,
                calls,
                channel,
                files,
                kind,
                created_at: Some(now),
                event,
            };
            run.call_members(&post);
            run.board_seq = seq;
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

    /// Seed `texts` onto the `#main` Swarm board in one atomic update for large-backlog tests.
    #[doc(hidden)]
    pub fn seed_board_posts(&self, texts: &[String]) -> Result<(), String> {
        if self.mode != Mode::Swarm {
            return Err("A swarm is required".into());
        }
        self.check_record()?;
        let now = super::limits::now_ms();
        let cfg = super::limits::config_for(self.store.workspace());
        self.update(|run| {
            let actor = run.participant(None)?;
            for (idx, text) in texts.iter().enumerate() {
                let seq = run.board_head() + 1;
                let call_id = format!("seed:{idx}:{seq}");
                let call = Call::of_runtime(&call_id);
                let body = Self::post_event_body(text, None, &[]);
                let event = run.event(&actor, &call, "post", body);
                let event = run.record.append(event);
                run.rate_limits
                    .check_and_record_post(&actor, 0, now, &cfg)?;
                run.board_seq = seq;
                run.post_index.push(Post {
                    seq,
                    actor: actor.clone(),
                    calls: Vec::new(),
                    channel: None,
                    files: Vec::new(),
                    kind: PostKind::Progress,
                    created_at: Some(now),
                    event,
                });
            }
            run.check_room()
        })
    }

    fn page(&self, pid: Option<&str>, input: &Value, waits: bool) -> Result<Page, String> {
        let channel = channels::named(input, "channel")?;
        let selected = self.update(|run| {
            let actor = run.participant(pid)?;
            let read = run.read_position(&actor);
            // The history of one channel begins with its first post.
            let start = channel.as_ref().filter(|_| !waits).map_or(read, |_| 0);
            let mut since = input["since"].as_u64().unwrap_or(start);
            if waits {
                if since > read {
                    return Err(format!(
                        "Cannot wait beyond the last page read. You have read up to #{read}."
                    ));
                }
                since = read;
                if let Some(name) = &channel {
                    run.channels.check_wait(&actor, name)?;
                }
                let any_post = match input["mentions_only"].as_bool() {
                    Some(calls_only) => !calls_only,
                    None => channel.is_some(),
                };
                let only = channel.clone().filter(|_| any_post);
                let mut hears = Hears::Calls;
                if any_post {
                    hears = Hears::any(only.as_ref());
                }
                if let Some(member) = run.members.get_mut(&actor) {
                    member.any_post_for = any_post.then_some(member.generation);
                    member.any_post_in.clone_from(&only);
                } else {
                    run.coordinator.any_post_from = any_post.then_some(read);
                    run.coordinator.any_post_in.clone_from(&only);
                    // Nobody may be at work who could wake the coordinator later, so
                    // it waits only once it has read what the others posted.
                    hears = Hears::All;
                }
                if pending_post(&run.post_index, &run.channels, &actor, read, hears).is_none() {
                    return Ok(Err(json!({"parked": true, "since": read}).to_string()));
                }
            } else if let Some(name) = &channel {
                run.channels.check(&actor, name)?;
            }
            if since > run.board_head() {
                return Err("Cursor exceeds board head".into());
            }
            let limit = input["limit"].as_u64().unwrap_or(20).clamp(1, 50);
            let one = channel.as_ref().filter(|_| !waits);
            let shown = |post: &&Post| match one {
                Some(name) => post.channel() == name,
                None => run.channels.sees(&actor, post),
            };
            let posts = run.post_index.iter().filter(|post| post.seq > since);
            let posts: Vec<_> = posts.filter(shown).collect();
            let total = posts.len();
            let posts = posts.into_iter().cloned();
            let posts: Vec<_> = posts.take(usize::try_from(limit).unwrap_or(50)).collect();
            // Only a page of everything new moves the position.
            let read = (one.is_none() && since == read).then_some(read);
            let board = (run.record.clone(), run.channels.clone());
            Ok(Ok((board, posts, since, read, total)))
        })?;
        let ((record, channels), posts, since, read, total) = match selected {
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
        let mut verifier = Verifier::new(self.store.collaboration_fs(), self.store.workspace());
        let (text, next) = fit(
            &channels,
            &texts,
            since,
            total,
            read.is_none(),
            &mut verifier,
        )?;
        // Looking back at earlier posts leaves the position alone.
        let receipt = read.filter(|read| next > *read).map(|_| Receipt {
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

impl Binding {
    /// Post `seq` for a participant that found its number somewhere, whether it got
    /// the post or not.
    fn referred(&self, pid: Option<&str>, seq: u64) -> Result<Page, String> {
        let found = self.update(|run| {
            let actor = run.participant(pid)?;
            let mut posts = run.post_index.iter();
            let post = posts.find(|post| post.seq == seq);
            let post = post.ok_or_else(|| format!("Unknown post #{seq}"))?;
            let allowed = run.channels.may_read(&actor, post.channel());
            Ok(allowed.then(|| (run.record.clone(), run.channels.clone(), [post.clone()])))
        })?;
        let Some((record, channels, post)) = found else {
            let note = "This post is in a restricted channel that you may not see. If you need something from it, ask the coordinator.";
            return Ok(Page {
                text: json!({"seq": seq, "restricted": true, "note": note}).to_string(),
                posts: false,
                receipt: None,
            });
        };
        let texts = self.store.texts(&record, &post)?;
        let mut verifier = Verifier::new(self.store.collaboration_fs(), self.store.workspace());
        let messages: Vec<_> = texts
            .iter()
            .map(|(post, text)| message(&channels, post, text, &mut verifier))
            .collect();
        Ok(Page {
            text: json!({"messages": messages}).to_string(),
            posts: true,
            receipt: None,
        })
    }
}

/// Whether a synthetic brief post fits within a single `PAGE_BYTES` board page.
pub(super) fn brief_fits_page(
    seq: u64,
    actor: &str,
    text: &str,
    channel: Option<&str>,
    restricted: bool,
) -> bool {
    let text = neutralize_untrusted_markup(text);
    let mut msg = json!({"seq": seq, "actor": actor, "text": text});
    if let Some(ch) = channel {
        msg["channel"] = json!(format!("#{ch}"));
        if restricted {
            msg["restricted"] = json!(true);
        }
    }
    msg.to_string().len() + 128 <= PAGE_BYTES
}

/// A post as a model gets it.
fn message(channels: &Channels, post: &Post, text: &str, verifier: &mut Verifier<'_>) -> Value {
    // Another agent wrote this text. It must not look like the harness.
    let text = neutralize_untrusted_markup(text);
    let mut message = json!({"seq": post.seq, "actor": post.actor, "text": text});
    if let Some(channel) = &post.channel {
        message["channel"] = json!(format!("#{channel}"));
        if channels.is_restricted(channel) {
            message["restricted"] = json!(true);
        }
    }
    if !post.files.is_empty() {
        message["files"] = json!(verifier.json_list(&post.files));
    }
    message
}

/// Those of `total` posts that fit into one result, all complete, and the last one's
/// number.
fn fit(
    channels: &Channels,
    posts: &[(&Post, String)],
    since: u64,
    total: usize,
    lookback: bool,
    verifier: &mut Verifier<'_>,
) -> Result<(String, u64), String> {
    let render = |messages: &[Value], next: u64| {
        let remaining = total - messages.len();
        let mut page = json!({
            "messages": messages, "next": next,
            "has_more": remaining > 0, "remaining": remaining
        });
        if lookback {
            page["lookback"] = json!(true);
        }
        page.to_string()
    };
    let mut size = render(&[], since).len();
    let mut messages = Vec::new();
    let mut next = since;
    for (post, text) in posts {
        let message = message(channels, post, text, verifier);
        // With the comma between two posts.
        size += message.to_string().len() + 1;
        if size > PAGE_BYTES {
            break;
        }
        messages.push(message);
        next = post.seq;
    }
    if let (true, Some((post, _))) = (messages.is_empty(), posts.first()) {
        let chan = post
            .channel
            .as_deref()
            .map_or_else(String::new, |name| format!("#{name} "));
        return Err(format!(
            "Post #{0} is too large for one page. The user can see it with /swarm board {chan}{1} 1. Read on behind it with since={0}.",
            post.seq,
            post.seq - 1
        ));
    }
    Ok((render(&messages, next), next))
}

/// The latest post behind `read` that `name` waits for.
pub(super) fn pending_post(
    posts: &[Post],
    channels: &Channels,
    name: &str,
    read: u64,
    hears: Hears<'_>,
) -> Option<u64> {
    posts
        .iter()
        .rev()
        .take_while(|post| post.seq > read)
        .find(|post| channels.reaches(post, name, hears))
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
        // `@#name` calls a channel. `@#7` looks like the number of a post.
        let channel = rest.strip_prefix('#');
        let channel =
            channel.is_some_and(|name| name.starts_with(|ch: char| ch.is_ascii_alphabetic()));
        let mark = usize::from(channel);
        let end = rest[mark..].find(|ch| !part(ch));
        let end = end.map_or(rest.len(), |end| end + mark);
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

fn check_post_page_fit(
    run: &Run,
    actor: &str,
    channel: Option<&str>,
    text: &str,
    files: &[Attachment],
) -> Result<(), String> {
    let mut worst = json!({
        "seq": run.board_head() + 1,
        "actor": actor,
        "text": neutralize_untrusted_markup(text),
        "files": attachments::worst_case_json(files),
    });
    if let Some(ch) = channel {
        worst["channel"] = json!(format!("#{ch}"));
        if run.channels.is_restricted(ch) {
            worst["restricted"] = json!(true);
        }
    }
    let page_bytes = worst.to_string().len() + 128;
    if page_bytes > PAGE_BYTES {
        return Err(format!(
            "Expected post with attached files to fit within {PAGE_BYTES} bytes (got {page_bytes}). Nothing was saved."
        ));
    }
    Ok(())
}
