//! Channel-level stall detection (C16 + C27 channel branch).
use super::super::reader::{Post, COORDINATOR};
use super::super::requests::Room;
use super::super::{Member, Mode, Run};
use super::{one_line, Reason};
use serde_json::{json, Value};

impl Run {
    /// Post `seq`'s channel if it is a non-main side channel.
    pub(in crate::collaboration) fn post_channel(&self, seq: u64) -> Option<&str> {
        self.post_index
            .iter()
            .find(|post| post.seq == seq)
            .and_then(Post::channel_opt)
    }

    /// Detect a stalled non-archived channel and pinpoint the responsible member
    /// or coordinator, even while another channel is actively working.
    pub(super) fn channel_stall(&self) -> Option<(String, Reason)> {
        if self.mode != Mode::Swarm || self.channels.is_empty() {
            return None;
        }
        let room = Room::of(self);
        for (chan_name, subs) in self.channels.active_channel_subscribers() {
            // If any subscriber in this channel is actively working, this channel is still moving.
            let sub_working = subs
                .iter()
                .any(|sub| self.members.get(*sub).is_some_and(Member::at_work));
            if sub_working {
                continue;
            }
            if let Some(reason) = self.channel_pending_stall(chan_name, &room) {
                return Some((chan_name.to_owned(), reason));
            }
            if let Some((seq, actor)) = self
                .coordinator_calls()
                .find(|(seq, _)| self.post_channel(*seq) == Some(chan_name))
            {
                let reason = format!(
                    "Channel #{chan_name} has unread call #{seq} from @{actor} for {COORDINATOR}."
                );
                let step = "read the board with swarm_read_board".to_owned();
                return Some((chan_name.to_owned(), (reason, Some(step))));
            }
            if let Some(reason) = self.channel_subscriber_stall(chan_name, &subs, &room) {
                return Some((chan_name.to_owned(), reason));
            }
        }
        None
    }

    /// Same as [`Self::channel_stall`], skipping channels whose subscribers currently
    /// have an active/unreported agent in flight.
    pub(super) fn channel_stall_unreported(
        &self,
        reporting: &dyn Fn(&str) -> bool,
    ) -> Option<(String, Reason)> {
        let (chan_name, reason) = self.channel_stall()?;
        let subs_busy = self
            .channels
            .active_channel_subscribers()
            .into_iter()
            .find(|(name, _)| *name == chan_name)
            .is_some_and(|(_, subs)| {
                subs.iter().any(|sub| {
                    self.members
                        .get(*sub)
                        .is_some_and(|m| reporting(&m.agent_id))
                })
            });
        (!subs_busy).then_some((chan_name, reason))
    }

    /// Snapshot key for channel stalls so identical channel stalls emit once and
    /// clear once that channel makes progress.
    pub(super) fn channel_stall_state(&self) -> Value {
        let Some((chan, (reason, _))) = self.channel_stall() else {
            return Value::Null;
        };
        let last_seq = self
            .post_index
            .iter()
            .rev()
            .find(|post| post.channel() == chan)
            .map(|post| post.seq);
        json!([chan, last_seq, reason])
    }

    fn channel_pending_stall(&self, chan_name: &str, room: &Room<'_>) -> Option<Reason> {
        for (name, m) in &self.members {
            let Some(seq) = m.pending else {
                continue;
            };
            if self.post_channel(seq) != Some(chan_name)
                || m.role != "worker"
                || m.status == "killed"
            {
                continue;
            }
            if m.at_work() {
                continue;
            }
            // If ready to start on its own and not blocked, it is not stalled.
            if self.can_start(name, m).is_ok() {
                continue;
            }
            if let Some(why) = self.channel_member_blocker(name, m, room) {
                let (problem, step) = why;
                let reason =
                    format!("Channel #{chan_name} is stalled at #{seq}: {name} {problem}.");
                return Some((reason, step));
            }
        }
        None
    }

    fn channel_subscriber_stall(
        &self,
        chan_name: &str,
        subs: &[&str],
        room: &Room<'_>,
    ) -> Option<Reason> {
        let last = self
            .post_index
            .iter()
            .rev()
            .find(|post| post.channel() == chan_name);
        let (last_seq, last_actor) = last.map(|p| (p.seq, p.actor.as_str()))?;
        for &sub in subs {
            let Some(m) = self.members.get(sub) else {
                continue;
            };
            if m.status == "killed" || m.at_work() {
                continue;
            }
            if let Some((problem, step)) = self.channel_member_blocker(sub, m, room) {
                let reason = format!(
                    "Channel #{chan_name} is stalled (last post #{last_seq} by @{last_actor}): {sub} {problem}."
                );
                return Some((reason, step));
            }
        }
        None
    }

    /// Why `name` cannot progress on its channel work without coordinator/user action,
    /// returning `(problem_phrase, step)`. Returns `None` if it is merely waiting on
    /// another currently-working member.
    fn channel_member_blocker(
        &self,
        name: &str,
        m: &Member,
        room: &Room<'_>,
    ) -> Option<(String, Option<String>)> {
        let step = self
            .way_past(name, room)
            .or_else(|| Some(self.go_without(name, room)));
        let why = m
            .reason
            .as_ref()
            .map_or_else(String::new, |r| format!(" ({})", one_line(r)));
        if m.out_of_quota() {
            return Some(("is paused for quota".into(), step));
        }
        if m.holding() {
            return Some((format!("failed and holds its files{why}"), step));
        }
        if m.status == "environment_blocked" {
            return Some((format!("is environment_blocked{why}"), step));
        }
        if m.status == "failed" && m.unresolved() {
            return Some((format!("failed{why}"), step));
        }
        if m.status == "blocked" && m.unresolved() {
            let cause = self
                .blocked_by(name, m)
                .unwrap_or_else(|| "is blocked".into());
            return Some((format!("is {cause}"), step));
        }
        if let Some(obstacle) = self.obstacle(name) {
            if obstacle == name {
                if m.has_work() && !m.called() {
                    return Some((format!("cannot start{why}"), step));
                }
            } else {
                let obs = &self.members[obstacle];
                return Some((format!("is blocked by {obstacle} ({})", obs.status), step));
            }
        }
        None
    }
}
