//! Exhausted quota, and the model switches that failures of a model cause.
use crate::collaboration::shown_name;
use serde::{Deserialize, Serialize};
use std::fmt::{Display, Formatter};

/// Amounts that the provider reported, in its own terms. `None` is unknown, and
/// neither amount says anything about the other.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotaUsage {
    pub used: Option<String>,
    pub remaining: Option<String>,
}

impl QuotaUsage {
    /// Whether the provider reported at least one quota amount.
    #[must_use]
    pub const fn is_known(&self) -> bool {
        self.used.is_some() || self.remaining.is_some()
    }

    /// Numeric percentage parsed from `used` (for example, `"92.5%"` -> `92.5`).
    #[must_use]
    pub fn used_percent(&self) -> Option<f64> {
        let raw = self.used.as_deref()?.trim();
        let number = raw.strip_suffix('%').unwrap_or(raw).trim();
        number.parse::<f64>().ok().filter(|n| n.is_finite())
    }

    /// Whether reported usage has reached the 90% warning threshold.
    #[must_use]
    pub fn warns(&self) -> bool {
        self.used_percent().is_some_and(|pct| pct >= 90.0)
    }
}

impl Display for QuotaUsage {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let amount = |value: &Option<String>| value.clone().unwrap_or_else(|| "unknown".into());
        write!(
            f,
            "used {}, remaining {}",
            amount(&self.used),
            amount(&self.remaining)
        )
    }
}

/// A model whose quota is used up. Asking again fails until the user acts or
/// the quota renews.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExhaustedQuota {
    pub model: String,
    pub usage: QuotaUsage,
}

impl Display for ExhaustedQuota {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the quota of model {} is exhausted ({})",
            shown_name(&self.model),
            self.usage
        )
    }
}

/// One model on one account, which is what a quota belongs to. An account has
/// one endpoint, and two wire formats of it draw on the same quota.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelRoute {
    pub model: String,
    pub account: String,
}

impl ModelRoute {
    /// Canonical storage key per `(model, account)` route.
    #[must_use]
    pub fn quota_key(&self) -> String {
        format!("{} ({})", self.model, self.account)
    }

    /// The model, and the name of its account if `other` has the same model.
    #[must_use]
    pub fn label(&self, other: &Self) -> String {
        if self.model == other.model {
            format!("{} ({})", self.model, self.account)
        } else {
            self.model.clone()
        }
    }
}

/// Another configured model answers an agent from now on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelSwitch {
    pub from: String,
    pub to: String,
    pub reason: SwitchReason,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SwitchReason {
    QuotaExhausted {
        usage: QuotaUsage,
    },
    /// The earlier model kept failing for a temporary reason.
    Unavailable,
    /// The preferred model answers again.
    Recovered,
}

impl Display for ModelSwitch {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let (from, to) = (shown_name(&self.from), shown_name(&self.to));
        write!(f, "model {from} → {to}: ")?;
        match &self.reason {
            SwitchReason::QuotaExhausted { usage } => write!(f, "quota exhausted ({usage})"),
            SwitchReason::Unavailable => f.write_str("temporarily unavailable"),
            SwitchReason::Recovered => f.write_str("available again"),
        }
    }
}
