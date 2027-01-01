//! Sliding-window rate limits (C37), post timestamps, stall cooldown handling,
//! restart persistence, exemptions, and 1,350+ post catch-up without 64-gen exhaustion.
use std::collections::BTreeMap;
use std::time::Duration;

use runtime::collaboration::{
    init_rate_limits, Binding, Handoff, Mode, NewMember, RateLimitConfig,
};
use runtime::experiments::init_workspace_flags;
use runtime::fs_backend::StdFsBackend;
use runtime::session_tasks::{TaskStore, TaskTurn};
use runtime::{validate_config_file, ConfigLoader, Session, ToolDispatchContext};
use serde_json::{json, Value};

#[path = "common/config_home.rs"]
mod config_home;

struct Swarm {
    dir: tempfile::TempDir,
    session_path: std::path::PathBuf,
    store: TaskStore,
    binding: Binding,
}

fn call(id: &str) -> ToolDispatchContext {
    ToolDispatchContext {
        tool_use_id: Some(id.into()),
        ..ToolDispatchContext::default()
    }
}

fn worker(name: &str, brief: &str) -> NewMember {
    NewMember {
        name: name.into(),
        role: "worker".into(),
        brief: brief.into(),
        files: vec![format!("{name}.txt")],
        depends_on: Vec::new(),
        required: true,
        model: None,
    }
}

impl Swarm {
    fn new(workers: &[&str], limits: RateLimitConfig) -> Self {
        let dir = tempfile::tempdir().unwrap();
        config_home::use_own_config_home();
        init_workspace_flags(dir.path(), BTreeMap::from([("swarm".to_owned(), true)]));
        init_rate_limits(dir.path(), limits);
        let session_path = dir.path().join("session.jsonl");
        let session = Session::new()
            .with_persistence_path(session_path.clone())
            .with_workspace_root(dir.path().to_path_buf());
        session.save_to_path(&session_path).unwrap();
        let store = session.task_store().unwrap();
        store.collaborate(Mode::Swarm, "rate limit test").unwrap();
        let turn = TaskTurn::begin(store.clone(), None).unwrap().0;
        let binding = turn.collaboration.unwrap();
        for name in workers {
            binding.enqueue(&worker(name, "Do work")).unwrap();
            binding.activate_queued_checkpoint(name, name).unwrap();
            binding
                .member_done(name, Some(format!("cp-{name}")), None)
                .unwrap();
        }
        Self {
            dir,
            session_path,
            store,
            binding,
        }
    }

    fn restart(self) -> Self {
        let Self {
            dir,
            session_path,
            store,
            binding,
        } = self;
        drop((store, binding));
        let session = Session::load_from_path_with(&StdFsBackend, &session_path)
            .unwrap()
            .with_persistence_path(session_path.clone())
            .with_workspace_root(dir.path().to_path_buf());
        let store = session.task_store().unwrap();
        store.collaborate(Mode::Swarm, "resume").unwrap();
        let turn = TaskTurn::begin(store.clone(), None).unwrap().0;
        let binding = turn.collaboration.unwrap();
        Self {
            dir,
            session_path,
            store,
            binding,
        }
    }

    fn post_with_id(&self, actor: Option<&str>, id: &str, text: &str) -> Result<Value, String> {
        let out = self.binding.board(
            actor,
            "swarm_post_message",
            &json!({"text": text}),
            &call(id),
        )?;
        Ok(serde_json::from_str(&out).unwrap())
    }

    fn post(&self, actor: Option<&str>, text: &str) -> Result<Value, String> {
        let id = format!(
            "post-{}-{}-{text}",
            actor.unwrap_or("coord"),
            self.run()["post_index"].as_array().map_or(0, Vec::len)
        );
        self.post_with_id(actor, &id, text)
    }

    fn run(&self) -> Value {
        let path = self.session_path.with_extension("tasks.json");
        let state: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        state["collaboration"].clone()
    }
}

#[test]
fn config_schema_and_loader_parse_collaboration_rate_limits() {
    let cfg = RateLimitConfig::default();
    assert_eq!(cfg.window_secs, 60);
    assert!(cfg.member_posts_per_window >= 15);
    assert!(cfg.run_posts_per_window >= 30);
    assert!(cfg.broadcast_recipients_per_window >= 48);
    assert!(cfg.wakes_per_window >= 20);

    let dir = tempfile::tempdir().unwrap();
    let config_home = dir.path().join("cfg");
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&config_home).unwrap();
    std::fs::create_dir_all(&ws).unwrap();
    let settings_path = config_home.join("settings.json");
    let raw = r#"{
        "collaboration": {
            "rateLimits": {
                "windowSecs": 12,
                "memberPosts": 4,
                "runPosts": 9,
                "broadcastRecipients": 6,
                "wakes": 3
            }
        }
    }"#;
    std::fs::write(&settings_path, raw).unwrap();
    let loaded = ConfigLoader::new(ws, config_home).load().unwrap();
    let diagnostics = validate_config_file(loaded.merged(), raw, &settings_path);
    assert!(diagnostics.errors.is_empty(), "{:?}", diagnostics.errors);
    assert!(
        diagnostics.warnings.is_empty(),
        "{:?}",
        diagnostics.warnings
    );
    assert_eq!(
        loaded.collaboration_rate_limits(),
        &RateLimitConfig {
            window_secs: 12,
            member_posts_per_window: 4,
            run_posts_per_window: 9,
            broadcast_recipients_per_window: 6,
            wakes_per_window: 3,
        }
    );

    // Zero or out-of-range limits must be rejected at config load time.
    for key in [
        "windowSecs",
        "memberPosts",
        "runPosts",
        "broadcastRecipients",
        "wakes",
    ] {
        let zero_cfg = dir.path().join(format!("zero-{key}"));
        let zero_ws = dir.path().join(format!("ws-{key}"));
        std::fs::create_dir_all(&zero_cfg).unwrap();
        std::fs::create_dir_all(&zero_ws).unwrap();
        std::fs::write(
            zero_cfg.join("settings.json"),
            format!(r#"{{"collaboration":{{"rateLimits":{{"{key}":0}}}}}}"#),
        )
        .unwrap();
        let err = ConfigLoader::new(zero_ws, zero_cfg).load().unwrap_err();
        assert!(err.to_string().contains("positive integer"), "{key}: {err}");
    }
    let big_cfg = dir.path().join("big-win");
    let big_ws = dir.path().join("big-ws");
    std::fs::create_dir_all(&big_cfg).unwrap();
    std::fs::create_dir_all(&big_ws).unwrap();
    std::fs::write(
        big_cfg.join("settings.json"),
        r#"{"collaboration":{"rateLimits":{"windowSecs":86401}}}"#,
    )
    .unwrap();
    assert!(ConfigLoader::new(big_ws, big_cfg).load().is_err());
}

#[test]
fn member_and_run_post_limits_enforce_limit_and_limit_plus_one_with_timestamps() {
    let swarm = Swarm::new(
        &["alice", "bob"],
        RateLimitConfig {
            window_secs: 60,
            member_posts_per_window: 2,
            run_posts_per_window: 3,
            broadcast_recipients_per_window: 10,
            wakes_per_window: 10,
        },
    );

    // Coordinator posts 2 messages (member limit = 2).
    let p1 = swarm.post(None, "hello one").unwrap();
    let p2 = swarm.post(None, "hello two").unwrap();
    assert_ne!(p1["seq"], p2["seq"]);

    // 3rd coordinator post hits member limit (limit + 1) without writing to board.
    let err = swarm.post(None, "hello three").unwrap_err();
    let parsed: Value = serde_json::from_str(&err).unwrap();
    assert_eq!(parsed["throttled"], true);
    assert_eq!(parsed["scope"], "member");
    assert!(parsed["retry_at"].as_u64().unwrap() > 0);
    assert!(parsed["reason"].as_str().unwrap().contains("Member post"));

    // Start alice so she can post her own message (hits run limit 3/3).
    swarm
        .post_with_id(None, "wake-alice-skip", "@alice wake")
        .unwrap_err(); // Still throttled for coordinator!

    // Switch to a run with high member limit and low run limit = 3 to check run scope cleanly.
    let run_swarm = Swarm::new(
        &["alice", "bob"],
        RateLimitConfig {
            window_secs: 60,
            member_posts_per_window: 10,
            run_posts_per_window: 3,
            broadcast_recipients_per_window: 10,
            wakes_per_window: 10,
        },
    );
    run_swarm.post(None, "@alice step 1").unwrap();
    run_swarm.binding.reserve("alice", "alice-2").unwrap();
    run_swarm.post(Some("alice-2"), "alice progress").unwrap();
    run_swarm.post(None, "coord post 3").unwrap();

    // 4th total post across the run hits global `run` cap (3/3).
    let err = run_swarm
        .post(Some("alice-2"), "alice blocked 4th")
        .unwrap_err();
    let parsed: Value = serde_json::from_str(&err).unwrap();
    assert_eq!(parsed["scope"], "run");
    assert!(parsed["retry_at"].as_u64().is_some());
    assert!(parsed["reason"].as_str().unwrap().contains("Run post"));

    // Board posts carry `created_at` and `/swarm board` displays UTC `Time:`.
    let posts = run_swarm.run()["post_index"].as_array().unwrap().clone();
    assert!(posts.iter().all(|p| p["created_at"].as_u64().is_some()));
    let board_reply = run_swarm.store.collaborate(Mode::Swarm, "board").unwrap();
    assert!(
        board_reply.message.contains("\n  Time: 20"),
        "expected UTC timestamp in /swarm board output:\n{}",
        board_reply.message
    );
}

#[test]
fn broadcast_impact_limits_deduplicate_recipients_and_exempt_direct_mentions() {
    let swarm = Swarm::new(
        &["alice", "bob", "carol"],
        RateLimitConfig {
            window_secs: 60,
            member_posts_per_window: 20,
            run_posts_per_window: 20,
            broadcast_recipients_per_window: 3,
            wakes_per_window: 20,
        },
    );

    // @all reaches 3 active workers (alice, bob, carol) -> 3/3 allowed.
    swarm.post(None, "@all sync status").unwrap();

    // Direct 1-on-1 mention has 0 broadcast impact -> allowed even at 3/3!
    swarm.post(None, "@alice check details").unwrap();

    // Next @all would reach 3 more recipients (3 + 3 = 6 > 3) -> refused.
    let err = swarm.post(None, "@all again").unwrap_err();
    let parsed: Value = serde_json::from_str(&err).unwrap();
    assert_eq!(parsed["scope"], "broadcast");
    assert!(parsed["retry_at"].as_u64().is_some());
    assert!(parsed["reason"].as_str().unwrap().contains("Broadcast"));
}

#[test]
fn exemptions_allow_handoff_kill_and_duplicate_event_retries() {
    let swarm = Swarm::new(
        &["alice", "bob"],
        RateLimitConfig {
            window_secs: 60,
            member_posts_per_window: 1,
            run_posts_per_window: 2,
            broadcast_recipients_per_window: 10,
            wakes_per_window: 1,
        },
    );

    // Coordinator posts @alice (1/1 member post, 1/2 run post).
    let p1 = swarm
        .post_with_id(None, "call-alice-1", "@alice task 1")
        .unwrap();
    let seq1 = p1["seq"].as_u64().unwrap();
    // Duplicate event_id retry is exempt and returns same seq without counting or error.
    let dup = swarm
        .post_with_id(None, "call-alice-1", "@alice task 1")
        .unwrap();
    assert_eq!(dup["seq"], seq1);

    // Coordinator is now at memberPosts 1/1 -> 2nd distinct post (even `[done]`) is refused.
    assert!(swarm.post(None, "blocked post").is_err());
    let done_err = swarm
        .post(None, "[done] checkpoint acknowledged")
        .unwrap_err();
    assert!(done_err.contains("\"scope\":\"member\""), "{done_err}");

    // Even under post exhaustion, handoff request + reply + resolve succeed and wake alice cleanly.
    let Handoff::Saved { receipt, .. } = swarm
        .binding
        .handoff(
            None,
            &json!({"action": "request", "to": "alice", "text": "confirm?"}),
            &call("req-1"),
        )
        .unwrap()
    else {
        panic!("expected saved handoff request");
    };
    let req_id = receipt["request_id"].as_str().unwrap().to_owned();
    assert_eq!(swarm.binding.ready_members().unwrap(), ["alice"]);
    swarm.binding.reserve("alice", "alice-gen2").unwrap();
    swarm
        .binding
        .handoff(
            Some("alice-gen2"),
            &json!({"action": "reply", "request_id": req_id, "revision": 1, "text": "yes"}),
            &call("rep-1"),
        )
        .unwrap();
    swarm
        .binding
        .member_done("alice-gen2", Some("cp-alice-2".into()), None)
        .unwrap();
    swarm
        .binding
        .handoff(
            None,
            &json!({"action": "resolve", "request_id": req_id, "revision": 1, "text": ""}),
            &call("res-1"),
        )
        .unwrap();

    // Stopping (`kill`) stays exempt under rate limit.
    swarm
        .binding
        .manage("kill", &json!({"name": "bob"}), &StdFsBackend)
        .unwrap();
    assert_eq!(swarm.run()["members"]["bob"]["status"], "killed");
}

#[test]
fn wake_rate_limit_persists_across_restart_and_suppresses_stall() {
    let wake_swarm = Swarm::new(
        &["alice", "bob"],
        RateLimitConfig {
            window_secs: 2,
            member_posts_per_window: 20,
            run_posts_per_window: 20,
            broadcast_recipients_per_window: 20,
            wakes_per_window: 1,
        },
    );
    let p_a = wake_swarm.post(None, "@alice first wake").unwrap();
    assert_eq!(wake_swarm.binding.ready_members().unwrap(), ["alice"]);
    wake_swarm.binding.reserve("alice", "alice-w1").unwrap();
    wake_swarm.binding.unread_page("alice-w1").unwrap();
    wake_swarm
        .binding
        .member_done("alice-w1", Some("cp-a1".into()), None)
        .unwrap();

    // Second wake (@bob) inside same 2s window is queued by wake rate limit!
    let p_b = wake_swarm.post(None, "@bob second wake").unwrap();
    let seq_b = p_b["seq"].as_u64().unwrap();
    assert_eq!(
        wake_swarm.binding.ready_members().unwrap(),
        [] as [String; 0]
    );
    assert!(wake_swarm
        .binding
        .pending_wake_retry_at()
        .unwrap()
        .is_some());
    let waiting = wake_swarm.binding.called_since(seq_b).unwrap();
    assert_eq!(waiting.len(), 1);
    assert!(!waiting[0].refused);
    assert!(waiting[0].retry_at.is_some());
    assert!(waiting[0]
        .reason
        .as_deref()
        .unwrap()
        .contains("Wake rate limit reached"));

    // Stall detector does NOT treat active rate-limit cooldown as a stall.
    assert!(wake_swarm.binding.stalled(&|_| false).unwrap().is_none());

    // Process restart preserves sliding-window timestamps & cooldown!
    let wake_swarm = wake_swarm.restart();
    assert_eq!(
        wake_swarm.binding.ready_members().unwrap(),
        [] as [String; 0]
    );
    assert!(wake_swarm
        .binding
        .pending_wake_retry_at()
        .unwrap()
        .is_some());

    // After 2s cooldown expires, bob becomes ready and wakes cleanly!
    std::thread::sleep(Duration::from_millis(2200));
    assert_eq!(wake_swarm.binding.ready_members().unwrap(), ["bob"]);
    wake_swarm.binding.reserve("bob", "bob-w1").unwrap();
    // Keep p_a seq referenced cleanly.
    assert!(p_a["seq"].as_u64().unwrap() > 0);
}

#[test]
fn catchup_across_1350_posts_does_not_exhaust_64_work_generations() {
    let swarm = Swarm::new(
        &["alice", "bob"],
        RateLimitConfig {
            window_secs: 60,
            member_posts_per_window: 5000,
            run_posts_per_window: 5000,
            broadcast_recipients_per_window: 5000,
            wakes_per_window: 5000,
        },
    );

    // Post 1,350 messages from coordinator, then mention @alice on post #1351.
    for i in 1..=1350 {
        swarm
            .post_with_id(
                None,
                &format!("bulk-{i}"),
                &format!("backlog update #{i:04}: steady status note"),
            )
            .unwrap();
    }
    let final_post = swarm
        .post_with_id(None, "bulk-1351", "@alice handle backlog target #1351")
        .unwrap();
    let final_seq = final_post["seq"].as_u64().unwrap();
    assert!(final_seq >= 1351);

    // Simulate > 64 separate read-only catch-up generations advancing sequentially
    // page-by-page without skipping a single post!
    let mut page_turns = 0u32;
    let mut expected_first = swarm.run()["members"]["alice"]["read"].as_u64().unwrap() + 1;
    loop {
        assert_eq!(swarm.binding.ready_members().unwrap(), ["alice"]);
        let pid = format!("alice-cu-{page_turns}");
        swarm.binding.reserve("alice", &pid).unwrap();
        let out = swarm.binding.unread_page(&pid).unwrap();
        let page: Value = serde_json::from_str(&out).unwrap();
        let msgs = page["messages"].as_array().unwrap();
        assert_eq!(msgs[0]["seq"].as_u64().unwrap(), expected_first);
        expected_first = page["next"].as_u64().unwrap() + 1;
        let read_to = page["next"].as_u64().unwrap_or(final_seq);
        swarm
            .binding
            .member_done(&pid, Some(format!("cp-cu-{page_turns}")), None)
            .unwrap();
        page_turns += 1;
        if read_to >= final_seq {
            break;
        }
        assert!(
            page_turns < 150,
            "catchup took too many turns: {page_turns}"
        );
    }
    assert_eq!(expected_first, final_seq + 1);

    assert!(
        page_turns > 64,
        "expected > 64 catch-up turns for 1351 posts at limit=20, got {page_turns}"
    );
    let alice = &swarm.run()["members"]["alice"];
    assert_eq!(alice["read"].as_u64().unwrap(), final_seq);
    assert!(alice["pending"].is_null());
    assert!(
        alice["generation"].as_u64().unwrap() > 64,
        "expected raw generation > 64, got {}",
        alice["generation"]
    );

    // Even after 70+ catch-up turns, alice can still be woken for real work!
    swarm.post(None, "@alice final work turn").unwrap();
    assert_eq!(swarm.binding.ready_members().unwrap(), ["alice"]);
    swarm.binding.reserve("alice", "alice-work-final").unwrap();
    swarm
        .binding
        .record_write("alice-work-final", "alice.txt")
        .unwrap();
    swarm
        .binding
        .member_done("alice-work-final", Some("cp-final".into()), None)
        .unwrap();
}

#[test]
fn last_wake_slot_preserves_pending_retry_at_and_suppresses_stall() {
    let swarm = Swarm::new(
        &["alice", "bob"],
        RateLimitConfig {
            window_secs: 3,
            member_posts_per_window: 20,
            run_posts_per_window: 20,
            broadcast_recipients_per_window: 20,
            wakes_per_window: 1,
        },
    );
    swarm.post(None, "@alice @bob run both").unwrap();
    assert_eq!(swarm.binding.ready_members().unwrap(), ["alice"]);
    swarm.binding.reserve("alice", "alice-slot1").unwrap();
    // Even after alice consumes the last wake slot, bob remains cooldown-blocked,
    // so pending_wake_retry_at stays Some and stall detector suppresses false stalls.
    assert!(swarm.binding.pending_wake_retry_at().unwrap().is_some());
    assert_eq!(
        swarm.binding.pending_cooldown_member().unwrap().as_deref(),
        Some("bob")
    );
    assert!(swarm.binding.stalled(&|_| false).unwrap().is_none());
}

#[test]
fn record_work_and_channel_mutation_clear_catchup_eligible() {
    let swarm = Swarm::new(
        &["alice", "bob"],
        RateLimitConfig {
            window_secs: 60,
            member_posts_per_window: 500,
            run_posts_per_window: 500,
            broadcast_recipients_per_window: 500,
            wakes_per_window: 500,
        },
    );
    for i in 1..=30 {
        swarm
            .post_with_id(None, &format!("rw-{i}"), &format!("note {i}"))
            .unwrap();
    }
    swarm.post_with_id(None, "rw-call", "@alice work").unwrap();

    // 1. Calling record_work during a read-advancing turn prevents catchup exemption.
    swarm.binding.reserve("alice", "alice-rw1").unwrap();
    swarm.binding.unread_page("alice-rw1").unwrap();
    swarm.binding.record_work("alice-rw1").unwrap();
    swarm
        .binding
        .member_done("alice-rw1", Some("cp-rw1".into()), None)
        .unwrap();
    let alice = &swarm.run()["members"]["alice"];
    assert_eq!(alice["catchup_wakes"].as_u64().unwrap_or(0), 0);

    // 2. Calling clear_catchup / mutating channels also disqualifies catchup exemption.
    swarm.binding.reserve("alice", "alice-rw2").unwrap();
    swarm.binding.unread_page("alice-rw2").unwrap();
    swarm
        .binding
        .board(
            Some("alice-rw2"),
            "swarm_channel",
            &json!({"action": "create", "name": "side", "topic": "side work"}),
            &call("ch-create"),
        )
        .unwrap();
    swarm
        .binding
        .member_done("alice-rw2", Some("cp-rw2".into()), None)
        .unwrap();
    let alice_after = &swarm.run()["members"]["alice"];
    assert_eq!(alice_after["catchup_wakes"].as_u64().unwrap_or(0), 0);
}

#[test]
fn multi_workspace_rate_limits_do_not_bleed_across_workspaces() {
    // Workspace A: strict 1-post, 1-wake limit.
    let swarm_a = Swarm::new(
        &["alice", "bob"],
        RateLimitConfig {
            window_secs: 60,
            member_posts_per_window: 1,
            run_posts_per_window: 1,
            broadcast_recipients_per_window: 1,
            wakes_per_window: 1,
        },
    );
    // Workspace B installed AFTER A inside the same process: permissive 50-limit.
    let swarm_b = Swarm::new(
        &["alice", "bob"],
        RateLimitConfig {
            window_secs: 60,
            member_posts_per_window: 50,
            run_posts_per_window: 50,
            broadcast_recipients_per_window: 50,
            wakes_per_window: 50,
        },
    );
    // Exercise Workspace A first without Scope, then Workspace B without Scope: neither bleeds.
    swarm_a.post(None, "@alice a1").unwrap();
    assert!(swarm_a.post(None, "a2-blocked").is_err());
    swarm_b.post(None, "@alice b1").unwrap();
    swarm_b.post(None, "@bob b2").unwrap();
    assert_eq!(swarm_b.binding.ready_members().unwrap(), ["alice", "bob"]);
    let status_b = swarm_b.store.collaborate(Mode::Swarm, "status").unwrap();
    assert!(
        !status_b.message.contains("Scheduled wait"),
        "{}",
        status_b.message
    );
}

#[test]
fn stalled_and_finish_use_workspace_rate_limits_in_stall_hints() {
    let swarm = Swarm::new(
        &["alice"],
        RateLimitConfig {
            window_secs: 60,
            member_posts_per_window: 10,
            run_posts_per_window: 10,
            broadcast_recipients_per_window: 10,
            wakes_per_window: 1,
        },
    );
    // Exhaust alice's 1-wake budget, then post a second mention that puts alice in cooldown.
    swarm.post(None, "@alice step 1").unwrap();
    swarm.binding.reserve("alice", "alice-1").unwrap();
    swarm
        .binding
        .member_done("alice-1", Some("cp-1".into()), None)
        .unwrap();
    swarm.post(None, "@alice step 2").unwrap();

    // Wake cooldown suppresses Binding::stalled (`stalls_in` sees workspace cooldown).
    assert!(swarm.binding.stalled(&|_| false).unwrap().is_none());

    // `finish` (`check_finish_in` -> `check_settled_in`) must thread workspace root so
    // it does not falsely claim alice is "Ready to start with the next turn" while cooled down.
    let err = swarm
        .binding
        .manage("finish", &json!({"action": "finish"}), &StdFsBackend)
        .unwrap_err();
    assert!(!err.contains("Ready to start with the next turn"), "{err}");
}
