//! A member whose model has no quota left is paused or moves to the fallback
//! model that the user configured. Ordinary rate limiting only delays it.
#[path = "support/acp_pty.rs"]
mod acp_pty;
mod common;
#[path = "support/team.rs"]
mod team;

use common::TestEnv;
use serde_json::{json, Value};
use std::path::PathBuf;
use team::{exit, Team, APPROVE};

const START: &str = "PARITY_SCENARIO:single_turn_text start";
const REPORT: &str = "PARITY_SCENARIO:single_turn_text report";
const MODEL: &str = "claude-sonnet-4-6";
const FALLBACK: &str = "claude-opus-4-6";
const PRIMARY: &str = "claude-haiku-4-5-20251213";
const NO_AMOUNTS: &str = "used unknown, remaining unknown";

/// Which models have quota. A command of a member can use it up.
struct Quota {
    now: PathBuf,
    exhausted: PathBuf,
}

impl Quota {
    fn new(env: &TestEnv) -> Self {
        let root = env.workspace_root();
        let quota = Self {
            now: root.join("model-errors.json"),
            exhausted: root.join("exhausted.json"),
        };
        // The documented answer to a reached spend cap. Its status and type are
        // those of ordinary rate limiting, and its text says nothing.
        let error = json!({
            "status": "429 Too Many Requests",
            "body": {"type": "error", "error": {
                "type": "rate_limit_error",
                "message": "Request refused.",
                "details": {"error_code": "enforced_spend_limit_reached"}
            }}
        });
        std::fs::write(&quota.exhausted, json!({ (MODEL): error }).to_string()).unwrap();
        quota.renew();
        quota
    }

    fn renew(&self) {
        std::fs::write(&self.now, "{}").unwrap();
    }

    fn exhaust(&self) {
        std::fs::copy(&self.exhausted, &self.now).unwrap();
    }

    /// A tool call after which the model has no quota left.
    fn use_up(&self) -> Value {
        let (from, to) = (self.exhausted.display(), self.now.display());
        json!({"id": "use-up", "name": "bash", "input": {"command": format!("cp '{from}' '{to}'")}})
    }

    fn brief(&self, brief: &str) -> String {
        format!("MODEL_ERRORS_FILE:{} {brief}", json!(self.now))
    }
}

/// The requests that a prompt with `Quota::brief` started, in order.
fn requests(env: &TestEnv) -> Vec<Value> {
    let bodies = env.captured_message_bodies();
    let requests = bodies
        .iter()
        .map(|body| serde_json::from_str::<Value>(body).unwrap());
    requests
        .filter(|request| {
            let first = request["messages"][0].to_string();
            first.contains("MODEL_ERRORS_FILE:")
        })
        .collect()
}

/// The models that these requests asked.
fn asked(env: &TestEnv) -> Vec<String> {
    let model = |request: &Value| request["model"].as_str().unwrap().to_owned();
    requests(env).iter().map(model).collect()
}

fn write(content: &str) -> Value {
    json!({"id": content, "name": "write_file", "input": {"path": "part.txt", "content": content}})
}

/// Start a run in a terminal that is wide enough for a status line.
fn start(env: TestEnv, tool: &'static str) -> Team {
    let mut team = Team::start(env, tool, START);
    team.cli.resize(50, 400).unwrap();
    team
}

fn settings(env: &TestEnv) {
    fallbacks(env, &["claude-opus"]);
}

fn fallbacks(env: &TestEnv, models: &[&str]) {
    let fallbacks = json!({"providerFallbacks": {
        "primary": "claude-haiku", "fallbacks": models
    }});
    std::fs::write(
        env.config_home().join("settings.json"),
        fallbacks.to_string(),
    )
    .unwrap();
}

#[test]
fn an_exhausted_quota_pauses_a_worker_until_it_is_returned() {
    let env = TestEnv::new_mock("member-quota");
    let quota = Quota::new(&env);
    let calls = json!([write("half"), quota.use_up()]);
    let brief = quota.brief(&env.tool_batch_prompt(&calls));
    let mut team = start(env, "swarm");
    team.submit(&json!({"action": "add", "name": "builder", "brief": brief, "required": false}));
    team.expect(
        &format!("The worker builder is paused and keeps its files: the quota of model {MODEL}"),
        "event",
    );
    team.expect("Sub-agent worker builder: paused", "end");
    // The notice above gave the reason, so only the step follows.
    team.expect(
        r"nobody is at work · The worker builder is paused\. The next step is for coordinator: return builder once it can go on\. Use",
        "stall",
    );

    // The refused request was not repeated.
    assert_eq!(asked(&team.env), [MODEL, MODEL]);
    let member = team.member("builder");
    assert_eq!(
        member["pause"],
        json!({"cause": "quota", "model": MODEL, "usage": {"used": null, "remaining": null}})
    );
    team.cli.send("/swarm status\r").unwrap();
    team.expect("holds its files until returned or killed", "status");
    team.expect(
        &format!("the quota of model {MODEL} is exhausted"),
        "reason",
    );
    team.expect(NO_AMOUNTS, "amounts");

    // The coordinator learns what the user's resume means.
    team.turn("/swarm resume");
    let bodies = team.env.captured_message_bodies();
    let reminder = bodies.last().unwrap();
    for part in [
        "When the user sends /swarm resume",
        "That counts as the confirmation.",
        "with every file it still has to change",
        "A worker gets the named model with action model before you return it",
        "that only helps members without a chosen model of their own",
    ] {
        assert!(reminder.contains(part), "{part}: {reminder}");
    }

    // An optional member that is paused still blocks the end of the run.
    team.finish("Unverified work. The worker builder is paused and keeps its files");
    let check = team.runs("grep -q whole part.txt");
    team.submit(&json!({"action": "add", "name": "verify", "role": "verifier", "brief": check}));
    team.wait_for_status("verify", "queued");

    quota.renew();
    let redo = team.env.tool_batch_prompt(&json!([
        {"id": "look", "name": "read_file", "input": {"path": "part.txt"}},
        write("whole")
    ]));
    team.submit(
        &json!({"action": "return", "name": "builder", "reason": redo, "scope": ["part.txt"]}),
    );
    team.expect(
        "Sub-agent verifier verify: completed",
        "check after the return",
    );
    let member = team.member("builder");
    assert_eq!(member["status"], "waiting", "{member:#}");
    assert!(member.get("pause").is_none(), "{member:#}");
    team.finish("/swarm Verified");
    exit(team.cli);
}

/// Neither a call nor the result of another member starts it.
#[test]
fn a_paused_worker_waits_for_its_return() {
    let env = TestEnv::new_mock("member-quota-calls");
    let quota = Quota::new(&env);
    // Its session cannot be saved either. That makes the pause no failure.
    let block =
        r#"for job in .sudocode-agents/*.json; do mkdir "${job%.json}.session.jsonl"; done"#;
    let calls = json!([
        {"id": "block", "name": "bash", "input": {"command": block}},
        quota.use_up()
    ]);
    let brief = quota.brief(&env.tool_batch_prompt(&calls));
    let mut team = start(env, "swarm");
    team.submit(&json!({"action": "add", "name": "builder", "brief": brief}));
    team.expect("Sub-agent worker builder: paused", "end");
    team.submit(
        &json!({"action": "add", "name": "after", "brief": REPORT, "depends_on": ["builder"]}),
    );
    team.wait_for_status("after", "queued");

    quota.renew();
    let post = json!([{
        "id": "post", "name": "swarm_post_message", "input": {"text": "@builder go on"}
    }]);
    let brief = team.env.tool_batch_prompt(&post);
    team.add("caller", "worker", &brief, "completed");
    let bodies = team.env.captured_message_bodies().concat();
    let receipt = format!("It is paused (the quota of model {MODEL}");
    assert!(bodies.contains(&receipt), "{bodies}");
    team.cli.send("/swarm status\r").unwrap();
    team.expect("It waits for builder, which is paused", "status");
    let builder = team.member("builder");
    assert_eq!(builder["status"], "paused", "{builder:#}");
    assert_eq!(builder["generation"], 1, "{builder:#}");
    assert_eq!(team.member("after")["generation"], 0);
    assert_eq!(asked(&team.env), [MODEL, MODEL]);
    exit(team.cli);
}

#[test]
fn a_paused_check_can_run_again_or_be_retired() {
    let env = TestEnv::new_mock("member-quota-check");
    let quota = Quota::new(&env);
    let mut team = start(env, "teamwork");
    let work = team.env.tool_batch_prompt(&json!([write("whole")]));
    team.add("builder", "worker", &work, "completed");

    quota.exhaust();
    let review = json!({
        "action": "add", "name": "review", "role": "reviewer", "brief": quota.brief(APPROVE)
    });
    team.submit(&review);
    team.wait_for_status("review", "paused");
    let brief = quota.brief(&team.runs("grep -q whole part.txt"));
    team.submit(&json!({"action": "add", "name": "verify", "role": "verifier", "brief": brief}));
    team.wait_for_status("verify", "paused");
    team.finish("Unverified work. The reviewer review is paused");

    // Nothing was checked, so neither pause is an earlier attempt of its check.
    quota.renew();
    team.call(&review, "Sub-agent reviewer review: completed");
    let run = team.run();
    assert!(run.get("prior_checks").is_none(), "{run:#}");
    team.finish("Unverified work. The verifier verify is paused");
    team.call(
        &json!({"action": "kill", "name": "verify"}),
        "Retired member",
    );
    // An ordinary failure is one, and its check cannot be retired.
    team.add("verify-again", "verifier", REPORT, "completed");
    let brief = team.runs("grep -q whole part.txt");
    team.add("verify-again", "verifier", &brief, "completed");
    let run = team.run();
    assert_eq!(run["prior_checks"][0][0], "verify-again", "{run:#}");
    team.finish("/teamwork Verified");
    exit(team.cli);
}

#[test]
fn a_pause_does_not_answer_what_a_check_found() {
    let env = TestEnv::new_mock("member-quota-findings");
    let quota = Quota::new(&env);
    let mut team = start(env, "teamwork");
    let work = team.env.tool_batch_prompt(&json!([write("whole")]));
    team.add("builder", "worker", &work, "completed");

    let verify = team.runs("grep -q whole part.txt");
    let refusal = "Its findings are open, so it cannot be retired before they end";
    for (name, role, pass) in [
        ("review", "reviewer", APPROVE),
        ("verify", "verifier", verify.as_str()),
    ] {
        // This answer is no approval.
        team.add(name, role, REPORT, "completed");
        quota.exhaust();
        let retry = json!({
            "action": "add", "name": name, "role": role, "brief": quota.brief(pass)
        });
        team.submit(&retry);
        team.expect(refusal, "event");
        team.wait_for_status(name, "paused");
        let kill = json!({"action": "kill", "name": name});
        team.call(&kill, &format!("The {role} {name} is paused: "));
        assert_eq!(team.member(name)["status"], "paused");
        quota.renew();
        team.call(&retry, &format!("Sub-agent {role} {name}: completed"));
    }
    team.finish("/teamwork Verified");
    exit(team.cli);
}

#[test]
fn a_configured_fallback_model_takes_over_visibly() {
    let env = TestEnv::new_mock("member-quota-fallback");
    settings(&env);
    let quota = Quota::new(&env);
    let calls = json!([write("whole"), quota.use_up()]);
    let brief = quota.brief(&env.tool_batch_prompt(&calls));
    let mut team = start(env, "swarm");
    team.submit(&json!({"action": "add", "name": "builder", "brief": brief}));
    let switch = format!(r"model {MODEL} → {FALLBACK}: quota exhausted \({NO_AMOUNTS}\)");
    team.expect(&format!("Sub-agent worker builder · {switch}"), "event");
    team.expect("Sub-agent worker builder: completed", "work");

    // The member keeps the model it was given, not the primary fallback one.
    assert_eq!(asked(&team.env), [MODEL, MODEL, FALLBACK]);
    assert!(!team
        .env
        .captured_message_bodies()
        .iter()
        .any(|body| body.contains(PRIMARY)));
    let member = team.member("builder");
    assert_eq!(member["status"], "waiting", "{member:#}");
    assert_eq!(
        member["model_switch"],
        json!({"from": MODEL, "to": FALLBACK, "reason": {
            "kind": "quota_exhausted", "usage": {"used": null, "remaining": null}
        }})
    );
    team.cli.send("/swarm status\r").unwrap();
    team.expect(
        &format!(r"builder \(worker\) waiting [^\r\n]* · {switch}"),
        "status",
    );
    exit(team.cli);
}

/// Offer `MODEL` once more, on the account `provider` of the mock service.
fn add_model(env: &TestEnv, alias: &str, provider: &str, api: &str) {
    let path = env.config_home().join("sudocode.json");
    let mut config: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let accounts = &mut config["auth_modes"]["api-key"];
    if accounts.get(provider).is_none() {
        accounts[provider] = accounts["anthropic"].clone();
        accounts[provider]["apiKey"] = json!(format!("test-{provider}-key"));
    }
    config["models"][alias] = json!({
        "alias": alias, "name": alias, "input": ["text"],
        "providers": {"api-key": {"provider": provider, "model": MODEL, "api": api}}
    });
    std::fs::write(&path, config.to_string()).unwrap();
}

/// Two accounts on one endpoint have separate quotas, also for one model.
#[test]
fn a_second_account_on_the_same_endpoint_takes_over() {
    let env = TestEnv::new_mock("member-quota-accounts");
    fallbacks(&env, &["sonnet-second"]);
    add_model(&env, "sonnet-second", "second", "anthropic-messages");
    let quota = Quota::new(&env);
    let errors = std::fs::read_to_string(&quota.exhausted).unwrap();
    std::fs::write(
        &quota.now,
        errors.replace(MODEL, &format!("{MODEL} test-pty-key")),
    )
    .unwrap();

    let mut team = start(env, "swarm");
    team.submit(&json!({"action": "add", "name": "builder", "brief": quota.brief(REPORT)}));
    let (from, to) = (
        format!("{MODEL} (api-key/anthropic)"),
        format!("{MODEL} (api-key/second)"),
    );
    let shown = format!("model {from} → {to}: quota exhausted");
    let shown = shown.replace('(', r"\(").replace(')', r"\)");
    team.expect(&shown, "event");
    team.expect("Sub-agent worker builder: completed", "work");
    assert_eq!(asked(&team.env), [MODEL, MODEL]);
    let run = team.run();
    let switch = &run["members"]["builder"]["model_switch"];
    assert_eq!((&switch["from"], &switch["to"]), (&json!(from), &json!(to)));
    let screen = team.cli.render(common::screen_contents);
    for key in ["test-pty-key", "test-second-key"] {
        assert!(!screen.contains(key), "{screen}");
        assert!(!run.to_string().contains(key), "{run:#}");
    }
    exit(team.cli);
}

/// Ordinary rate limiting in a stream that already began.
fn busy() -> Value {
    json!({"status": "200 OK", "body": {
        "type": "error", "error": {"type": "rate_limit_error", "message": "Busy."}
    }})
}

#[test]
fn a_temporary_failure_borrows_the_fallback_model_visibly() {
    let env = TestEnv::new_mock("member-quota-temporary");
    settings(&env);
    let quota = Quota::new(&env);
    std::fs::write(&quota.now, json!({ (MODEL): busy() }).to_string()).unwrap();
    let renew = format!("echo '{{}}' > '{}'", quota.now.display());
    let calls = json!([{"id": "renew", "name": "bash", "input": {"command": renew}}]);
    let brief = quota.brief(&env.tool_batch_prompt(&calls));
    let mut team = start(env, "swarm");
    team.submit(&json!({"action": "add", "name": "builder", "brief": brief}));
    team.expect(
        &format!("model {MODEL} → {FALLBACK}: temporarily unavailable"),
        "event",
    );
    team.expect(
        &format!("model {FALLBACK} → {MODEL}: available again"),
        "return",
    );
    team.expect("Sub-agent worker builder: completed", "work");
    let asked = asked(&team.env);
    assert_eq!(asked.last().unwrap(), MODEL, "{asked:?}");
    assert_eq!(team.member("builder")["model_switch"]["to"], MODEL);
    exit(team.cli);
}

fn billing() -> Value {
    json!({"status": "402 Payment Required", "body": {
        "type": "error", "error": {"type": "billing_error", "message": "Request refused."}
    }})
}

#[test]
fn a_switch_names_the_models_that_answer() {
    for (error, reason) in [
        (busy(), "temporarily unavailable"),
        (billing(), "quota exhausted"),
    ] {
        let env = TestEnv::new_mock("member-quota-skipped");
        fallbacks(&env, &["claude-opus", "claude-haiku"]);
        let quota = Quota::new(&env);
        let errors = json!({ (MODEL): error, (FALLBACK): billing() });
        std::fs::write(&quota.now, errors.to_string()).unwrap();
        let brief = quota.brief(&env.tool_batch_prompt(&json!([write("whole")])));
        let mut team = start(env, "swarm");
        team.submit(&json!({"action": "add", "name": "builder", "brief": brief}));
        team.expect("Sub-agent worker builder: completed", "work");
        assert_only_switch(&team, &format!("model {MODEL} → {PRIMARY}: {reason}"));
        // The model without quota was not asked again for the second request.
        let asked = asked(&team.env);
        let count = |model| asked.iter().filter(|asked| *asked == model).count();
        assert_eq!((count(FALLBACK), count(PRIMARY)), (1, 2), "{asked:?}");
        exit(team.cli);
    }
}

fn assert_only_switch(team: &Team, expected: &str) {
    let screen = team.cli.render(common::screen_contents);
    let switches: Vec<_> = screen.lines().filter(|l| l.contains(" → ")).collect();
    assert!(
        matches!(switches[..], [one] if one.contains(expected)),
        "{screen}"
    );
}

/// The mock service knows no other wire format, so a request would fail.
#[test]
fn a_second_wire_format_of_one_account_is_no_other_model() {
    let env = TestEnv::new_mock("member-quota-wire");
    fallbacks(&env, &["sonnet-wire", "claude-opus"]);
    add_model(&env, "sonnet-wire", "anthropic", "openai-completions");
    let quota = Quota::new(&env);
    quota.exhaust();
    let mut team = start(env, "swarm");
    team.submit(&json!({"action": "add", "name": "builder", "brief": quota.brief(REPORT)}));
    team.expect("Sub-agent worker builder: completed", "work");
    assert_only_switch(
        &team,
        &format!("model {MODEL} → {FALLBACK}: quota exhausted"),
    );
    assert_eq!(asked(&team.env), [MODEL, FALLBACK]);
    exit(team.cli);
}

#[test]
fn a_fallback_without_quota_does_not_pause_a_member() {
    let env = TestEnv::new_mock("member-quota-no-fallback");
    settings(&env);
    let quota = Quota::new(&env);
    let errors = json!({ (MODEL): busy(), (FALLBACK): billing() });
    std::fs::write(&quota.now, errors.to_string()).unwrap();
    let brief = quota.brief(REPORT);
    let mut team = start(env, "swarm");
    team.submit(&json!({"action": "add", "name": "builder", "brief": brief}));
    team.expect("Sub-agent worker builder: failed", "end");
    let asked = asked(&team.env);
    let fallbacks = asked.iter().filter(|model| *model == FALLBACK);
    assert_eq!(fallbacks.count(), 1, "{asked:?}");
    // Its own model is only busy, so no quota has to come back first.
    let member = team.member("builder");
    assert_eq!(member["status"], "failed", "{member:#}");
    assert!(member.get("pause").is_none(), "{member:#}");
    exit(team.cli);
}

#[test]
fn every_acp_client_hears_of_a_model_switch() {
    let env = TestEnv::new_mock("member-quota-acp");
    settings(&env);
    let quota = Quota::new(&env);
    quota.exhaust();
    let brief = quota.brief(REPORT);
    let mut host = acp_pty::Host::with_options(&env, true, &[("SUDOCODE_EXPERIMENT_SWARM", "1")]);
    let add = env.tool_batch_prompt(&json!([{
        "id": "add", "name": "swarm", "input": {"action": "add", "name": "builder", "brief": brief}
    }]));
    let mut seen = String::new();
    for text in [&format!("/swarm {START}"), &add] {
        let session = host.session.clone();
        host.request(
            "session/prompt",
            &json!({"sessionId": session, "prompt": [{"type": "text", "text": text}]}),
        );
        seen.push_str(&host.last_read);
    }
    if !seen.contains("modelSwitch") {
        seen = host.expect_line(r#""modelSwitch":[^\r\n]*"#).unwrap();
    }
    let line = seen.lines().find(|line| line.contains("modelSwitch"));
    let update: Value = serde_json::from_str(line.unwrap().trim()).unwrap();
    let update = &update["params"]["update"];
    assert_eq!(update["sessionUpdate"], "session_info_update", "{update}");
    assert_eq!(
        update["_meta"]["sudocode"]["modelSwitch"],
        json!({"agent": "worker builder", "from": MODEL, "to": FALLBACK, "reason": {
            "kind": "quota_exhausted", "usage": {"used": null, "remaining": null}
        }})
    );
    host.close();
}

#[test]
fn an_acp_client_sees_a_paused_member_as_paused() {
    let env = TestEnv::new_mock("member-quota-acp-pause");
    let quota = Quota::new(&env);
    quota.exhaust();
    let brief = quota.brief(REPORT);
    let events = json!({"_meta": {"sudocode": {"subagentEvents": {"version": 1}}}});
    let swarm = [("SUDOCODE_EXPERIMENT_SWARM", "1")];
    let mut host = acp_pty::Host::with_client_capabilities(&env, true, &swarm, &events);
    let add = env.tool_batch_prompt(&json!([{
        "id": "add", "name": "swarm", "input": {"action": "add", "name": "builder", "brief": brief}
    }]));
    let mut seen = String::new();
    for text in [&format!("/swarm {START}"), &add] {
        let session = host.session.clone();
        host.request(
            "session/prompt",
            &json!({"sessionId": session, "prompt": [{"type": "text", "text": text}]}),
        );
        seen.push_str(&host.last_read);
    }
    for part in ["\"agentPaused\"", "\"phase\":\"finished\""] {
        if !seen.contains(part) {
            seen.push_str(&host.expect_line(&format!(r"{part}[^\r\n]*")).unwrap());
        }
    }
    let updates = seen
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line.trim()).ok())
        .map(|line| line["params"]["update"].clone());
    let (mut paused, mut finished) = (Vec::new(), Vec::new());
    for update in updates {
        let meta = &update["_meta"]["sudocode"];
        if let Some(reason) = meta["agentPaused"]["reason"].as_str() {
            assert_eq!(update["sessionUpdate"], "session_info_update", "{update}");
            paused.push(reason.to_owned());
        }
        let lifecycle = &meta["agentSpawn"]["lifecycle"];
        if lifecycle["phase"] == "finished" {
            finished.push(lifecycle["status"].clone());
        }
    }
    let expected = format!(
        "The worker builder is paused and keeps its files: the quota of model {MODEL} is exhausted"
    );
    assert!(
        matches!(&paused[..], [reason] if reason.starts_with(&expected)),
        "{paused:?}"
    );
    assert_eq!(finished, ["paused"]);
    host.close();
}

/// Nobody passes `--verbose` to learn that another model is paid for. The agent
/// and the summary of its answer are one job, so the user hears of it once.
#[test]
fn a_headless_agent_reports_its_switch_once() {
    headless_switch(None, "quota exhausted");
}

/// The summary asks the busy model again, which is no second switch.
#[test]
fn a_headless_agent_reports_a_busy_model_once() {
    headless_switch(Some(busy()), "temporarily unavailable");
}

/// `error` is what the model answers instead of having no quota left.
fn headless_switch(error: Option<Value>, reason: &str) {
    let env = TestEnv::new_mock("quota-headless");
    std::fs::write(
        env.config_home().join("settings.json"),
        json!({"providerFallbacks": {"fallbacks": ["claude-opus"]}}).to_string(),
    )
    .unwrap();
    let quota = Quota::new(&env);
    let exhausted = error.is_none();
    match error {
        Some(error) => std::fs::write(&quota.now, json!({ (MODEL): error }).to_string()).unwrap(),
        None => quota.exhaust(),
    }
    // The answer of the agent repeats this file, so its summary has a fixture.
    std::fs::write(
        env.workspace_root().join("fixture.txt"),
        quota.brief(REPORT),
    )
    .unwrap();
    let prompt = env.tool_batch_prompt(&json!([{"id": "spawn", "name": "agent_spawn", "input": {
        "description": "read", "subagent_type": "general-purpose", "model": "inherit",
        "run_in_background": false,
        "prompt": quota.brief("PARITY_SCENARIO:read_file_roundtrip")
    }}]));
    let mut cli = env.spawn_with_env_at_size(
        &[
            "--permission-mode",
            "danger-full-access",
            "--print",
            &prompt,
        ],
        &[("SUDOCODE_AGENT_SUMMARY_THRESHOLD_CHARS", "1")],
        50,
        400,
    );
    let code = cli.expect_eof().unwrap();
    let screen = cli.render(common::screen_contents);
    assert_eq!(code, 0, "{screen}");
    let switch = format!("model {MODEL} → {FALLBACK}: {reason}");
    assert_eq!(screen.matches(&switch).count(), 1, "{screen}");
    assert_eq!(screen.contains(NO_AMOUNTS), exhausted, "{screen}");
    let summary = requests(&env).pop().unwrap()["messages"][0].to_string();
    assert!(
        summary.contains("Summarize this agent's output"),
        "{summary}"
    );
    let asked = asked(&env);
    if exhausted {
        assert_eq!(asked, [MODEL, FALLBACK, FALLBACK, FALLBACK]);
    } else {
        // The fallback only helps out, so each request tries the model first.
        let last = asked.iter().rposition(|model| model == MODEL).unwrap();
        assert_eq!(asked[last + 1..], [FALLBACK], "{asked:?}");
    }
}

#[test]
fn a_conversation_without_quota_ends_its_turn_at_once() {
    let env = TestEnv::new_mock("quota-conversation");
    let quota = Quota::new(&env);
    quota.exhaust();
    let mut cli = team::spawn(&env, &[]);
    cli.resize(50, 400).unwrap();
    cli.send(&format!("{}\r", quota.brief(REPORT))).unwrap();
    let ended =
        |screen: &str| screen.contains("Request refused") && !screen.contains("Esc/Ctrl+C cancel");
    common::expect_screen(&cli, ended, env.timeout(), "the turn ended");
    assert_eq!(asked(&env), [MODEL]);
    // The session goes on once there is quota again.
    quota.renew();
    let before = common::turn_status_marker(&cli);
    cli.send(&format!("{REPORT}\r")).unwrap();
    common::expect_turn_complete_after(&cli, &before, env.timeout(), "after the renewal");
    assert_eq!(asked(&env), [MODEL, MODEL]);
    exit(cli);
}

#[test]
fn ordinary_rate_limiting_only_delays_a_member() {
    let env = TestEnv::new_mock("member-rate-limit");
    settings(&env);
    let mut team = start(env, "swarm");
    let brief = "PARITY_SCENARIO:retry_then_succeed hello";
    team.add("builder", "worker", brief, "completed");
    let member = team.member("builder");
    assert_eq!(member["status"], "waiting", "{member:#}");
    assert!(member.get("model_switch").is_none(), "{member:#}");
    exit(team.cli);
}
