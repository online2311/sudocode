//! Public brief posts created atomically when Swarm members are added (C09).
use super::channels::MAIN;
use super::groups::GroupShard;
use super::reader::{brief_fits_page, Post, PostKind, COORDINATOR, PAGE_BYTES};
use super::record::Call;
use super::{Mode, NewMember, Run};
use serde::{Deserialize, Serialize};
use serde_json::json;

/// Recorded public brief post for a Swarm member, keyed by member name so
/// retries after `withdraw` or `existing_assignment` never post a duplicate.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct BriefPost {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) channel: Option<String>,
    pub(super) brief: String,
    pub(super) seq: u64,
}

/// Normalize an optional channel argument (`None` / `"main"` / `""` -> `None`).
pub(super) fn normalize_channel(raw: Option<&str>) -> Option<String> {
    let name = raw?.trim();
    let name = name.strip_prefix('#').unwrap_or(name).trim();
    (!name.is_empty())
        .then(|| name.to_ascii_lowercase())
        .filter(|name| name != MAIN)
}

pub(super) type GroupBriefs = (Vec<String>, Vec<u64>);

impl Run {
    /// Append or reuse the public brief post for `spec` inside Swarm, validating
    /// channel permissions and `PAGE_BYTES` fit before mutating state.
    pub(super) fn ensure_brief_post(
        &mut self,
        spec: &NewMember,
        channel: Option<&str>,
    ) -> Result<u64, String> {
        if self.mode != Mode::Swarm {
            return Ok(self.board_head());
        }
        let target = channel.unwrap_or(MAIN);
        self.channels.check_post(COORDINATOR, target)?;
        if let Some(prev) = self.brief_posts.get(&spec.name) {
            if prev.channel.as_deref() == channel && prev.brief == spec.brief {
                return Ok(prev.seq);
            }
        }
        let seq = self.board_head() + 1;
        let text = format!("Brief for {} ({}): {}", spec.name, spec.role, spec.brief);
        let restricted = self.channels.is_restricted(target);
        if !brief_fits_page(seq, COORDINATOR, &text, channel, restricted) {
            return Err(format!(
                "Brief for {} exceeds the {PAGE_BYTES}-byte board page limit. Nothing was saved.",
                spec.name
            ));
        }
        let mut body = json!({
            "text": text,
            "brief_for": spec.name,
        });
        if let Some(ch) = channel {
            body["channel"] = json!(ch);
        }
        let call_id = format!("brief:{}:{seq}", spec.name);
        let call = Call::of_runtime(&call_id);
        let event = self.event(COORDINATOR, &call, "post", body);
        let event = self.record.append(event);
        let channel_opt = channel.map(str::to_owned);
        self.board_seq = seq;
        self.post_index.push(Post::new_brief(
            seq,
            COORDINATOR.to_owned(),
            channel_opt.clone(),
            event,
        ));
        self.brief_posts.insert(
            spec.name.clone(),
            BriefPost {
                channel: channel_opt,
                brief: spec.brief.clone(),
                seq,
            },
        );
        Ok(seq)
    }

    /// Retract a withdrawn member's unstarted brief post from the board index and registry.
    pub(super) fn retract_brief_post(&mut self, name: &str, brief_seq: Option<u64>) {
        let Some(seq) = brief_seq else {
            return;
        };
        if self.brief_posts.get(name).is_some_and(|p| p.seq == seq) {
            self.board_seq = self.board_head();
            self.brief_posts.remove(name);
            self.post_index
                .retain(|p| !(p.seq == seq && p.kind == PostKind::Brief));
        }
    }

    pub(super) fn retract_brief_post_by_key(&mut self, key: &str) {
        let Some(seq) = self.brief_posts.get(key).map(|p| p.seq) else {
            return;
        };
        self.retract_brief_post(key, Some(seq));
    }

    /// Append or reuse public brief post(s) for a numbered group without duplicates.
    pub(super) fn ensure_group_brief_posts(
        &mut self,
        base_name: &str,
        brief: &str,
        _group_channel: Option<&str>,
        homogeneous: bool,
        shards: &[GroupShard],
    ) -> Result<(Vec<String>, Vec<u64>), String> {
        for shard in shards {
            let target = shard.channel.as_deref().unwrap_or(MAIN);
            self.channels.check_post(COORDINATOR, target)?;
        }
        let shared_channel = shards.first().and_then(|s| s.channel.as_deref());
        let same_channel = shards
            .iter()
            .all(|s| s.channel.as_deref() == shared_channel);

        if same_channel {
            if let Some(shared) =
                self.try_shared_group_brief(base_name, brief, shared_channel, homogeneous, shards)?
            {
                return Ok(shared);
            }
        }

        // Per-shard brief fallback when shards target distinct channels or combined text exceeds PAGE_BYTES.
        let mut next_seq = self.board_head();
        for shard in shards {
            let ch = shard.channel.as_deref();
            if self
                .brief_posts
                .get(&shard.member.name)
                .is_some_and(|p| p.channel.as_deref() == ch && p.brief == shard.member.brief)
            {
                continue;
            }
            next_seq += 1;
            let text = format!(
                "Brief for {} ({}): {}",
                shard.member.name, shard.member.role, shard.member.brief
            );
            let restricted = self.channels.is_restricted(ch.unwrap_or(MAIN));
            if !brief_fits_page(next_seq, COORDINATOR, &text, ch, restricted) {
                return Err(format!(
                    "Brief for {} exceeds the {PAGE_BYTES}-byte board page limit. Nothing was saved.",
                    shard.member.name
                ));
            }
        }
        let mut seqs = Vec::with_capacity(shards.len());
        for shard in shards {
            let seq = self.ensure_brief_post(&shard.member, shard.channel.as_deref())?;
            seqs.push(seq);
        }
        Ok((Vec::new(), seqs))
    }

    fn try_shared_group_brief(
        &mut self,
        base_name: &str,
        brief: &str,
        shared_channel: Option<&str>,
        homogeneous: bool,
        shards: &[GroupShard],
    ) -> Result<Option<GroupBriefs>, String> {
        let text = group_brief_text(base_name, brief, homogeneous, shards);
        let key = format!("group:{base_name}");
        if let Some(prev) = self.brief_posts.get(&key) {
            if prev.channel.as_deref() == shared_channel && prev.brief == text {
                return Ok(Some((vec![key], vec![prev.seq; shards.len()])));
            }
        }
        let seq = self.board_head() + 1;
        let restricted = self.channels.is_restricted(shared_channel.unwrap_or(MAIN));
        if !brief_fits_page(seq, COORDINATOR, &text, shared_channel, restricted) {
            if homogeneous {
                return Err(format!(
                    "Brief for group {base_name} exceeds the {PAGE_BYTES}-byte board page limit. Nothing was saved."
                ));
            }
            return Ok(None);
        }
        let mut body = json!({
            "text": text,
            "brief_for": base_name,
        });
        if let Some(ch) = shared_channel {
            body["channel"] = json!(ch);
        }
        let call_id = format!("brief:group:{base_name}:{seq}");
        let call = Call::of_runtime(&call_id);
        let event = self.event(COORDINATOR, &call, "post", body);
        let event = self.record.append(event);
        let channel_opt = shared_channel.map(str::to_owned);
        self.board_seq = seq;
        self.post_index.push(Post::new_brief(
            seq,
            COORDINATOR.to_owned(),
            channel_opt.clone(),
            event,
        ));
        self.brief_posts.insert(
            key.clone(),
            BriefPost {
                channel: channel_opt,
                brief: text,
                seq,
            },
        );
        Ok(Some((vec![key], vec![seq; shards.len()])))
    }
}

fn group_brief_text(
    base_name: &str,
    brief: &str,
    homogeneous: bool,
    shards: &[GroupShard],
) -> String {
    if homogeneous {
        if shards.len() == 1 {
            format!("Brief for group {base_name} (1 worker: {base_name}-1): {brief}")
        } else {
            format!(
                "Brief for group {base_name} ({} workers: {base_name}-1..{base_name}-{}): {brief}",
                shards.len(),
                shards.len()
            )
        }
    } else {
        let summaries: Vec<_> = shards
            .iter()
            .map(|s| format!("{}: {}", s.member.name, s.member.brief))
            .collect();
        format!(
            "Brief for group {base_name} ({} workers): {}",
            shards.len(),
            summaries.join(" | ")
        )
    }
}
