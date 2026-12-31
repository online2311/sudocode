//! Public brief posts created atomically when Swarm members are added (C09).
use super::channels::MAIN;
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
}
