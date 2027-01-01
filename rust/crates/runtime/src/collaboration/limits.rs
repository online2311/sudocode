//! Sliding-window rate limits (C37), post timestamps, and UTC formatting.
use crate::workspace_settings::WorkspaceSettings;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// Default sliding-window size in seconds (`real-model-report-4.md` §9 baseline).
pub const DEFAULT_WINDOW_SECS: u64 = 60;
/// Default per-member post limit per window (lower-bound reference: 6/60s).
pub const DEFAULT_MEMBER_POSTS_PER_WINDOW: usize = 30;
/// Default global run post limit per window (lower-bound reference: 16–21/10m).
pub const DEFAULT_RUN_POSTS_PER_WINDOW: usize = 60;
/// Default broadcast recipients reached per window (`@all`, `@#channel`, `@group`).
pub const DEFAULT_BROADCAST_RECIPIENTS_PER_WINDOW: usize = 48;
/// Default worker wakes launched per window.
pub const DEFAULT_WAKES_PER_WINDOW: usize = 30;
/// Maximum allowed sliding window size in seconds (24h, bounding timer delays).
pub const MAX_WINDOW_SECS: u64 = 86_400;

/// Configured collaboration sliding-window limits (`collaboration.rateLimits`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RateLimitConfig {
    pub window_secs: u64,
    pub member_posts_per_window: usize,
    pub run_posts_per_window: usize,
    pub broadcast_recipients_per_window: usize,
    pub wakes_per_window: usize,
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            window_secs: DEFAULT_WINDOW_SECS,
            member_posts_per_window: DEFAULT_MEMBER_POSTS_PER_WINDOW,
            run_posts_per_window: DEFAULT_RUN_POSTS_PER_WINDOW,
            broadcast_recipients_per_window: DEFAULT_BROADCAST_RECIPIENTS_PER_WINDOW,
            wakes_per_window: DEFAULT_WAKES_PER_WINDOW,
        }
    }
}

impl RateLimitConfig {
    pub(crate) fn window_ms(&self) -> u64 {
        self.window_secs
            .clamp(1, MAX_WINDOW_SECS)
            .saturating_mul(1000)
    }
}

static RATE_LIMITS: WorkspaceSettings<RateLimitConfig> = WorkspaceSettings::new();

/// Register `collaboration.rateLimits` from workspace settings for `root`.
pub fn init_rate_limits(root: &Path, config: RateLimitConfig) {
    RATE_LIMITS.install(root, config);
}

pub(crate) fn config_for(root: Option<&Path>) -> RateLimitConfig {
    RATE_LIMITS.get(root).unwrap_or_default()
}

#[allow(clippy::trivially_copy_pass_by_ref)]
pub(super) const fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Format Unix epoch milliseconds as `YYYY-MM-DD HH:MM:SS UTC`.
pub(crate) fn format_utc_timestamp(epoch_ms: u64) -> String {
    let secs = epoch_ms / 1000;
    let day_secs = secs % 86_400;
    let hour = day_secs / 3600;
    let minute = (day_secs % 3600) / 60;
    let second = day_secs % 60;
    let days = i64::try_from(secs / 86_400).unwrap_or(i64::MAX / 2);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = u64::try_from(z.rem_euclid(146_097)).unwrap_or(0);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = i64::try_from(yoe).unwrap_or(0) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = y + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02} {hour:02}:{minute:02}:{second:02} UTC")
}

/// Persisted sliding-window timestamps for the four tracked collaboration limits.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct RateLimits {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    member_posts: BTreeMap<String, Vec<u64>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    run_posts: Vec<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    broadcast_impacts: Vec<(u64, usize)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    wakes: Vec<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    wake_retry_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    wake_reason: Option<String>,
}

impl RateLimits {
    pub(super) fn is_empty(&self) -> bool {
        self.member_posts.is_empty()
            && self.run_posts.is_empty()
            && self.broadcast_impacts.is_empty()
            && self.wakes.is_empty()
            && self.wake_retry_at.is_none()
            && self.wake_reason.is_none()
    }

    pub(super) fn prune(&mut self, now: u64, cfg: &RateLimitConfig) {
        let cutoff = now.saturating_sub(cfg.window_ms());
        self.member_posts.retain(|_, times| {
            times.retain(|ts| *ts >= cutoff);
            !times.is_empty()
        });
        self.run_posts.retain(|ts| *ts >= cutoff);
        self.broadcast_impacts.retain(|(ts, _)| *ts >= cutoff);
        self.wakes.retain(|ts| *ts >= cutoff);
        if self.wakes.len() < cfg.wakes_per_window || self.wake_retry_at.is_some_and(|at| at <= now)
        {
            self.wake_retry_at = None;
            self.wake_reason = None;
        }
    }

    /// Enforce member post, run post, and broadcast impact windows for a board post.
    pub(super) fn check_and_record_post(
        &mut self,
        actor: &str,
        broadcast_recipients: usize,
        now: u64,
        cfg: &RateLimitConfig,
    ) -> Result<(), String> {
        self.prune(now, cfg);
        let member_count = self.member_posts.get(actor).map_or(0, Vec::len);
        if member_count >= cfg.member_posts_per_window {
            let oldest = self
                .member_posts
                .get(actor)
                .and_then(|times| times.first().copied())
                .unwrap_or(now);
            return Err(throttle_error(
                "member",
                member_count,
                cfg.member_posts_per_window,
                oldest.saturating_add(cfg.window_ms()),
                now,
                cfg,
            ));
        }
        if self.run_posts.len() >= cfg.run_posts_per_window {
            let oldest = self.run_posts.first().copied().unwrap_or(now);
            return Err(throttle_error(
                "run",
                self.run_posts.len(),
                cfg.run_posts_per_window,
                oldest.saturating_add(cfg.window_ms()),
                now,
                cfg,
            ));
        }
        if broadcast_recipients > 0 {
            let used: usize = self.broadcast_impacts.iter().map(|(_, n)| *n).sum();
            if used.saturating_add(broadcast_recipients) > cfg.broadcast_recipients_per_window {
                let retry_at = broadcast_retry_at(
                    &self.broadcast_impacts,
                    used,
                    broadcast_recipients,
                    cfg.broadcast_recipients_per_window,
                    now,
                    cfg.window_ms(),
                );
                return Err(throttle_error(
                    "broadcast",
                    used.saturating_add(broadcast_recipients),
                    cfg.broadcast_recipients_per_window,
                    retry_at,
                    now,
                    cfg,
                ));
            }
        }
        self.member_posts
            .entry(actor.to_owned())
            .or_default()
            .push(now);
        self.run_posts.push(now);
        if broadcast_recipients > 0 {
            self.broadcast_impacts.push((now, broadcast_recipients));
        }
        Ok(())
    }

    pub(super) fn can_wake(
        &mut self,
        now: u64,
        cfg: &RateLimitConfig,
    ) -> Result<(), (u64, String)> {
        self.prune(now, cfg);
        if self.wakes.len() < cfg.wakes_per_window {
            return Ok(());
        }
        let retry_at = self
            .wakes
            .first()
            .copied()
            .unwrap_or(now)
            .saturating_add(cfg.window_ms());
        let secs = retry_after_secs(now, retry_at);
        let reason = format!(
            "Wake rate limit reached ({}/{} in {}s). Queued until {} ({secs}s); existing requests can still be replied to, resolved, or killed.",
            self.wakes.len(),
            cfg.wakes_per_window,
            cfg.window_secs.max(1),
            format_utc_timestamp(retry_at)
        );
        self.wake_retry_at = Some(retry_at);
        self.wake_reason = Some(reason.clone());
        Err((retry_at, reason))
    }

    pub(super) fn record_wake(&mut self, now: u64, cfg: &RateLimitConfig) {
        self.prune(now, cfg);
        self.wakes.push(now);
        self.wake_retry_at = None;
        self.wake_reason = None;
    }

    pub(super) fn rollback_wake(&mut self, recorded_at: u64) {
        if let Some(pos) = self.wakes.iter().rposition(|ts| *ts == recorded_at) {
            self.wakes.remove(pos);
        }
    }

    pub(super) fn active_wake_count(&self, cutoff: u64) -> usize {
        self.wakes.iter().filter(|ts| **ts >= cutoff).count()
    }

    pub(super) fn wake_cooldown_hint(
        &self,
        now: u64,
        cfg: &RateLimitConfig,
    ) -> Option<(u64, String)> {
        let cutoff = now.saturating_sub(cfg.window_ms());
        let oldest = self.wakes.iter().copied().find(|ts| *ts >= cutoff)?;
        let active_wakes = self.active_wake_count(cutoff);
        if active_wakes < cfg.wakes_per_window {
            return None;
        }
        let retry_at = self
            .wake_retry_at
            .filter(|at| *at > now)
            .unwrap_or_else(|| oldest.saturating_add(cfg.window_ms()));
        if retry_at <= now {
            return None;
        }
        let secs = retry_after_secs(now, retry_at);
        let reason = self.wake_reason.clone().unwrap_or_else(|| {
            format!(
                "Wake rate limit reached ({active_wakes}/{} in {}s). Queued until {} ({secs}s); existing requests can still be replied to, resolved, or killed.",
                cfg.wakes_per_window,
                cfg.window_secs.clamp(1, MAX_WINDOW_SECS),
                format_utc_timestamp(retry_at)
            )
        });
        Some((retry_at, reason))
    }

    pub(super) fn active_wake_cooldown(
        &self,
        now: u64,
        cfg: &RateLimitConfig,
    ) -> Option<(u64, String)> {
        self.wake_cooldown_hint(now, cfg)
    }
}

fn broadcast_retry_at(
    impacts: &[(u64, usize)],
    used: usize,
    needed: usize,
    limit: usize,
    now: u64,
    window_ms: u64,
) -> u64 {
    if needed > limit {
        return impacts
            .first()
            .map_or(now, |(ts, _)| *ts)
            .saturating_add(window_ms);
    }
    let mut remaining = used;
    for (ts, count) in impacts {
        remaining = remaining.saturating_sub(*count);
        if remaining.saturating_add(needed) <= limit {
            return ts.saturating_add(window_ms);
        }
    }
    now.saturating_add(window_ms)
}

fn retry_after_secs(now: u64, retry_at: u64) -> u64 {
    retry_at.saturating_sub(now).div_ceil(1000).max(1)
}

fn throttle_error(
    scope: &str,
    count: usize,
    limit: usize,
    retry_at: u64,
    now: u64,
    cfg: &RateLimitConfig,
) -> String {
    let secs = retry_after_secs(now, retry_at);
    let label = match scope {
        "member" => "Member post",
        "run" => "Run post",
        "broadcast" => "Broadcast recipient",
        _ => "Collaboration",
    };
    let utc = format_utc_timestamp(retry_at);
    let reason = format!(
        "{label} rate limit reached ({count}/{limit} in {}s). Retry at {utc} ({secs}s). Pending handoff replies, confirmations/resolves, and stops remain available. Nothing was saved.",
        cfg.window_secs.max(1)
    );
    json!({
        "throttled": true,
        "scope": scope,
        "reason": reason,
        "retry_at": retry_at,
        "retry_at_utc": utc,
        "retry_after_secs": secs,
        "limit": limit,
        "window_secs": cfg.window_secs.max(1),
    })
    .to_string()
}
