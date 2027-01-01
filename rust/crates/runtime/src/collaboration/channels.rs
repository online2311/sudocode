//! Channels of the board. All of them share its numbers and the one read position
//! of each participant, so only [`Channels::sees`] decides who gets which post.
use super::reader::{Post, COORDINATOR};
use super::{exact, field, Binding, Mode, Run};
use crate::agent_mailbox::untrusted_json;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

/// Where a post goes without a channel. Everybody gets these posts.
pub(super) const MAIN: &str = "main";
/// Channels of a run, archived ones included, because their names stay in use.
const CHANNELS: usize = 64;
const TOPIC_BYTES: usize = 160;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Channel {
    topic: String,
    creator: String,
    /// The members that may see it, beside its creator and the coordinator.
    /// Without this, everybody may.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    members: Option<BTreeSet<String>>,
    /// The latest post at the time of each subscription. Only later ones reach the
    /// subscriber by themselves.
    #[serde(default)]
    subscribers: BTreeMap<String, u64>,
    /// Closed subscription intervals `(from, until]` so unread posts and `@#channel`
    /// calls from before `unsubscribe` still reach the former subscriber.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    ended: BTreeMap<String, Vec<(u64, u64)>>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    archived: bool,
}

impl Channel {
    fn admits(&self, actor: &str) -> bool {
        let listed = |members: &BTreeSet<String>| members.contains(actor);
        actor == COORDINATOR || actor == self.creator || self.members.as_ref().is_none_or(listed)
    }
}

/// Which posts reach a participant, beside those that call it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Hears<'a> {
    Calls,
    All,
    /// All posts in this channel.
    In(&'a str),
}

impl<'a> Hears<'a> {
    pub(super) fn any(channel: Option<&'a String>) -> Self {
        channel.map_or(Self::All, |name| Self::In(name))
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub(super) struct Channels(BTreeMap<String, Channel>);

impl Channels {
    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(super) fn is_restricted(&self, name: &str) -> bool {
        name != MAIN && self.0.get(name).is_none_or(|c| c.members.is_some())
    }

    /// Whether `actor` may see the posts in this channel, if it asks for them.
    pub(super) fn may_read(&self, actor: &str, name: &str) -> bool {
        name == MAIN || self.0.get(name).is_some_and(|c| c.admits(actor))
    }

    pub(super) fn is_current_subscriber(&self, actor: &str, name: &str) -> bool {
        self.0
            .get(name)
            .is_some_and(|c| !c.archived && c.subscribers.contains_key(actor))
    }

    fn is_subscribed(&self, actor: &str, name: &str, seq: u64) -> bool {
        let Some(channel) = self.0.get(name) else {
            return false;
        };
        channel
            .subscribers
            .get(actor)
            .is_some_and(|from| seq > *from)
            || channel.ended.get(actor).is_some_and(|ranges| {
                ranges
                    .iter()
                    .any(|&(from, until)| seq > from && seq <= until)
            })
    }

    /// Whether `post` calls `actor`, which did not write it.
    pub(super) fn calls(&self, post: &Post, actor: &str) -> bool {
        let called = |call: &String| match call.strip_prefix('#') {
            Some(name) => self.is_subscribed(actor, name, post.seq),
            None => call == actor || call == "all",
        };
        post.actor != actor && post.calls.iter().any(called)
    }

    /// Whether `actor` gets `post` without asking for it.
    pub(super) fn sees(&self, actor: &str, post: &Post) -> bool {
        let name = post.channel();
        name == MAIN
            || (self.may_read(actor, name)
                && (self.is_subscribed(actor, name, post.seq) || self.calls(post, actor)))
    }

    /// Whether `post` is one that `actor` waits for.
    pub(super) fn reaches(&self, post: &Post, actor: &str, hears: Hears<'_>) -> bool {
        let waited_for = match hears {
            Hears::Calls => false,
            Hears::All => true,
            Hears::In(name) => post.channel() == name,
        };
        self.sees(actor, post) && (self.calls(post, actor) || (waited_for && post.actor != actor))
    }

    /// Check that `actor` may use the channel `name`.
    pub(super) fn check(&self, actor: &str, name: &str) -> Result<(), String> {
        if self.may_read(actor, name) {
            return Ok(());
        }
        Err(if self.0.contains_key(name) {
            format!("Not allowed: #{name} is a restricted channel. Ask the coordinator if you need something from it.")
        } else {
            format!("Unknown channel #{name}. Look for it with swarm_channel(action=list).")
        })
    }

    /// Check that `actor` can post in the channel `name`.
    pub(super) fn check_post(&self, actor: &str, name: &str) -> Result<(), String> {
        self.check(actor, name)?;
        if self.0.get(name).is_some_and(|c| c.archived) {
            return Err(format!(
                "#{name} is archived and takes no more posts. Nothing was saved."
            ));
        }
        Ok(())
    }

    /// Check that new posts in the channel `name` reach `actor`.
    pub(super) fn check_wait(&self, actor: &str, name: &str) -> Result<(), String> {
        self.check(actor, name)?;
        let Some(channel) = self.0.get(name) else {
            return Ok(());
        };
        if channel.archived {
            return Err(format!("#{name} is archived, so nothing new comes there"));
        }
        if !channel.subscribers.contains_key(actor) {
            return Err(format!(
                "You get no posts from #{name}. Subscribe to it first with swarm_channel(action=subscribe)."
            ));
        }
        Ok(())
    }

    /// The channels that send their new posts to `actor`.
    fn of(&self, actor: &str) -> Vec<String> {
        let subscribed = |c: &Channel| !c.archived && c.subscribers.contains_key(actor);
        let channels = self.0.iter().filter(|(_, c)| subscribed(c));
        channels.map(|(name, _)| format!("#{name}")).collect()
    }
}

/// Channel membership and subscription granted when adding a Swarm member.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct ChannelGrant {
    pub(super) channel: String,
    #[serde(default)]
    pub(super) admitted: bool,
    #[serde(default)]
    pub(super) subscribed: bool,
}

impl Channels {
    /// Subscribe `actor` (and admit to restricted `members` if needed) at `from`.
    pub(super) fn subscribe_member(
        &mut self,
        actor: &str,
        name: &str,
        from: u64,
    ) -> Option<ChannelGrant> {
        let channel = self.0.get_mut(name)?;
        let admitted = channel
            .members
            .as_mut()
            .is_some_and(|members| members.insert(actor.to_owned()));
        let subscribed = !channel.subscribers.contains_key(actor);
        channel.subscribers.entry(actor.to_owned()).or_insert(from);
        (admitted || subscribed).then(|| ChannelGrant {
            channel: name.to_owned(),
            admitted,
            subscribed,
        })
    }

    /// Undo a [`ChannelGrant`] when a member fails to launch and is withdrawn.
    pub(super) fn revoke_grant(&mut self, actor: &str, grant: &ChannelGrant) {
        let Some(channel) = self.0.get_mut(&grant.channel) else {
            return;
        };
        if grant.admitted {
            if let Some(members) = &mut channel.members {
                members.remove(actor);
            }
        }
        if grant.subscribed {
            channel.subscribers.remove(actor);
            channel.ended.remove(actor);
        }
    }

    /// Non-archived channels with their current subscriber names.
    pub(super) fn active_channel_subscribers(&self) -> Vec<(&str, Vec<&str>)> {
        self.0
            .iter()
            .filter(|(_, c)| !c.archived)
            .map(|(name, c)| {
                let subs = c.subscribers.keys().map(String::as_str).collect();
                (name.as_str(), subs)
            })
            .collect()
    }

    /// Whether `name` could have read posts that `other` may not see.
    fn knows_more(&self, name: &str, other: &str, posts: &[Post]) -> bool {
        let private =
            |channel: &str| self.may_read(name, channel) && !self.may_read(other, channel);
        posts.iter().any(|post| private(post.channel()))
    }

    /// Inherit open subscribed channels and parent-created restricted channels for a helper,
    /// returning `(subscribed, restricted)` channel names added for rollback.
    pub(super) fn inherit_parent_channels(
        &mut self,
        parent: &str,
        helper: &str,
        head: u64,
    ) -> (Vec<String>, Vec<String>) {
        let mut subscribed = Vec::new();
        let mut restricted = Vec::new();
        for (name, channel) in &mut self.0 {
            if channel.archived {
                continue;
            }
            if let Some(members) = &mut channel.members {
                if channel.creator == parent {
                    if members.insert(helper.to_owned()) {
                        restricted.push(name.clone());
                    }
                    if channel
                        .subscribers
                        .insert(helper.to_owned(), head)
                        .is_none()
                    {
                        subscribed.push(name.clone());
                    }
                }
            } else if channel.subscribers.contains_key(parent)
                && channel
                    .subscribers
                    .insert(helper.to_owned(), head)
                    .is_none()
            {
                subscribed.push(name.clone());
            }
        }
        (subscribed, restricted)
    }

    pub(super) fn revoke_helper_grant(
        &mut self,
        helper: &str,
        subscribed: &[String],
        restricted: &[String],
    ) {
        for name in subscribed {
            if let Some(channel) = self.0.get_mut(name) {
                channel.subscribers.remove(helper);
            }
        }
        for name in restricted {
            if let Some(channel) = self.0.get_mut(name) {
                if let Some(members) = &mut channel.members {
                    members.remove(helper);
                }
            }
        }
    }
}

/// Why nobody is called who could not read the post.
pub(super) fn cannot_see(names: &str, channel: &str) -> String {
    format!("Nothing was saved, because {names} may not see #{channel}. Leave out the mention, or post what they may know in a channel that they can read.")
}

/// The channel that `input` names under `key`, as the run writes its name.
pub(super) fn named(input: &Value, key: &str) -> Result<Option<String>, String> {
    let name = match &input[key] {
        Value::Null => return Ok(None),
        name => name.as_str().ok_or_else(|| format!("Expected a {key}"))?,
    };
    let name = name.trim();
    let name = name.strip_prefix('#').unwrap_or(name);
    Ok((!name.is_empty()).then(|| name.to_ascii_lowercase()))
}

/// A digit at the start would look like the number of a post.
fn valid(name: &str) -> bool {
    let part = |c: u8| c.is_ascii_alphanumeric() || b"_-".contains(&c);
    (1..=64).contains(&name.len())
        && name.starts_with(|c: char| c.is_ascii_alphabetic())
        && name.bytes().all(part)
        && name != MAIN
}

impl Run {
    /// Check that everybody whom `@#call` reaches may see a post of `actor` in the
    /// channel `name`. Returns false if `call` names no channel that is in use.
    pub(super) fn check_channel_call(
        &self,
        actor: &str,
        call: &str,
        name: &str,
    ) -> Result<bool, String> {
        if call == MAIN {
            return Err(if name == MAIN {
                "Use @all to call everybody. @#main calls nobody. Nothing was saved.".into()
            } else {
                format!(
                    "Use @#{name} to call everybody here. @#main calls nobody. Nothing was saved."
                )
            });
        }
        let Some(channel) = self.channels.0.get(call).filter(|c| !c.archived) else {
            return Ok(false);
        };
        self.channels.check(actor, call)?;
        let blind = |other: &&String| *other != actor && !self.channels.may_read(other, name);
        let blind: Vec<_> = self.present(channel).filter(blind).cloned().collect();
        if !blind.is_empty() {
            return Err(cannot_see(&blind.join(", "), name));
        }
        Ok(true)
    }

    /// Whether the texts that `name` writes can tell `other` about posts that it may
    /// not see.
    pub(super) fn knows_more(&self, name: &str, other: &str) -> bool {
        self.channels.knows_more(name, other, &self.post_index)
    }

    /// The members that `input` lists, all of them in the run.
    fn listed(&self, input: &Value) -> Result<BTreeSet<String>, String> {
        let list = match &input["members"] {
            Value::Null => return Ok(BTreeSet::new()),
            list => list.as_array().ok_or("Expected a list of members")?,
        };
        list.iter()
            .map(|name| {
                let name = name.as_str().ok_or("Expected the names of members")?;
                let name = name.trim().trim_start_matches('@');
                let known = self.members.get(name).filter(|m| m.status != "killed");
                if known.is_none() && name != COORDINATOR {
                    return Err(format!("Unknown member {name:?}. Nothing was saved."));
                }
                Ok(name.to_owned())
            })
            .collect()
    }

    fn create_channel(&mut self, actor: &str, name: &str, input: &Value) -> Result<(), String> {
        if !valid(name) {
            return Err("Expected a channel name with up to 64 letters, digits, - or _ that starts with a letter and is not main".into());
        }
        let topic = exact::line(field(input, "topic")?);
        if topic.len() > TOPIC_BYTES {
            return Err(format!("Expected a topic of at most {TOPIC_BYTES} bytes"));
        }
        if matches!(&input["members"], Value::Array(list) if list.is_empty()) {
            return Err("Expected at least one member in `members`, or omit `members` for an open channel. Nothing was saved.".into());
        }
        let listed = self.listed(input)?;
        let members = (!listed.is_empty()).then(|| listed.clone());
        if let Some(known) = self.channels.0.get(name) {
            // The same call can come twice, and the coordinator can have admitted
            // more members since.
            let same = known.creator == actor
                && known.topic == topic
                && match (&known.members, &members) {
                    (Some(known), Some(new)) => known.is_superset(new),
                    (known, new) => known.is_none() && new.is_none(),
                };
            return same
                .then_some(())
                .ok_or_else(|| format!("The channel name {name:?} is taken. Nothing was saved."));
        }
        if self.channels.0.len() >= CHANNELS {
            return Err(format!("The run has {CHANNELS} channels already"));
        }
        let head = self.board_head();
        let subscribers = listed.into_iter().chain([actor.to_owned()]);
        let channel = Channel {
            topic,
            creator: actor.to_owned(),
            members,
            subscribers: subscribers.map(|name| (name, head)).collect(),
            ended: BTreeMap::new(),
            archived: false,
        };
        self.channels.0.insert(name.to_owned(), channel);
        self.check_room()
    }

    /// Subscribe `actor`, or the listed members, who then may see the channel.
    fn subscribe(&mut self, actor: &str, name: &str, input: &Value) -> Result<(), String> {
        let head = self.board_head();
        let mut listed = self.listed(input)?;
        let channel = self.channels.managed(actor, name, !listed.is_empty())?;
        if channel.archived {
            return Err(format!("#{name} is archived, so nothing new comes there. Read its posts with swarm_read_board(channel)."));
        }
        if let Some(members) = &mut channel.members {
            members.extend(listed.iter().cloned());
        }
        if listed.is_empty() {
            listed.insert(actor.to_owned());
        }
        for member in listed {
            // A repeated call must not skip what came since the first one.
            channel.subscribers.entry(member).or_insert(head);
        }
        self.check_room()
    }

    /// The channels that `actor` may see, or the one with this name.
    fn list_channels(&self, actor: &str, only: Option<&str>) -> Value {
        let visible = |name: &str| {
            only.is_none_or(|only| only == name) && self.channels.may_read(actor, name)
        };
        let channels = self.channels.0.iter().filter(|(name, _)| visible(name));
        let channels = channels.map(|(name, channel)| {
            let mut view = json!({
                "name": format!("#{name}"),
                "topic": untrusted_json(&channel.topic),
                "creator": channel.creator,
                "subscribers": self.present(channel).count(),
                "subscribed": channel.subscribers.contains_key(actor),
            });
            if let Some(members) = &channel.members {
                view["restricted_to"] = json!(members);
            }
            if channel.archived {
                view["archived"] = json!(true);
            }
            view
        });
        channels.collect()
    }

    /// The subscribers that are not retired.
    fn present<'a>(&'a self, channel: &'a Channel) -> impl Iterator<Item = &'a String> {
        channel.subscribers.keys().filter(|name| {
            let member = self.members.get(*name);
            member.map_or(*name == COORDINATOR, |m| m.status != "killed")
        })
    }

    /// The subscriptions of `name`, for its place in the status.
    pub(super) fn describe_subscriptions(&self, name: &str, status: &mut String) {
        let channels = self.channels.of(name);
        if !channels.is_empty() {
            let _ = write!(status, " · in {}", channels.join(", "));
        }
    }

    pub(super) fn describe_channels(&self, status: &mut String) {
        for (name, channel) in &self.channels.0 {
            let restricted = match &channel.members {
                Some(_) => " (restricted)",
                None => "",
            };
            let _ = write!(
                status,
                "\n#{name}{restricted} {} · by {} · {} subscribed",
                goal::code_span(&channel.topic),
                channel.creator,
                self.present(channel).count()
            );
            if channel.archived {
                status.push_str(" · archived");
            }
        }
        if !self.channels.0.is_empty() {
            status.push_str("\nRead a channel with /swarm board #name");
        }
    }
}

impl Channels {
    /// The channel `name` for a change by `actor`. Only its creator and the
    /// coordinator can `manage` it.
    fn managed(&mut self, actor: &str, name: &str, manage: bool) -> Result<&mut Channel, String> {
        self.check(actor, name)?;
        let channel = self
            .0
            .get_mut(name)
            .ok_or("Everybody gets the posts in #main, and nobody can change that")?;
        if manage && actor != COORDINATOR && actor != channel.creator {
            return Err(format!(
                "Not allowed: only {} and the coordinator manage #{name}",
                channel.creator
            ));
        }
        Ok(channel)
    }
}

impl Binding {
    /// Use the channels as the member `pid`, or as the coordinator without one.
    /// `input` has an `action` and its fields:
    ///
    /// - `create`: `name`, `topic`, optional `members`, to which it is then restricted
    /// - `list`
    /// - `subscribe`: `name`, and optional `members` from who manages the channel
    /// - `unsubscribe`, `archive`: `name`
    ///
    /// Each returns the channels that it is about. A repeated call changes nothing.
    pub(super) fn channel(&self, pid: Option<&str>, input: &Value) -> Result<String, String> {
        if self.mode != Mode::Swarm {
            return Err("A swarm is required".into());
        }
        let action = field(input, "action")?;
        self.update(|run| {
            let actor = run.participant(pid)?;
            if action == "list" {
                return Ok(json!({"channels": run.list_channels(&actor, None)}).to_string());
            }
            if let Some(member) = run.members.get_mut(&actor) {
                member.catchup_eligible = false;
            }
            let name = named(input, "name")?.ok_or("Expected the name of the channel")?;
            match action {
                "create" => run.create_channel(&actor, &name, input)?,
                "subscribe" => run.subscribe(&actor, &name, input)?,
                "unsubscribe" => {
                    let head = run.board_head();
                    let channel = run.channels.managed(&actor, &name, false)?;
                    if let Some(from) = channel.subscribers.remove(&actor) {
                        if head > from {
                            channel
                                .ended
                                .entry(actor.clone())
                                .or_default()
                                .push((from, head));
                        }
                    }
                }
                "archive" => run.channels.managed(&actor, &name, true)?.archived = true,
                _ => {
                    return Err(
                        "Expected action create, list, subscribe, unsubscribe or archive".into(),
                    )
                }
            }
            Ok(json!({"channels": run.list_channels(&actor, Some(&name))}).to_string())
        })
    }
}
