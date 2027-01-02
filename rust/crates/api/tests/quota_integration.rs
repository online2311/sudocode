//! Every wire format tells an exhausted quota apart from ordinary rate
//! limiting by documented fields, and only the latter is asked again.
use api::{
    ApiFormat, Credential, InputMessage, MessageRequest, ProviderClient, ProviderKind,
    ResolvedProvider,
};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

struct Case {
    name: &'static str,
    kind: ProviderKind,
    format: ApiFormat,
    /// Ordinary rate limiting, as this provider reports it.
    ordinary: Value,
    exhausted: String,
    used: Option<&'static str>,
    remaining: Option<&'static str>,
}

fn response(status: &str, headers: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\n{headers}content-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
}

const JSON: &str = "content-type: application/json\r\n";
const SSE: &str = "content-type: text/event-stream\r\n";
const LIMITED: &str = "429 Too Many Requests";

/// Answer once with `first`, then always with `then`.
async fn serve(first: String, then: String) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let requests = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&requests);
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut chunk = [0; 4096];
            loop {
                let text = String::from_utf8_lossy(&request).to_ascii_lowercase();
                let complete = text.split_once("\r\n\r\n").is_some_and(|(head, body)| {
                    let length = head.split("content-length: ").nth(1).unwrap();
                    body.len() >= length.lines().next().unwrap().parse::<usize>().unwrap()
                });
                if complete {
                    break;
                }
                let read = socket.read(&mut chunk).await.unwrap();
                request.extend_from_slice(&chunk[..read]);
            }
            let answer = match count.fetch_add(1, Ordering::SeqCst) {
                0 => &first,
                _ => &then,
            };
            socket.write_all(answer.as_bytes()).await.unwrap();
        }
    });
    (base_url, requests)
}

fn client(kind: ProviderKind, api_format: ApiFormat, name: &str, base_url: &str) -> ProviderClient {
    client_for("test-model", kind, api_format, name, base_url)
}

fn client_for(
    model: &str,
    kind: ProviderKind,
    api_format: ApiFormat,
    name: &str,
    base_url: &str,
) -> ProviderClient {
    let credential = if kind == ProviderKind::Codex {
        Credential::Token("test-token".into())
    } else {
        Credential::ApiKey("test-key".into())
    };
    ProviderClient::from_resolved(
        &ResolvedProvider {
            account: format!("api-key/{name}"),
            kind,
            api_format,
            base_url: base_url.into(),
            credential,
            model_id: model.into(),
            extra_body: serde_json::Map::new(),
            cache_ttl_1h: None,
        },
        None,
    )
    .unwrap()
}

fn hello() -> MessageRequest {
    MessageRequest {
        model: "test-model".into(),
        max_tokens: 64,
        messages: vec![InputMessage::user_text("hello")],
        ..MessageRequest::default()
    }
}

async fn check(case: Case) {
    let ordinary = response(LIMITED, JSON, &case.ordinary.to_string());
    let (base_url, requests) = serve(ordinary, case.exhausted.clone()).await;
    let client = client(case.kind, case.format, "test", &base_url);
    let name = case.name;
    let error = client.send_message(&hello(), None).await.unwrap_err();
    let usage = error
        .exhausted_quota()
        .unwrap_or_else(|| panic!("{name}: {error}"));
    assert_eq!(usage.used.as_deref(), case.used, "{name}");
    assert_eq!(usage.remaining.as_deref(), case.remaining, "{name}");
    assert!(!error.is_retryable(), "{name}");
    assert_eq!(error.safe_failure_class(), "provider_quota", "{name}");
    assert_eq!(requests.load(Ordering::SeqCst), 2, "{name}");
}

async fn check_all<const N: usize>(cases: [Case; N]) {
    let mut checks = tokio::task::JoinSet::new();
    for case in cases {
        checks.spawn(check(case));
    }
    while let Some(result) = checks.join_next().await {
        result.unwrap();
    }
}

// The texts name the opposite, because no text may decide.
const MISLEADING: &str = "insufficient_quota: you exceeded your current quota";

fn openai_rate_limited() -> Value {
    json!({"error": {
        "message": MISLEADING, "type": "requests", "code": "rate_limit_exceeded"
    }})
}

fn failed_stream(code: &str) -> String {
    let failed = json!({"type": "response.failed", "response": {
        "status": "failed",
        "error": {"code": code, "message": "Rate limit reached."},
        "usage": null
    }});
    format!("event: response.failed\ndata: {failed}\n\n")
}

fn error_event(event: &Value) -> String {
    format!("event: error\ndata: {event}\n\n")
}

fn completion() -> String {
    let body = json!({
        "id": "chat", "model": "test-model",
        "choices": [{"message": {"role": "assistant", "content": "done"}, "finish_reason": "stop"}]
    });
    response("200 OK", JSON, &body.to_string())
}

/// What `DashScope` answers when the tokens per minute are over the limit.
fn dashscope_throttled() -> String {
    let error = json!({"error": {
        "message": MISLEADING, "type": "insufficient_quota", "code": "insufficient_quota"
    }});
    response(LIMITED, JSON, &error.to_string())
}

#[tokio::test]
async fn dashscope_token_throttling_is_retried() {
    let (base_url, requests) = serve(dashscope_throttled(), completion()).await;
    let named = client(
        ProviderKind::OpenAi,
        ApiFormat::OpenAiCompletions,
        "dashscope",
        &base_url,
    );
    named.send_message(&hello(), None).await.unwrap();
    assert_eq!(requests.load(Ordering::SeqCst), 2);
}

/// A gateway passes the error on under its own name and host, and can put its own
/// value into `type` or `code`. What it reports about its own quota stays used up
/// quota.
#[tokio::test]
async fn dashscope_is_known_by_its_models_behind_a_gateway() {
    const PAYMENT: &str = "402 Payment Required";
    let cases = [
        (LIMITED, "insufficient_quota", "insufficient_quota", true),
        (LIMITED, "insufficient_quota", "429", true),
        (LIMITED, "429", "insufficient_quota", true),
        (LIMITED, "new_api_error", "insufficient_user_quota", false),
        (
            LIMITED,
            "insufficient_quota",
            "insufficient_user_quota",
            false,
        ),
        (
            LIMITED,
            "insufficient_user_quota",
            "insufficient_quota",
            false,
        ),
        (PAYMENT, "insufficient_quota", "402", false),
        (PAYMENT, "402", "insufficient_quota", false),
    ];
    for model in ["qwen3-max", "Qwen/QwQ-32B"] {
        for (status, kind, code, retried) in cases {
            let error = json!({"error": {"message": MISLEADING, "type": kind, "code": code}});
            for (provider, format) in [
                (ProviderKind::OpenAi, ApiFormat::OpenAiCompletions),
                (ProviderKind::Anthropic, ApiFormat::AnthropicMessages),
            ] {
                let limited = response(status, JSON, &error.to_string());
                let refused = response("400 Bad Request", JSON, "{}");
                let (base_url, requests) = serve(limited, refused).await;
                let client = client_for(model, provider, format, "gateway", &base_url);
                let answer = client.send_message(&hello(), None).await.unwrap_err();
                assert_eq!(
                    answer.exhausted_quota().is_none(),
                    retried,
                    "{error}: {answer}"
                );
                let expected = if retried { 2 } else { 1 };
                assert_eq!(
                    requests.load(Ordering::SeqCst),
                    expected,
                    "{model}, {error}: {answer}"
                );
            }
        }
    }
}

/// The same limit inside a stream that the provider already accepted.
#[tokio::test]
async fn dashscope_token_throttling_in_a_stream_is_retried() {
    let error = json!({"code": "insufficient_quota", "message": MISLEADING});
    let flat = json!({"type": "error", "code": "insufficient_quota", "message": MISLEADING});
    let chat = format!("data: {}\n\n", json!({ "error": error }));
    let anthropic = |kind: &str, code: &str| {
        let error = json!({"type": kind, "code": code, "message": MISLEADING});
        error_event(&json!({"type": "error", "error": error}))
    };
    for (format, stream) in [
        (
            ApiFormat::AnthropicMessages,
            anthropic("rate_limit_error", "insufficient_quota"),
        ),
        (
            ApiFormat::AnthropicMessages,
            anthropic("insufficient_quota", "rate_limit_error"),
        ),
        (ApiFormat::OpenAiResponses, error_event(&flat)),
        (
            ApiFormat::OpenAiResponses,
            failed_stream("insufficient_quota"),
        ),
        (ApiFormat::OpenAiCompletions, chat),
    ] {
        let throttled = response("200 OK", SSE, &stream);
        let (base_url, requests) = serve(throttled.clone(), throttled).await;
        let kind = if format == ApiFormat::AnthropicMessages {
            ProviderKind::Anthropic
        } else {
            ProviderKind::OpenAi
        };
        let error = stream_error(kind, format, "dashscope", &base_url).await;
        assert!(error.is_retryable(), "{error}");
        assert!(error.to_string().contains("429"), "{error}");
        // The stream itself is asked again once.
        assert_eq!(requests.load(Ordering::SeqCst), 2, "{error}");
    }
}

/// The first error of a stream that gives no event.
async fn stream_error(
    kind: ProviderKind,
    format: ApiFormat,
    name: &str,
    base_url: &str,
) -> api::ApiError {
    let client = client(kind, format, name, base_url);
    let mut stream = client.stream_message(&hello(), None).await.unwrap();
    stream.next_event().await.unwrap_err()
}

/// A provider can have any name in `sudocode.json`, so its host counts too. The
/// child process reaches the host through a proxy, which only its environment
/// can name.
#[tokio::test]
async fn dashscope_is_known_by_its_host() {
    const CHILD: &str = "QUOTA_TEST_DASHSCOPE_HOST";
    if let Ok(host) = std::env::var(CHILD) {
        let hosted = client(
            ProviderKind::OpenAi,
            ApiFormat::OpenAiCompletions,
            "qwen",
            &format!("http://{host}/compatible-mode/v1"),
        );
        let answer = hosted.send_message(&hello(), None).await;
        if host.ends_with("intl.aliyuncs.com") {
            answer.unwrap();
        } else {
            assert!(answer.unwrap_err().exhausted_quota().is_some());
        }
        return;
    }
    let name = std::thread::current().name().unwrap().to_owned();
    for (host, expected) in [
        ("dashscope-intl.aliyuncs.com", 2),
        ("dashscope-aliyuncs.com", 1),
        ("dashscope.aliyuncs.com.example.org", 1),
    ] {
        let (proxy, requests) = serve(dashscope_throttled(), completion()).await;
        let child = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args([&name, "--exact"])
            .env(CHILD, host)
            .env("HTTP_PROXY", &proxy)
            .env("http_proxy", &proxy)
            .env_remove("NO_PROXY")
            .env_remove("no_proxy")
            .output()
            .await
            .unwrap();
        assert!(child.status.success(), "{child:?}");
        assert_eq!(requests.load(Ordering::SeqCst), expected, "{host}");
    }
}

#[tokio::test]
async fn a_temporary_failure_in_a_stream_is_retried() {
    let flat = |code: Value| error_event(&json!({"type": "error", "code": code, "message": "x"}));
    let nested = |error: Value| error_event(&json!({"type": "error", "error": error}));
    for (status, stream) in [
        ("503", flat(json!("server_is_overloaded"))),
        ("500", flat(Value::Null)),
        (
            "500",
            nested(json!({"type": "server_error", "code": "internal", "message": "x"})),
        ),
        (
            "429",
            nested(json!({"type": "requests", "code": "rate_limit_exceeded"})),
        ),
        ("429", failed_stream("rate_limit_exceeded")),
        ("500", failed_stream("server_error")),
    ] {
        let failed = response("200 OK", SSE, &stream);
        for kind in [ProviderKind::OpenAi, ProviderKind::Codex] {
            let (base_url, requests) = serve(failed.clone(), failed.clone()).await;
            let error = stream_error(kind, ApiFormat::OpenAiResponses, "test", &base_url).await;
            assert!(error.is_retryable(), "{stream}: {error}");
            assert!(error.exhausted_quota().is_none(), "{stream}: {error}");
            assert!(error.to_string().contains(status), "{stream}: {error}");
            assert_eq!(requests.load(Ordering::SeqCst), 2, "{stream}");
        }
    }
}

/// A chat stream has no error event, only an object in place of a chunk.
#[tokio::test]
async fn a_chat_stream_uses_the_same_error_table() {
    const TOO_LONG: &str = "This model's maximum context length is 8192 tokens.";
    const OVER_LIMIT: &str = "Input tokens exceed the configured limit of 272000 tokens. \
                              Your messages resulted in 290000 tokens.";
    const THROTTLED: &str = "Too many tokens, please wait before trying again.";
    for (status, retried, error) in [
        (
            "429",
            true,
            json!({"code": "rate_limit_exceeded", "message": "x"}),
        ),
        (
            "503",
            true,
            json!({"code": "server_is_overloaded", "message": "x"}),
        ),
        ("500", true, json!({"type": "server_error", "message": "x"})),
        ("500", true, json!("x")),
        // A rate limit that names tokens says nothing about the context.
        ("500", true, json!(THROTTLED)),
        (
            "429",
            true,
            json!({"type": "ThrottlingException", "message": THROTTLED}),
        ),
        (
            "429",
            true,
            json!({"type": "throttling_error", "message": THROTTLED}),
        ),
        // The same request cannot succeed, only a shorter one.
        ("400", false, json!(TOO_LONG)),
        ("400", false, json!(OVER_LIMIT)),
        ("400", false, json!({"message": TOO_LONG})),
        (
            "500",
            true,
            json!({"type": "server_error", "message": TOO_LONG}),
        ),
        ("429", true, json!({"code": 429, "message": "x"})),
        ("429", true, json!({"code": "429", "message": "x"})),
        (
            "503",
            true,
            json!({"code": 503, "type": "invalid_request_error"}),
        ),
        ("401", false, json!({"code": 401, "message": "x"})),
        (
            "400",
            false,
            json!({"code": "invalid_prompt", "message": "x"}),
        ),
        // No HTTP status, so the type decides.
        (
            "400",
            false,
            json!({"code": 20, "type": "invalid_request_error"}),
        ),
    ] {
        let chat = format!("data: {}\n\n", json!({ "error": error }));
        let mut streams = vec![(ApiFormat::OpenAiCompletions, chat)];
        if error.is_object() {
            let event = json!({"type": "error", "error": error});
            streams.push((ApiFormat::OpenAiResponses, error_event(&event)));
        }
        for (format, stream) in streams {
            let failed = response("200 OK", SSE, &stream);
            let (base_url, requests) = serve(failed.clone(), failed).await;
            let error = stream_error(ProviderKind::OpenAi, format, "test", &base_url).await;
            assert_eq!(error.is_retryable(), retried, "{stream}: {error}");
            assert!(error.to_string().contains(status), "{stream}: {error}");
            let too_long = !retried && (stream.contains(TOO_LONG) || stream.contains(OVER_LIMIT));
            assert_eq!(error.is_context_window_failure(), too_long, "{error}");
            let expected = if retried { 2 } else { 1 };
            assert_eq!(requests.load(Ordering::SeqCst), expected, "{stream}");
        }
    }
}

/// A failure that is no quota either must not end a turn as an empty answer.
#[tokio::test]
async fn an_error_event_is_never_an_answer() {
    let created = json!({"type": "response.created", "id": "r", "model": "test-model"});
    let delta = json!({"type": "response.output_text.delta", "delta": "partial"});
    let error = error_event(&json!({
        "type": "error", "code": "invalid_prompt", "message": "Unsupported input."
    }));
    let text = format!(
        "event: response.created\ndata: {created}\n\nevent: response.output_text.delta\ndata: {delta}\n\n"
    );
    for error in [error, failed_stream("invalid_prompt")] {
        let answer = response("200 OK", SSE, &format!("{text}{error}"));
        for kind in [ProviderKind::OpenAi, ProviderKind::Codex] {
            let (base_url, requests) = serve(answer.clone(), answer.clone()).await;
            let client = client(kind, ApiFormat::OpenAiResponses, "test", &base_url);
            let error = client.send_message(&hello(), None).await.unwrap_err();
            assert!(error.to_string().contains("invalid_prompt"), "{error}");
            assert!(error.exhausted_quota().is_none(), "{error}");
            assert!(!error.is_retryable(), "{error}");
            assert_eq!(requests.load(Ordering::SeqCst), 1, "{error}");
        }
    }
}

#[tokio::test]
async fn only_an_exhausted_anthropic_quota_ends_the_retries() {
    let anthropic = |error: &Value| json!({"type": "error", "error": error});
    check_all([
        Case {
            name: "Anthropic spend cap",
            kind: ProviderKind::Anthropic,
            format: ApiFormat::AnthropicMessages,
            ordinary: anthropic(&json!({
                "type": "rate_limit_error", "message": MISLEADING,
                "details": {"error_code": "ramp_limit_exceeded"}
            })),
            exhausted: response(
                LIMITED,
                JSON,
                &anthropic(&json!({
                    "type": "rate_limit_error", "message": "Slow down.",
                    "details": {"error_code": "enforced_spend_limit_reached"}
                }))
                .to_string(),
            ),
            used: None,
            remaining: None,
        },
        Case {
            name: "OpenAI upstream behind an Anthropic gateway",
            kind: ProviderKind::Anthropic,
            format: ApiFormat::AnthropicMessages,
            ordinary: anthropic(&json!({"type": "new_api_error", "message": MISLEADING})),
            exhausted: response(
                LIMITED,
                JSON,
                &anthropic(&json!({"type": "credit_balance_exhausted", "message": "Slow down."}))
                    .to_string(),
            ),
            used: None,
            remaining: None,
        },
        Case {
            name: "Anthropic billing",
            kind: ProviderKind::Anthropic,
            format: ApiFormat::AnthropicMessages,
            ordinary: anthropic(&json!({"type": "rate_limit_error", "message": MISLEADING})),
            exhausted: response(
                "402 Payment Required",
                JSON,
                &anthropic(&json!({"type": "billing_error", "message": "Slow down."})).to_string(),
            ),
            used: None,
            remaining: None,
        },
    ])
    .await;
}

#[tokio::test]
async fn only_an_exhausted_openai_quota_ends_the_retries() {
    let openai = |kind: &str, code: &str| {
        json!({"error": {
            "message": "Rate limit reached.", "param": null, "type": kind, "code": code
        }})
        .to_string()
    };
    check_all([
        Case {
            name: "OpenAI chat",
            kind: ProviderKind::OpenAi,
            format: ApiFormat::OpenAiCompletions,
            ordinary: openai_rate_limited(),
            exhausted: response(
                LIMITED,
                JSON,
                &openai("insufficient_quota", "insufficient_quota"),
            ),
            used: None,
            remaining: None,
        },
        Case {
            name: "SudoRouter user quota",
            kind: ProviderKind::OpenAi,
            format: ApiFormat::OpenAiCompletions,
            ordinary: openai_rate_limited(),
            exhausted: response(
                "403 Forbidden",
                JSON,
                &openai("new_api_error", "insufficient_user_quota"),
            ),
            used: None,
            remaining: None,
        },
        Case {
            name: "OpenAI Responses error event",
            kind: ProviderKind::OpenAi,
            format: ApiFormat::OpenAiResponses,
            ordinary: openai_rate_limited(),
            exhausted: response(
                "200 OK",
                SSE,
                &error_event(&json!({
                    "type": "error", "code": "insufficient_quota", "message": "Slow down."
                })),
            ),
            used: None,
            remaining: None,
        },
        Case {
            name: "OpenAI Responses stream",
            kind: ProviderKind::OpenAi,
            format: ApiFormat::OpenAiResponses,
            ordinary: openai_rate_limited(),
            exhausted: response("200 OK", SSE, &failed_stream("credit_balance_exhausted")),
            used: None,
            remaining: None,
        },
    ])
    .await;
}

#[tokio::test]
async fn only_an_exhausted_codex_or_gemini_quota_ends_the_retries() {
    let codex_headers =
        format!("{JSON}x-codex-primary-used-percent: 12\r\nx-codex-secondary-used-percent: 100.0\r\nx-codex-credits-balance: 0\r\n");
    check_all([
        Case {
            name: "Codex plan",
            kind: ProviderKind::Codex,
            format: ApiFormat::OpenAiResponses,
            ordinary: openai_rate_limited(),
            exhausted: response(
                LIMITED,
                &codex_headers,
                &json!({"error": {"type": "usage_limit_reached", "plan_type": "plus"}}).to_string(),
            ),
            used: Some("100.0%"),
            remaining: Some("0 credits"),
        },
        Case {
            name: "Codex error event",
            kind: ProviderKind::Codex,
            format: ApiFormat::OpenAiResponses,
            ordinary: openai_rate_limited(),
            exhausted: response(
                "200 OK",
                SSE,
                &error_event(&json!({"type": "error", "status": 429, "error": {
                    "type": "usage_limit_reached", "message": "Slow down."
                }})),
            ),
            used: None,
            remaining: None,
        },
        Case {
            name: "Codex stream",
            kind: ProviderKind::Codex,
            format: ApiFormat::OpenAiResponses,
            ordinary: openai_rate_limited(),
            exhausted: response(
                "200 OK",
                &format!("{SSE}x-codex-primary-used-percent: 97\r\n"),
                &failed_stream("credit_balance_exhausted"),
            ),
            used: Some("97%"),
            remaining: None,
        },
        Case {
            name: "Gemini prepaid credits",
            kind: ProviderKind::Gemini,
            format: ApiFormat::GeminiGenerateContent,
            // Gemini gives no field that tells its limits apart here.
            ordinary: json!({"error": {
                "code": 429, "status": "RESOURCE_EXHAUSTED", "message": MISLEADING
            }}),
            exhausted: response(
                "402 Payment Required",
                JSON,
                &json!({"error": {
                    "code": 402, "status": "RESOURCE_EXHAUSTED", "message": "Slow down."
                }})
                .to_string(),
            ),
            used: None,
            remaining: None,
        },
    ])
    .await;
}

#[tokio::test]
async fn codex_successful_response_surfaces_quota_usage_and_non_codex_is_none() {
    let body = concat!(
        "event: response.created\ndata: {\"id\":\"r1\",\"model\":\"gpt-5-codex\"}\n\n",
        "event: response.content_part.added\ndata: {\"output_index\":0}\n\n",
        "event: response.output_text.delta\ndata: {\"delta\":\"ok\"}\n\n",
        "event: response.output_text.done\ndata: {}\n\n",
        "event: response.completed\ndata: {\"response\":{\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n",
    );
    let with_headers = response(
        "200 OK",
        &format!(
            "{SSE}x-codex-primary-used-percent: 42\r\nx-codex-secondary-used-percent: 91.5\r\nx-codex-credits-balance: 18\r\n"
        ),
        body,
    );
    let without_headers = response("200 OK", SSE, body);

    let (base_url, _) = serve(with_headers.clone(), without_headers).await;
    let codex = client(
        ProviderKind::Codex,
        ApiFormat::OpenAiResponses,
        "codex",
        &base_url,
    );
    let mut stream = codex.stream_message(&hello(), None).await.unwrap();
    while stream.next_event().await.unwrap().is_some() {}
    let usage = stream.quota_usage().expect("Codex headers must surface");
    assert_eq!(usage.used.as_deref(), Some("91.5%"));
    assert_eq!(usage.remaining.as_deref(), Some("18 credits"));

    // A Codex response without x-codex-* headers reports None.
    let mut no_header_stream = codex.stream_message(&hello(), None).await.unwrap();
    while no_header_stream.next_event().await.unwrap().is_some() {}
    assert!(no_header_stream.quota_usage().is_none());

    // Non-Codex providers ignore x-codex-* headers.
    let (openai_url, _) = serve(with_headers.clone(), with_headers).await;
    let openai = client(
        ProviderKind::OpenAi,
        ApiFormat::OpenAiResponses,
        "openai",
        &openai_url,
    );
    let mut openai_stream = openai.stream_message(&hello(), None).await.unwrap();
    while openai_stream.next_event().await.unwrap().is_some() {}
    assert!(openai_stream.quota_usage().is_none());
}
