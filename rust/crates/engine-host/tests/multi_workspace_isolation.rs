//! Multi-workspace isolation for `context_usage`/`context_occupancy`,
//! `cold_tools` initialization, and pre-attach `DeferredDelegate::settings_root`
//! (`CR-17a`/`CR-17b`). Kept in a single test binary and single `#[test]` so
//! process-global `WorkspaceSettings::first` and env vars cannot race.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use engine_core::engine_events::{InteractionAction, InteractionDeliveryOwner};
use engine_core::{EngineCommand, EngineEvent, EngineHandle, EngineSession};
use engine_host::{SessionEngine, SessionLifecycle};
use runtime::{
    memory::MemoryMode, session_control::SessionStore, ContentBlock, PermissionMode, Session,
    SystemPrompt, SystemPromptOverrides, WorkspaceRootScope,
};
use serde_json::{json, Value};

struct EnvGuard(String, Option<String>);

impl EnvGuard {
    fn set(key: impl Into<String>, value: &str) -> Self {
        let key = key.into();
        let prior = std::env::var(&key).ok();
        std::env::set_var(&key, value);
        Self(key, prior)
    }

    fn clear(key: impl Into<String>) -> Self {
        let key = key.into();
        let prior = std::env::var(&key).ok();
        std::env::remove_var(&key);
        Self(key, prior)
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        match &self.1 {
            Some(value) => std::env::set_var(&self.0, value),
            None => std::env::remove_var(&self.0),
        }
    }
}

fn write_settings(ws: &Path, experimental: &Value) {
    let dir = ws.join(".nexus/sudocode");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("settings.json"),
        json!({ "experimental": experimental }).to_string(),
    )
    .unwrap();
}

fn build_engine(ws: &Path) -> SessionEngine {
    SessionEngine::build(
        ws,
        &BTreeMap::default(),
        SystemPromptOverrides::default(),
        MemoryMode::default(),
        SystemPrompt::default(),
        "scripted",
        Some("scripted"),
        None,
        Some(PermissionMode::DangerFullAccess),
        None,
        None,
    )
    .unwrap()
}

fn recv_command_result(handle: &EngineHandle, id: u64, timeout: Duration) -> Result<Value, String> {
    let deadline = Instant::now() + timeout;
    loop {
        let event = handle
            .events
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap_or_else(|e| panic!("timed out waiting for CommandResult({id}): {e}"));
        if let EngineEvent::CommandResult { id: got, result } = event {
            if got == id {
                return result;
            }
        }
    }
}

fn assert_context_overhead_isolation(
    rt: &tokio::runtime::Runtime,
    provider: &mock_anthropic_service::MockAnthropicService,
    ws_a: &Path,
    ws_b: &Path,
) {
    let engine_a = build_engine(ws_a);
    let engine_b = build_engine(ws_b);

    // Populate ws-b's cold_tools while caller thread is scoped to ws-a (both caller-scope
    // override and WorkspaceSettings::first have teamwork=false).
    let occ_b = {
        let _scope_a = WorkspaceRootScope::enter(ws_a);
        let _usage_b = engine_b.context_usage();
        engine_b.context_occupancy()
    };
    let occ_a = engine_a.context_occupancy();
    assert!(
        occ_b.tokens > 0 && occ_b.tokens == occ_a.tokens,
        "ordinary-turn overhead strips collaboration tools equally across ws-a/ws-b: ws_b={occ_b:?} ws_a={occ_a:?}"
    );

    // Confirm on the actual wire request that ws-b exposes the `teamwork` tool on a
    // `/teamwork` turn even though cold_tools was initialized while scoped to ws-a.
    // Note: ordinary turns strip collaboration tools (engine_client.rs:448-453).
    let handle_b = EngineSession::spawn(Arc::new(engine_b));
    let before_reqs = rt.block_on(provider.captured_requests()).len();
    handle_b
        .commands
        .send(EngineCommand::Prompt {
            blocks: vec![ContentBlock::Text {
                text: "/teamwork [skip-interview] PARITY_SCENARIO:single_turn_text iso".into(),
            }],
            context: None,
            shown: Vec::new(),
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match handle_b
            .events
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("ws-b teamwork turn did not complete")
        {
            EngineEvent::TurnComplete(_) => break,
            EngineEvent::TurnFailed { message, .. } => panic!("ws-b turn failed: {message}"),
            _ => {}
        }
    }
    let reqs = rt.block_on(provider.captured_requests());
    let has_teamwork_tool = reqs[before_reqs..].iter().any(|req| {
        serde_json::from_str::<Value>(&req.raw_body)
            .ok()
            .and_then(|body| body["tools"].as_array().cloned())
            .is_some_and(|tools| tools.iter().any(|tool| tool["name"] == "teamwork"))
    });
    assert!(
        has_teamwork_tool,
        "expected ws-b /teamwork request tools array to include `teamwork`: {:?}",
        &reqs[before_reqs..]
    );
    handle_b.commands.send(EngineCommand::Close).unwrap();
    assert!(handle_b.shutdown(Duration::from_secs(15)));
}

fn persist_session(ws: &Path) -> Session {
    let store = SessionStore::from_cwd(ws).unwrap();
    std::fs::create_dir_all(store.sessions_dir()).unwrap();
    let sess = Session::new().with_workspace_root(ws.to_path_buf());
    let path = store
        .sessions_dir()
        .join(format!("{}.jsonl", sess.session_id));
    let sess = sess.with_persistence_path(&path);
    sess.save_to_path(&path).unwrap();
    sess
}

fn assert_deferred_settings_isolation(ws_b: &Path, ws_c: &Path) {
    let sess_b = persist_session(ws_b);
    let (deferred_b, _attach_b) = engine_host::session::completion_engine(&sess_b, ws_b, true)
        .expect("completion_engine for ws-b");
    deferred_b
        .commands
        .send(EngineCommand::Interactions {
            id: 1,
            action: InteractionAction::Configure {
                enabled: true,
                delivery: InteractionDeliveryOwner::Engine,
            },
        })
        .unwrap();
    let err_b = recv_command_result(&deferred_b, 1, Duration::from_secs(10))
        .expect_err("ws-b has nonblockingInteractions=false and must reject");
    assert!(
        err_b.contains("nonblockingInteractions is experimental and disabled"),
        "unexpected error for ws-b: {err_b}"
    );
    deferred_b.commands.send(EngineCommand::Close).unwrap();
    assert!(deferred_b.shutdown(Duration::from_secs(15)));

    // Enter ws-c's scope (nonblockingInteractions=true, matching ws-a / WorkspaceSettings::first)
    // while opening stored ws-b (false), proving stored_completion_engine uses deferred_in(ws_b).
    let (stored_b, _stored_attach_b) = {
        let _scope_c = WorkspaceRootScope::enter(ws_c);
        engine_host::session::stored_completion_engine(&sess_b.session_id, ws_b)
            .expect("stored_completion_engine for ws-b")
    };
    stored_b
        .commands
        .send(EngineCommand::Interactions {
            id: 2,
            action: InteractionAction::Configure {
                enabled: true,
                delivery: InteractionDeliveryOwner::Engine,
            },
        })
        .unwrap();
    let stored_err_b = recv_command_result(&stored_b, 2, Duration::from_secs(10))
        .expect_err("stored ws-b has nonblockingInteractions=false and must reject");
    assert!(
        stored_err_b.contains("nonblockingInteractions is experimental and disabled"),
        "unexpected error for stored ws-b: {stored_err_b}"
    );
    stored_b.commands.send(EngineCommand::Close).unwrap();
    assert!(stored_b.shutdown(Duration::from_secs(15)));

    let sess_c = persist_session(ws_c);
    // Enter ws-b's scope (nonblockingInteractions=false) while opening ws-c (true).
    let (deferred_c, _attach_c) = {
        let _scope_b = WorkspaceRootScope::enter(ws_b);
        engine_host::session::stored_completion_engine(&sess_c.session_id, ws_c)
            .expect("stored_completion_engine for ws-c")
    };
    deferred_c
        .commands
        .send(EngineCommand::Interactions {
            id: 3,
            action: InteractionAction::Configure {
                enabled: true,
                delivery: InteractionDeliveryOwner::Engine,
            },
        })
        .unwrap();
    let res_c = recv_command_result(&deferred_c, 3, Duration::from_secs(10));
    assert_eq!(
        res_c,
        Err("session model is not loaded".into()),
        "ws-c (nonblockingInteractions=true) must pass the flag gate despite ws-b scope and only stop at unattached session model refresh"
    );
    deferred_c.commands.send(EngineCommand::Close).unwrap();
    assert!(deferred_c.shutdown(Duration::from_secs(15)));
}

#[test]
fn multi_workspace_context_overhead_and_deferred_settings_stay_isolated() {
    let _guards = [
        EnvGuard::clear("SUDOCODE_EXPERIMENT_TEAMWORK"),
        EnvGuard::clear("SUDOCODE_EXPERIMENT_SWARM"),
        EnvGuard::clear("SUDOCODE_EXPERIMENT_NONBLOCKING_INTERACTIONS"),
        EnvGuard::clear("SCODE_GLOBAL_CONFIG_DIR"),
        EnvGuard::clear("SCODE_PROJECT_CONFIG_DIR"),
        EnvGuard::clear("SUDOCODE_PLAN_FILE"),
        EnvGuard::clear("CODEX_HOME"),
    ];

    let rt = tokio::runtime::Runtime::new().unwrap();
    let provider = rt
        .block_on(mock_anthropic_service::MockAnthropicService::spawn())
        .unwrap();
    let config = tempfile::tempdir().unwrap();
    let _env_homes = [
        EnvGuard::set("HOME", config.path().to_str().unwrap()),
        EnvGuard::set("USERPROFILE", config.path().to_str().unwrap()),
        EnvGuard::set("SUDO_CODE_CONFIG_HOME", config.path().to_str().unwrap()),
    ];
    std::fs::write(
        config.path().join("sudocode.json"),
        json!({
            "auth_modes": {"api-key": {"anthropic": {
                "baseUrl": provider.base_url(), "apiKey": "isolated-multi-ws"
            }}},
            "models": {"scripted": {"alias": "scripted", "name": "Scripted",
                "input": ["text"], "providers": {"api-key": {
                    "provider": "anthropic", "model": "claude-sonnet-4-6"
                }}}
            }
        })
        .to_string(),
    )
    .unwrap();

    let base = tempfile::tempdir().unwrap();
    let ws_a = base.path().join("ws-a");
    let ws_b = base.path().join("ws-b");
    let ws_c = base.path().join("ws-c");
    std::fs::create_dir_all(&ws_a).unwrap();
    std::fs::create_dir_all(&ws_b).unwrap();
    std::fs::create_dir_all(&ws_c).unwrap();
    let ws_a = ws_a.canonicalize().unwrap();
    let ws_b = ws_b.canonicalize().unwrap();
    let ws_c = ws_c.canonicalize().unwrap();

    // ws-a is built FIRST, becoming WorkspaceSettings::first (teamwork=false, nonblocking=true).
    write_settings(
        &ws_a,
        &json!({"teamwork": false, "nonblockingInteractions": true}),
    );
    write_settings(
        &ws_b,
        &json!({"teamwork": true, "nonblockingInteractions": false}),
    );
    write_settings(
        &ws_c,
        &json!({"teamwork": false, "nonblockingInteractions": true}),
    );

    assert_context_overhead_isolation(&rt, &provider, &ws_a, &ws_b);
    assert_deferred_settings_isolation(&ws_b, &ws_c);
}
