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

struct CodexServer {
    base_url: String,
    headers: std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>>,
    requests: std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

fn read_codex_request(socket: &mut std::net::TcpStream) -> Option<Value> {
    use std::io::{ErrorKind, Read};
    socket.set_nonblocking(false).unwrap();
    socket
        .set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .unwrap();
    let mut bytes = Vec::new();
    let (start, length) = loop {
        let mut buffer = [0_u8; 4096];
        let size = match socket.read(&mut buffer) {
            Ok(0) if bytes.is_empty() => return None,
            Ok(size) => {
                assert_ne!(size, 0, "codex fixture request ended before headers");
                size
            }
            Err(err)
                if bytes.is_empty()
                    && matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
            {
                return None;
            }
            Err(err) => panic!("codex fixture request read: {err}"),
        };
        bytes.extend_from_slice(&buffer[..size]);
        if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            let header = String::from_utf8(bytes[..end].to_vec()).unwrap();
            let length = header
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length: ")
                        .map(|value| value.parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            break (end + 4, length);
        }
    };
    while bytes.len() < start + length {
        let mut buffer = [0_u8; 4096];
        let size = socket.read(&mut buffer).unwrap();
        assert_ne!(size, 0, "codex fixture request body truncated");
        bytes.extend_from_slice(&buffer[..size]);
    }
    Some(serde_json::from_slice(&bytes[start..start + length]).unwrap())
}

fn next_codex_batch_call(req: &Value) -> Option<Value> {
    let input_items = req["input"].as_array().map_or(&[][..], Vec::as_slice);
    let last_user_idx = input_items
        .iter()
        .rposition(|item| item["role"] == "user")
        .unwrap_or(0);
    let completed_ids: std::collections::HashSet<&str> = input_items[last_user_idx..]
        .iter()
        .filter(|item| item["type"] == "function_call_output")
        .filter_map(|item| item["call_id"].as_str())
        .collect();
    input_items.iter().rev().find_map(|item| {
        if item["role"] != "user" {
            return None;
        }
        let texts: Vec<&str> = match &item["content"] {
            Value::String(s) => vec![s.as_str()],
            Value::Array(parts) => parts.iter().filter_map(|p| p["text"].as_str()).collect(),
            _ => Vec::new(),
        };
        texts.into_iter().rev().find_map(|text| {
            let (_, rest) = text.split_once("TOOL_BATCH:")?;
            let val: Value = serde_json::Deserializer::from_str(rest)
                .into_iter::<Value>()
                .next()?
                .ok()?;
            let path = val.get("calls_path")?.as_str()?;
            let calls: Vec<Value> =
                serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
            calls
                .into_iter()
                .find(|c| !completed_ids.contains(c["id"].as_str().unwrap_or_default()))
        })
    })
}

fn codex_sse_body(req: &Value) -> String {
    if let Some(call) = next_codex_batch_call(req) {
        let call_id = call["id"].as_str().unwrap();
        let name = call["name"].as_str().unwrap();
        let args = call["input"].to_string();
        format!(
            "event: response.created\ndata: {{\"id\":\"codex_tc\",\"model\":\"gpt-5-codex\"}}\n\n\
             event: response.output_item.added\ndata: {{\"output_index\":0,\"item\":{{\"type\":\"function_call\",\"call_id\":{},\"name\":{}}}}}\n\n\
             event: response.function_call_arguments.delta\ndata: {{\"output_index\":0,\"delta\":{}}}\n\n\
             event: response.function_call_arguments.done\ndata: {{\"output_index\":0}}\n\n\
             event: response.completed\ndata: {{\"response\":{{\"usage\":{{\"input_tokens\":1,\"output_tokens\":1}}}}}}\n\n",
            json!(call_id),
            json!(name),
            json!(args),
        )
    } else {
        concat!(
            "event: response.created\ndata: {\"id\":\"codex_1\",\"model\":\"gpt-5-codex\"}\n\n",
            "event: response.content_part.added\ndata: {\"output_index\":0}\n\n",
            "event: response.output_text.delta\ndata: {\"delta\":\"codex ok\"}\n\n",
            "event: response.output_text.done\ndata: {}\n\n",
            "event: response.completed\ndata: {\"response\":{\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n",
        )
        .to_owned()
    }
}

impl CodexServer {
    fn start() -> Self {
        use std::fmt::Write as _;
        use std::io::Write;
        use std::net::TcpListener;
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc, Mutex,
        };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        let headers = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let requests = Arc::new(Mutex::new(Vec::<Value>::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let headers_ref = Arc::clone(&headers);
        let requests_ref = Arc::clone(&requests);
        let running = Arc::clone(&stop);
        let worker = std::thread::spawn(move || {
            while !running.load(Ordering::Relaxed) {
                let mut socket = match listener.accept() {
                    Ok((socket, _)) => socket,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                        continue;
                    }
                    Err(error) => panic!("codex fixture accept: {error}"),
                };
                let Some(req) = read_codex_request(&mut socket) else {
                    continue;
                };
                requests_ref.lock().unwrap().push(req.clone());
                let sse = codex_sse_body(&req);
                let mut extra = String::new();
                if req["model"].as_str() == Some("gpt-5-codex") {
                    for (name, value) in headers_ref.lock().unwrap().iter() {
                        let _ = write!(extra, "{name}: {value}\r\n");
                    }
                }
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                    sse.len()
                );
                let _ = socket.write_all(response.as_bytes());
            }
        });
        Self {
            base_url,
            headers,
            requests,
            stop,
            worker: Some(worker),
        }
    }

    fn set_headers(&self, next: Vec<(&str, &str)>) {
        *self.headers.lock().unwrap() = next
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect();
    }

    fn requests(&self) -> Vec<Value> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for CodexServer {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            if std::thread::panicking() {
                let _ = worker.join();
            } else {
                worker.join().unwrap();
            }
        }
    }
}

fn add_codex_model(env: &TestEnv, base_url: &str) {
    let path = env.config_home().join("sudocode.json");
    let mut config: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    if !config["auth_modes"]["subscription"].is_object() {
        config["auth_modes"]["subscription"] = json!({});
    }
    config["auth_modes"]["subscription"]["codex"] = json!({
        "baseUrl": base_url,
        "token": "test-codex-token"
    });
    for (alias, wire) in [
        ("gpt-5-codex", "gpt-5-codex"),
        ("gpt-5-codex-fresh", "gpt-5-codex-fresh"),
        ("gpt-5-codex-coord", "gpt-5-codex-coord"),
    ] {
        config["models"][alias] = json!({
            "alias": alias,
            "name": alias,
            "input": ["text"],
            "providers": {
                "subscription": {
                    "provider": "codex",
                    "model": wire,
                    "api": "openai-responses"
                }
            }
        });
    }
    std::fs::write(&path, config.to_string()).unwrap();
}

#[test]
fn codex_quota_warning_appears_in_status_and_member_start_prompt() {
    let env = TestEnv::new_mock("codex-quota-warning");
    let codex = CodexServer::start();
    add_codex_model(&env, &codex.base_url);
    let mut cli = env.spawn_binary_with_env(
        &env.binary_path(),
        &[
            "--auth",
            "subscription",
            "--model",
            "gpt-5-codex-coord",
            "--permission-mode",
            "danger-full-access",
        ],
        &[
            ("SUDOCODE_EXPERIMENT_TEAMWORK", "1"),
            ("SUDOCODE_EXPERIMENT_SWARM", "1"),
        ],
    );
    cli.set_default_timeout(env.timeout());
    cli.resize(50, 400).unwrap();
    common::expect_input_line_cleared(&cli, env.timeout(), "ready");
    let mut team = Team::attach(env, cli, "swarm");
    team.turn(&format!("/swarm {START}"));

    team.call(
        &json!({"action": "add", "name": "plain", "brief": REPORT, "model": "gpt-5-codex-fresh"}),
        "Sub-agent worker plain: completed",
    );
    team.cli.send("/swarm status\r").unwrap();
    team.expect(
        r"plain \(worker\) waiting [^\r\n]* · quota unknown",
        "unknown quota in status",
    );
    let screen = team.cli.render(common::screen_contents);
    assert!(!screen.contains("quota warning"), "{screen}");

    let member_requests = |model: &str| -> Vec<Value> {
        codex
            .requests()
            .into_iter()
            .filter(|req| req["model"] == model)
            .collect()
    };

    codex.set_headers(vec![
        ("x-codex-primary-used-percent", "85"),
        ("x-codex-credits-balance", "15"),
    ]);
    team.call(
        &json!({"action": "add", "name": "codex1", "brief": "first codex task", "model": "gpt-5-codex"}),
        "Sub-agent worker codex1: completed",
    );
    assert!(!member_requests("gpt-5-codex")[0]["input"]
        .to_string()
        .contains("Quota warning"));
    team.cli.send("/swarm status\r").unwrap();
    team.expect(
        r"codex1 \(worker\) waiting [^\r\n]* · quota used 85%, remaining 15 credits",
        "85% quota in status without warning",
    );
    let screen = team.cli.render(common::screen_contents);
    assert!(!screen.contains("quota warning"), "{screen}");

    codex.set_headers(vec![
        ("x-codex-primary-used-percent", "92"),
        ("x-codex-credits-balance", "4"),
    ]);
    team.call(
        &json!({"action": "add", "name": "codex2", "brief": "second codex task", "model": "gpt-5-codex"}),
        "Sub-agent worker codex2: completed",
    );
    assert!(!member_requests("gpt-5-codex")[1]["input"]
        .to_string()
        .contains("Quota warning"));
    team.cli.send("/swarm status\r").unwrap();
    team.expect(
        r"codex2 \(worker\) waiting [^\r\n]* · quota warning: used 92%, remaining 4 credits \(>= 90% used\)",
        "92% warning in status",
    );

    team.call(
        &json!({"action": "add", "name": "codex3", "brief": "third codex task", "model": "gpt-5-codex"}),
        "Sub-agent worker codex3: completed",
    );
    let req3_input = member_requests("gpt-5-codex")[2]["input"].to_string();
    assert!(
        req3_input.contains("Quota warning for model gpt-5-codex (used 92%, remaining 4 credits)"),
        "{req3_input}"
    );
    exit(team.cli);
}

fn write_script(path: &std::path::Path, calls: &Value) {
    let next = path.with_extension("next");
    std::fs::write(&next, calls.to_string()).unwrap();
    std::fs::rename(&next, path).unwrap();
}

fn assert_paused_builder_state(team: &Team, cp1: &str) -> String {
    let builder = team.member("builder");
    assert_eq!(builder["status"], "paused", "{builder:#}");
    assert_eq!(builder["generation"], 2, "{builder:#}");
    assert_eq!(builder["checkpoint"], cp1, "{builder:#}");
    assert!(builder["pending"].as_u64().is_some(), "{builder:#}");
    assert_eq!(
        builder["pause"],
        json!({"cause": "quota", "model": MODEL, "usage": {"used": null, "remaining": null}})
    );
    let run = team.run();
    let reqs = run["requests"]["list"].as_array().unwrap();
    assert_eq!(reqs.len(), 1, "{reqs:#?}");
    assert_eq!(reqs[0]["entries"].as_array().unwrap().len(), 1, "{reqs:#?}");
    format!("R{}", reqs[0]["number"].as_u64().unwrap())
}

fn gate_command(root: &std::path::Path, name: &str) -> String {
    format!(
        "touch '{}'; until [ -e '{}' ]; do sleep 0.05; done",
        root.join(format!("at-{name}")).display(),
        root.join(format!("go-{name}")).display()
    )
}

fn release_after_gate(team: &Team, coord_script: &std::path::Path, name: &str) {
    let at = team.env.workspace_root().join(format!("at-{name}"));
    let deadline = std::time::Instant::now() + team.env.timeout();
    while !at.exists() {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    write_script(coord_script, &json!([]));
    std::fs::write(team.env.workspace_root().join(format!("go-{name}")), "").unwrap();
}

fn assert_refused_returns(team: &mut Team, coord_script: &std::path::Path, prompt: &str) {
    for (id, extra) in [("ret-1", None), ("ret-2", Some("claude-sonnet"))] {
        let mut input = json!({"action": "return", "name": "builder", "reason": "go on", "scope": ["part.txt"]});
        if let Some(model) = extra {
            input["model"] = json!(model);
        }
        write_script(
            coord_script,
            &json!([{"id": id, "name": "swarm", "input": input}]),
        );
        team.turn(prompt);
        write_script(coord_script, &json!([]));
        team.expect("is used up", "return refused without confirmation");
    }
}

fn assert_returned_once(team: &Team, asked_before_return: usize) {
    let after = team.member("builder");
    let run_after = team.run();
    assert_eq!(after["generation"], 3, "{run_after:#}");
    assert_eq!(after["status"], "waiting", "{after:#}");
    assert_eq!(after["model"], "claude-opus", "{after:#}");
    assert!(after["pending"].is_null(), "{after:#}");
    assert_eq!(after["model_switch"]["to"], FALLBACK, "{after:#}");
    let replies: Vec<_> = run_after["requests"]["list"][0]["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["kind"] == "reply")
        .collect();
    assert_eq!(replies.len(), 1, "{run_after:#}");

    let return_bodies: Vec<Value> = team
        .env
        .captured_message_bodies()
        .split_off(asked_before_return)
        .into_iter()
        .map(|body| serde_json::from_str::<Value>(&body).unwrap())
        .filter(|body| body["model"] == FALLBACK)
        .collect();
    assert_ne!(return_bodies, [] as [Value; 0]);
    assert!(
        return_bodies[0]["messages"].as_array().unwrap().len() > 2,
        "expected inherited checkpoint messages in returned request: {:#}",
        return_bodies[0]
    );
}

#[test]
fn exhaustion_after_reading_request_preserves_state_and_return_with_model_processes_once() {
    let env = TestEnv::new_mock("quota-return-model");
    let quota = Quota::new(&env);
    let script_path = env.workspace_root().join("builder-script.json");
    write_script(&script_path, &json!([write("half")]));
    let first_work = quota.brief(&env.prompt(
        &format!("TOOL_BATCH:{}", json!({"calls_path": script_path})),
        "tool_concurrency",
    ));
    let coord_script = env.workspace_root().join("coord-script.json");
    let mut team = start(env, "swarm");
    team.call(
        &json!({"action": "add", "name": "builder", "brief": first_work, "model": "claude-sonnet"}),
        "Sub-agent worker builder: completed",
    );
    team.wait_for_status("builder", "waiting");
    let cp1 = team.member("builder")["checkpoint"]
        .as_str()
        .unwrap()
        .to_owned();

    let root = team.env.workspace_root().to_path_buf();
    write_script(
        &script_path,
        &json!([
            {"id": "pend", "name": "handoff", "input": {"action": "pending"}},
            {"id": "wait-pause", "name": "bash", "input": {"command": gate_command(&root, "pause")}},
            quota.use_up()
        ]),
    );
    write_script(
        &coord_script,
        &json!([
            {"id": "ask", "name": "handoff", "input": {
                "action": "request", "to": "builder", "text": "Finish whole"
            }},
            {"id": "mention", "name": "swarm_post_message", "input": {
                "text": "@builder check pending request"
            }}
        ]),
    );
    let ask_and_mention = team.env.prompt(
        &format!("TOOL_BATCH:{}", json!({"calls_path": coord_script})),
        "tool_concurrency",
    );
    team.turn(&ask_and_mention);
    release_after_gate(&team, &coord_script, "pause");
    team.expect("Sub-agent worker builder: paused", "paused before reply");
    let req_id = assert_paused_builder_state(&team, &cp1);

    // Return without /swarm resume or new model is refused, as is returning on the exhausted model.
    assert_refused_returns(&mut team, &coord_script, &ask_and_mention);

    write_script(
        &script_path,
        &json!([
            {"id": "wait-return", "name": "bash", "input": {"command": gate_command(&root, "return")}},
            {"id": "reply", "name": "handoff", "input": {
                "action": "reply", "request_id": req_id, "revision": 1, "text": "completed once"
            }},
            write("whole")
        ]),
    );
    let asked_before_return = team.env.model_request_count();
    let return_reason = team.env.prompt(
        &format!(
            "Finish on opus TOOL_BATCH:{}",
            json!({"calls_path": script_path})
        ),
        "tool_concurrency",
    );
    write_script(
        &coord_script,
        &json!([{
            "id": "ret-3", "name": "swarm",
            "input": {"action": "return", "name": "builder", "reason": return_reason, "scope": ["part.txt"], "model": "claude-opus"}
        }]),
    );
    team.turn(&ask_and_mention);
    release_after_gate(&team, &coord_script, "return");
    team.expect(
        "Sub-agent return worker builder: completed",
        "returned with opus",
    );
    team.wait_for_status("builder", "waiting");
    assert_returned_once(&team, asked_before_return);
    exit(team.cli);
}

#[test]
fn inherited_model_return_refused_without_resume_or_model_switch() {
    let env = TestEnv::new_mock("quota-return-inherited");
    let quota = Quota::new(&env);
    let calls = json!([write("half"), quota.use_up()]);
    let brief = quota.brief(&env.tool_batch_prompt(&calls));
    let mut team = start(env, "swarm");
    team.submit(&json!({"action": "add", "name": "builder", "brief": brief}));
    team.expect("Sub-agent worker builder: paused", "end");

    // Inherited Coordinator model is MODEL, which is exhausted: return must refuse.
    team.call(
        &json!({"action": "return", "name": "builder", "reason": "go on", "scope": ["part.txt"]}),
        "is used up",
    );

    // Switching via action=model away from the exhausted model lets return proceed without /swarm resume.
    team.call(
        &json!({"action": "model", "name": "builder", "model": "claude-opus"}),
        "from its return, in the same session",
    );
    let redo = team.env.tool_batch_prompt(&json!([write("whole")]));
    team.call(
        &json!({"action": "return", "name": "builder", "reason": redo, "scope": ["part.txt"]}),
        "Sub-agent return worker builder: completed",
    );
    assert_eq!(team.member("builder")["status"], "waiting");
    exit(team.cli);
}
