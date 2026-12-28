//! Tell an exhausted quota apart from ordinary rate limiting.
//!
//! Only fields that a provider documents, or that its official client reads,
//! count. The text of a message never does. One table serves every wire format,
//! because a gateway can pass the error of another provider on.
use crate::error::ApiError;
use reqwest::{header::HeaderMap, StatusCode};
use runtime::QuotaUsage;
use serde_json::Value;

/// Values of `error.type` or `error.code`. Both fields are read for all of them,
/// because new-api puts the code of an `OpenAI` upstream into `error.type` when
/// it answers in the Anthropic format. Anthropic: `billing_error`. Codex with a
/// `ChatGPT` plan: `usage_limit_reached`. new-api itself: the last two, but only
/// in the `OpenAI` format. In the Anthropic format it reports them as
/// `new_api_error`, like any other failure, so they cannot be recognised there.
const CODES: [&str; 11] = [
    "billing_error",
    "usage_limit_reached",
    "insufficient_quota",
    "credit_balance_exhausted",
    "api_key_spend_limit_exceeded",
    "project_spend_limit_exceeded",
    "organization_spend_limit_exceeded",
    "organization_usage_limit_exceeded",
    "billing_not_active",
    "insufficient_user_quota",
    "pre_consume_token_quota_failed",
];

/// Anthropic reports a reached spend cap as `rate_limit_error` with this code
/// in `error.details.error_code`.
const DETAIL_CODES: [&str; 1] = ["enforced_spend_limit_reached"];

/// Whether `response`, the object that holds `error`, reports used up quota.
pub(crate) fn is_reported(response: &Value) -> bool {
    let error = &response["error"];
    let one_of = |value: &Value, known: &[&str]| value.as_str().is_some_and(|v| known.contains(&v));
    one_of(&error["type"], &CODES)
        || one_of(&error["code"], &CODES)
        || one_of(&error["details"]["error_code"], &DETAIL_CODES)
}

fn payment_required(error: &ApiError) -> bool {
    matches!(error, ApiError::Api { status, .. } if *status == StatusCode::PAYMENT_REQUIRED)
}

/// Mark `error` as an exhausted quota if its status or its body says so.
pub(crate) fn classify(error: ApiError, response: &Value) -> ApiError {
    if !payment_required(&error) && !is_reported(response) {
        return error;
    }
    ApiError::QuotaExhausted {
        usage: QuotaUsage::default(),
        source: Box::new(error),
    }
}

/// Whether the endpoint is Alibaba `DashScope`, by its host or by the name that
/// `sudocode.json` gives the provider. `account` is `ResolvedProvider::account`.
pub(crate) fn is_dashscope(account: &str, base_url: &str) -> bool {
    let host = reqwest::Url::parse(base_url).ok();
    let host = host.as_ref().and_then(reqwest::Url::host_str);
    let name = account.split_once('/').map(|(_, name)| name);
    host.is_some_and(|host| host.ends_with(".aliyuncs.com"))
        || name.is_some_and(|name| name.eq_ignore_ascii_case("dashscope"))
}

/// `DashScope` answers with `insufficient_quota` when the tokens per second or
/// minute are over the limit, and also when a free quota is used up. No field
/// tells the two apart, so both stay ordinary rate limiting. An error inside a
/// stream has no status of its own, so it gets the one that this limit has.
pub(crate) fn for_endpoint(error: ApiError, dashscope: bool) -> ApiError {
    let mut error = match error {
        ApiError::QuotaExhausted { source, .. } if dashscope && !payment_required(&source) => {
            *source
        }
        other => return other,
    };
    if let ApiError::Api {
        status, retryable, ..
    } = &mut error
    {
        *status = StatusCode::TOO_MANY_REQUESTS;
        *retryable = true;
    }
    error
}

/// Add the amounts that the headers of the response gave.
pub(crate) fn with_usage(error: ApiError, usage: QuotaUsage) -> ApiError {
    match error {
        ApiError::QuotaExhausted { source, .. } => ApiError::QuotaExhausted { usage, source },
        other => other,
    }
}

/// The amounts of a Codex plan. The other providers only report the state of
/// their short-term rate limits, which says nothing about the quota.
pub(crate) fn usage(headers: &HeaderMap) -> QuotaUsage {
    let read = |name: &str| {
        let value = headers.get(name)?.to_str().ok()?.trim();
        let number = value.parse::<f64>().ok().filter(|n| n.is_finite())?;
        Some((number, value.to_owned()))
    };
    // A plan has a short and a long window. The fuller one is in the way.
    let windows = [
        "x-codex-primary-used-percent",
        "x-codex-secondary-used-percent",
    ];
    let used = windows.into_iter().filter_map(read);
    QuotaUsage {
        used: used
            .max_by(|(a, _), (b, _)| a.total_cmp(b))
            .map(|(_, share)| format!("{share}%")),
        remaining: read("x-codex-credits-balance").map(|(_, credits)| format!("{credits} credits")),
    }
}
