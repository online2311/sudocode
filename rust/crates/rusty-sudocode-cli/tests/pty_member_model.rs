//! A member uses the model that the user chose for it, and nothing replaces that
//! model unless the user chooses again. Any other member uses the coordinator's.
mod common;
#[path = "support/team.rs"]
mod team;

use common::TestEnv;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use team::{exit, wait_for, Team, APPROVE};

const START: &str = "PARITY_SCENARIO:single_turn_text start";
const REPORT: &str = "PARITY_SCENARIO:single_turn_text report";
const SESSION: &str = "claude-sonnet-4-6";
/// The names of two other models, and what a request calls them.
const OPUS: (&str, &str) = ("claude-opus", "claude-opus-4-6");
const HAIKU: (&str, &str) = ("claude-haiku", "claude-haiku-4-5-20251213");

struct ReleaseOnDrop(PathBuf);

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::write(self.0.join("release"), "");
    }
}

/// Start a run in a terminal that is wide enough for a status line. The user has
/// configured both kinds of fallbacks, which no member with a chosen model uses.
fn start(name: &str, tool: &'static str) -> Team {
    let env = TestEnv::new_mock(name);
    let settings = json!({"providerFallbacks": {"primary": OPUS.0, "fallbacks": [OPUS.0]}});
    let path = env.config_home().join("settings.json");
    std::fs::write(path, settings.to_string()).unwrap();
    let mut team = Team::start(env, tool, START);
    team.cli.resize(50, 400).unwrap();
    team
}

/// The requests of the member whose brief contains `brief`, in order.
fn requests(team: &Team, brief: &str) -> Vec<Value> {
    let bodies = team.env.captured_message_bodies().into_iter();
    let bodies = bodies.map(|body| serde_json::from_str::<Value>(&body).unwrap());
    bodies
        .filter(|body| {
            let first = body["messages"][0].to_string();
            // The coordinator's own requests quote the brief in a tool call.
            first.contains(brief) && !first.contains("\\\"action\\\"")
        })
        .collect()
}

fn asked(team: &Team, brief: &str) -> Vec<String> {
    let model = |body: &Value| body["model"].as_str().unwrap().to_owned();
    requests(team, brief).iter().map(model).collect()
}

fn wait_generation(team: &Team, name: &str, generation: u64) {
    let deadline = std::time::Instant::now() + team.env.timeout();
    loop {
        let member = team.member(name);
        if member["generation"] == generation && member["status"] == "waiting" {
            return;
        }
        assert!(std::time::Instant::now() < deadline, "{member:#}");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// Continue the waiting worker `name` with the post of a new member.
fn call(team: &mut Team, name: &str, generation: u64) {
    let caller = format!("caller-{name}-{generation}");
    let text = format!("@{name} go on");
    let post = json!([{"id": caller, "name": "swarm_post_message", "input": {"text": text}}]);
    let brief = team.env.tool_batch_prompt(&post);
    team.add(&caller, "worker", &brief, "completed");
    wait_generation(team, name, generation);
}

/// What a refused call may not change.
fn state(team: &Team, name: &str) -> [Value; 4] {
    let member = team.member(name);
    ["model", "status", "generation", "agent_id"].map(|key| member[key].clone())
}

fn shows_model(team: &mut Team, name: &str, model: &str) {
    let tool = team.tool;
    team.cli.send(&format!("/{tool} status\r")).unwrap();
    team.expect(
        &format!(r"{name} \(\w+\) [^\r\n]* · model {model}(?: |\r|\n)"),
        "status",
    );
}

/// A file that names the models without quota.
struct Quota(PathBuf);

impl Quota {
    fn used_up(root: &Path, model: &str) -> Self {
        let quota = Self(root.join("model-errors.json"));
        quota.refuse(&[model], "402 Payment Required", "billing_error");
        quota
    }

    /// Answer these models with an error from now on.
    fn refuse(&self, models: &[&str], status: &str, kind: &str) {
        let error = json!({"status": status, "body": {
            "type": "error", "error": {"type": kind, "message": "Request refused."}
        }});
        let errors = models
            .iter()
            .map(|model| ((*model).to_owned(), error.clone()));
        let errors: serde_json::Map<_, _> = errors.collect();
        std::fs::write(&self.0, Value::from(errors).to_string()).unwrap();
    }

    fn renew(&self) {
        std::fs::write(&self.0, "{}").unwrap();
    }

    fn brief(&self, brief: &str) -> String {
        format!("MODEL_ERRORS_FILE:{} {brief}", json!(self.0))
    }
}

#[test]
fn a_member_inherits_the_present_model_unless_the_user_chose_one() {
    let mut team = start("member-model", "swarm");
    let (plain, picked) = (format!("{REPORT} plain"), format!("{REPORT} picked"));
    team.add("plain", "worker", &plain, "completed");
    team.call(
        &json!({"action": "add", "name": "picked", "brief": picked, "model": HAIKU.0}),
        "Sub-agent worker picked: completed",
    );
    shows_model(&mut team, "picked", HAIKU.0);
    shows_model(&mut team, "plain", SESSION);

    team.cli.send(&format!("/model {}\r", OPUS.0)).unwrap();
    team.expect("Model updated", "the session has another model");
    call(&mut team, "plain", 2);
    call(&mut team, "picked", 2);
    assert_eq!(asked(&team, &plain), [SESSION, OPUS.1]);
    assert_eq!(asked(&team, &picked), [HAIKU.1, HAIKU.1]);
    // The coordinator sees the same as the user.
    let look = json!([{"id": "look", "name": "swarm", "input": {"action": "status"}}]);
    let line = team.env.tool_batch_prompt(&look);
    team.cli.send(&format!("{line}\r")).unwrap();
    // The turn of an earlier result can end first.
    let deadline = std::time::Instant::now() + team.env.timeout();
    let result = loop {
        let mut bodies = team.env.captured_message_bodies().into_iter();
        if let Some(body) = bodies.find(|body| body.contains(r#""tool_use_id":"look""#)) {
            break body;
        }
        assert!(std::time::Instant::now() < deadline, "no status");
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    assert!(result.contains(&format!("· model {}", HAIKU.0)), "{result}");
    exit(team.cli);
}

#[test]
fn a_waiting_worker_gets_another_model_and_keeps_its_session() {
    let mut team = start("member-model-change", "swarm");
    let root = team.env.workspace_root().to_path_buf();
    let _release = ReleaseOnDrop(root.clone());
    let brief = format!("{REPORT} builder");
    team.add("builder", "worker", &brief, "completed");
    let change = json!({"action": "model", "name": "builder", "model": HAIKU.0});
    team.call(&change, "from its next start, in the same session");
    // Nothing started for it.
    assert_eq!(team.member("builder")["generation"], 1);
    shows_model(&mut team, "builder", HAIKU.0);
    call(&mut team, "builder", 2);
    let requests = requests(&team, &brief);
    let models: Vec<_> = requests.iter().map(|body| &body["model"]).collect();
    assert_eq!(models, [SESSION, HAIKU.1]);
    let roles = |body: &Value| -> Vec<String> {
        let messages = body["messages"].as_array().unwrap().iter();
        messages.map(|m| m["role"].to_string()).collect()
    };
    assert_eq!(roles(&requests[0]).len(), 1, "{:#}", requests[0]);
    assert!(roles(&requests[1]).len() >= 3, "{:#}", requests[1]);
    let text = |body: &Value| body["messages"][0]["content"][0]["text"].clone();
    assert_eq!(text(&requests[1]), text(&requests[0]));

    // Its own choice ends only when somebody says so.
    let change = json!({"action": "model", "name": "builder", "model": "inherit"});
    team.call(&change, "from its next start, in the same session");
    call(&mut team, "builder", 3);
    assert_eq!(asked(&team, &brief).last().unwrap(), SESSION);

    // Nobody else can get another model this way.
    let wait = team
        .runs("touch working; until [ -e release ]; do sleep 0.05; done")
        .replace("PARITY", "busy PARITY");
    team.submit(&json!({"action": "add", "name": "busy", "brief": wait}));
    wait_for(&root.join("working"));
    team.call(
        &json!({"action": "model", "name": "busy", "model": HAIKU.0}),
        "busy cannot get another model now. It is working. Use action model once it has a result or failed",
    );
    assert!(team.member("busy").get("model").is_none());

    // One that has not started yet starts with the model.
    let later = format!("{REPORT} later");
    team.submit(&json!({"action": "add", "name": "later", "brief": later, "depends_on": ["busy"]}));
    team.wait_for_status("later", "queued");
    let change = json!({"action": "model", "name": "later", "model": HAIKU.0});
    team.call(&change, "from its start");
    std::fs::write(root.join("release"), "").unwrap();
    team.wait_for_status("later", "waiting");
    assert_eq!(asked(&team, &later), [HAIKU.1]);
    exit(team.cli);
}

#[test]
fn a_model_that_nobody_can_ask_is_refused_before_anything_changes() {
    let mut team = start("member-model-missing", "swarm");
    let refusal = "Model no-such-model is not available: .*no-such-model";
    let mut add =
        json!({"action": "add", "name": "builder", "brief": REPORT, "model": "no-such-model"});
    team.call(&add, refusal);
    assert_eq!(team.run()["members"], json!({}));
    add["model"] = json!(HAIKU.0);
    team.call(&add, "Sub-agent worker builder: completed");
    let before = state(&team, "builder");
    team.submit(&json!({"action": "model", "name": "builder", "model": "no-such-model"}));
    team.expect(refusal, "change");
    team.turn(START);
    assert_eq!(state(&team, "builder"), before);

    // The user removes the model from the configuration. It has no substitute.
    let path = team.env.config_home().join("sudocode.json");
    let config = std::fs::read_to_string(&path).unwrap();
    let mut without: Value = serde_json::from_str(&config).unwrap();
    without["models"].as_object_mut().unwrap().remove(HAIKU.0);
    std::fs::write(&path, without.to_string()).unwrap();
    let asked = team.env.model_request_count();
    let back = json!({
        "action": "return", "name": "builder", "reason": "Again", "scope": ["part.txt"]
    });
    team.call(&back, &format!("Model {} is not available", HAIKU.0));
    team.turn(START);
    assert_eq!(state(&team, "builder"), before);
    let requests = team.env.captured_message_bodies().split_off(asked);
    assert!(!requests.iter().any(|body| body.contains(HAIKU.1)));
    exit(team.cli);
}

#[test]
fn a_chosen_model_without_quota_has_no_substitute() {
    let mut team = start("member-model-quota", "swarm");
    let quota = Quota::used_up(team.env.workspace_root(), HAIKU.1);
    let builder = quota.brief(&format!("{REPORT} builder"));
    let add = json!({"action": "add", "name": "builder", "brief": builder, "model": HAIKU.0});
    team.submit(&add);
    team.expect("Sub-agent worker builder: paused", "end");
    assert_eq!(asked(&team, "report builder"), [HAIKU.1]);

    // Neither a new member nor an existing one gets this model now.
    let refusal = format!("The quota of model {} is used up", HAIKU.1);
    let second = json!({"action": "add", "name": "second", "brief": REPORT, "model": HAIKU.0});
    team.call(&second, &refusal);
    assert!(team.run()["members"].get("second").is_none());
    team.add("plain", "worker", REPORT, "completed");
    let change = json!({"action": "model", "name": "plain", "model": HAIKU.0});
    team.call(&change, &refusal);
    assert!(team.member("plain").get("model").is_none());
    // Without the paused member, the model is as empty as before.
    team.call(
        &json!({"action": "kill", "name": "builder"}),
        "Retired member",
    );
    team.call(&second, &refusal);

    quota.renew();
    team.turn("/swarm resume");
    team.call(&second, "Sub-agent worker second: completed");
    assert_eq!(team.member("second")["model"], HAIKU.0);
    exit(team.cli);
}

/// A proxy takes any name, so a wrong one fails only at the first request.
#[test]
fn a_worker_that_its_model_stopped_gets_another_one() {
    for (kind, error, end) in [
        ("wrong", ("404 Not Found", "not_found_error"), "failed"),
        ("empty", ("402 Payment Required", "billing_error"), "paused"),
    ] {
        let mut team = start(&format!("member-model-{kind}"), "swarm");
        let quota = Quota(team.env.workspace_root().join("model-errors.json"));
        quota.renew();
        let brief = quota.brief(&format!("{REPORT} builder"));
        let mut add = json!({"action": "add", "name": "builder", "brief": brief, "model": HAIKU.0});
        team.call(&add, "Sub-agent worker builder: completed");
        quota.refuse(&[HAIKU.1], error.0, error.1);
        let post = json!([{
            "id": "post", "name": "swarm_post_message", "input": {"text": "@builder go on"}
        }]);
        let post = team.env.tool_batch_prompt(&post);
        team.add("caller", "worker", &post, "completed");
        team.wait_for_status("builder", end);
        let before = team.member("builder");

        // Each step that a refusal names works.
        add["model"] = json!(OPUS.0);
        team.call(
            &add,
            "builder exists already .*To change it, use action model",
        );
        let choose = json!({"action": "model", "name": "builder", "model": OPUS.0});
        team.call(&choose, "applies: from its return, in the same session");
        let after = team.member("builder");
        assert_eq!(after["model"], OPUS.0);
        for kept in ["status", "generation", "checkpoint", "agent_id"] {
            assert_eq!(after[kept], before[kept], "{after:#}");
        }
        shows_model(&mut team, "builder", OPUS.0);
        let back = json!({
            "action": "return", "name": "builder", "reason": "Go on", "scope": ["part.txt"]
        });
        team.call(&back, "Sub-agent return worker builder: completed");
        let requests = requests(&team, "report builder");
        let last = requests.last().unwrap();
        assert_eq!(last["model"], OPUS.1);
        let text = |body: &Value| body["messages"][0]["content"][0]["text"].clone();
        assert_eq!(text(last), text(&requests[0]));
        assert!(last["messages"].as_array().unwrap().len() >= 3, "{last:#}");
        exit(team.cli);
    }
}

/// The launches failed for the earlier model, so they say nothing about this one.
#[test]
fn another_model_ends_the_failed_launches() {
    let mut team = start("member-model-launches", "swarm");
    let brief = format!("{REPORT} builder");
    team.call(
        &json!({"action": "add", "name": "builder", "brief": brief, "model": HAIKU.0}),
        "Sub-agent worker builder: completed",
    );
    let path = team.env.config_home().join("sudocode.json");
    let config = std::fs::read_to_string(&path).unwrap();
    let mut without: Value = serde_json::from_str(&config).unwrap();
    without["models"].as_object_mut().unwrap().remove(HAIKU.0);
    std::fs::write(&path, without.to_string()).unwrap();
    let post = json!([{
        "id": "post", "name": "swarm_post_message", "input": {"text": "@builder go on"}
    }]);
    let post = team.env.tool_batch_prompt(&post);
    team.add("caller", "worker", &post, "completed");
    let wake = json!({"action": "wake", "name": "builder"});
    let line = json!([{"id": "wake", "name": "swarm", "input": wake}]);
    let line = team.env.tool_batch_prompt(&line);
    let deadline = std::time::Instant::now() + team.env.timeout();
    while team.member("builder")["lost_launches"] != 3 {
        assert!(std::time::Instant::now() < deadline, "{:#}", team.run());
        team.turn(&line);
    }
    let choose = json!({"action": "model", "name": "builder", "model": OPUS.0});
    team.call(&choose, "from its next start, in the same session");
    let member = team.member("builder");
    assert_eq!(member["lost_launches"], 0, "{member:#}");
    assert!(member.get("reason").is_none(), "{member:#}");
    team.submit(&wake);
    // After its result and the three launches. The end of a turn can start it too.
    wait_generation(&team, "builder", 5);
    assert_eq!(asked(&team, &brief), [HAIKU.1, OPUS.1]);
    exit(team.cli);
}

#[test]
fn a_model_that_answers_again_needs_no_confirmation() {
    let mut team = start("member-model-renewed", "swarm");
    let root = team.env.workspace_root().to_path_buf();
    let quota = Quota(root.join("model-errors.json"));
    quota.renew();
    let wait_script = "touch helper-started; until [ -e helper-renewed ]; do sleep 0.05; done";
    let helper_brief = quota.brief(&team.runs(wait_script));
    team.submit(
        &json!({"action": "add", "name": "helper", "brief": helper_brief, "model": HAIKU.0}),
    );
    wait_for(&root.join("helper-started"));

    quota.refuse(&[HAIKU.1], "402 Payment Required", "billing_error");
    let brief = quota.brief(&format!("{REPORT} builder"));
    team.submit(&json!({"action": "add", "name": "builder", "brief": brief, "model": HAIKU.0}));
    team.expect("Sub-agent worker builder: paused", "end");

    let second = json!({"action": "add", "name": "second", "brief": REPORT, "model": HAIKU.0});
    team.call(&second, "is used up");
    let back = json!({
        "action": "return", "name": "builder", "reason": "Go on", "scope": ["part.txt"]
    });
    team.call(&back, "is used up");

    quota.renew();
    std::fs::write(root.join("helper-renewed"), "").unwrap();
    team.expect("Sub-agent worker helper: completed", "helper finishes");
    team.call(&back, "Sub-agent return worker builder: completed");
    team.call(&second, "Sub-agent worker second: completed");
    exit(team.cli);
}

/// The fallbacks answer a member without a chosen model until they are empty too.
#[test]
fn a_used_up_fallback_is_refused_as_well() {
    let mut team = start("member-model-fallback", "swarm");
    let quota = Quota::used_up(team.env.workspace_root(), SESSION);
    let first = quota.brief(&format!("{REPORT} first"));
    team.add("first", "worker", &first, "completed");
    assert_eq!(asked(&team, "report first"), [SESSION, OPUS.1]);
    let add = |name: &str, model: &str| json!({"action": "add", "name": name, "brief": REPORT, "model": model});
    team.call(
        &add("session", "claude-sonnet"),
        &format!("The quota of model {SESSION} is used up"),
    );
    team.call(&add("opus", OPUS.0), "Sub-agent worker opus: completed");

    quota.refuse(&[SESSION, OPUS.1], "402 Payment Required", "billing_error");
    let last = quota.brief(&format!("{REPORT} last"));
    team.add("last", "worker", &last, "paused");
    team.call(
        &add("late", OPUS.0),
        &format!("The quota of model {} is used up", OPUS.1),
    );
    assert!(team.run()["members"].get("late").is_none());
    exit(team.cli);
}

#[test]
fn a_repeated_check_keeps_its_model() {
    let mut team = start("member-model-check", "teamwork");
    let work = json!([{"id": "w", "name": "write_file", "input": {"path": "a", "content": "a"}}]);
    let work = team.env.tool_batch_prompt(&work);
    team.add("builder", "worker", &work, "completed");
    let quota = Quota::used_up(team.env.workspace_root(), HAIKU.1);
    let review = quota.brief(APPROVE);
    let mut add = json!({
        "action": "add", "name": "review", "role": "reviewer", "brief": review, "model": HAIKU.0
    });
    team.submit(&add);
    team.expect("Sub-agent reviewer review: paused", "end");
    quota.renew();
    team.turn("/teamwork resume");
    add.as_object_mut().unwrap().remove("model");
    team.call(&add, "Sub-agent reviewer review: completed");
    let models = asked(&team, "MODEL_ERRORS_FILE");
    assert!(models.len() >= 2, "{models:?}");
    assert!(models.iter().all(|model| model == HAIKU.1), "{models:?}");

    // Another model takes a call that names it.
    add["model"] = json!(OPUS.0);
    team.call(
        &add,
        &format!(
            "review exists already with this brief, but with model {}",
            HAIKU.0
        ),
    );
    add["brief"] = json!(quota.brief(&format!("{APPROVE} again")));
    team.call(&add, "Sub-agent reviewer review: completed");
    assert_eq!(asked(&team, "MODEL_ERRORS_FILE").last().unwrap(), OPUS.1);
    exit(team.cli);
}

#[test]
fn a_new_process_keeps_the_chosen_models() {
    let mut team = start("member-model-restart", "swarm");
    let root = team.env.workspace_root().to_path_buf();
    let release = ReleaseOnDrop(root.clone());
    let idle = format!("{REPORT} idle");
    let add = json!({"action": "add", "name": "idle", "brief": idle, "model": HAIKU.0});
    team.call(&add, "Sub-agent worker idle: completed");
    let work = team.runs("touch working; until [ -e release ]; do sleep 0.05; done");
    let busy = json!({"action": "add", "name": "busy", "brief": work, "model": HAIKU.0});
    team.submit(&busy);
    wait_for(&root.join("working"));

    let mut team = team.killed_and_resumed();
    team.cli.resize(50, 400).unwrap();
    drop(release);
    team.turn("/swarm resume");
    // The same call finds what it did before. Another model is another call.
    let before = state(&team, "busy");
    let agent = before[3].as_str().unwrap().to_owned();
    team.submit(&busy);
    team.expect(&agent, "the same assignment");
    let mut other = busy.clone();
    other["model"] = json!(OPUS.0);
    team.call(
        &other,
        &format!(
            "busy exists already with this brief, but with model {}",
            HAIKU.0
        ),
    );
    team.turn(START);
    assert_eq!(state(&team, "busy"), before);

    let asked_before = team.env.model_request_count();
    team.call(
        &json!({"action": "return", "name": "busy", "reason": "Go on", "scope": ["part.txt"]}),
        "Sub-agent return worker busy: completed",
    );
    call(&mut team, "idle", 2);
    let later = team.env.captured_message_bodies().split_off(asked_before);
    let later = later
        .iter()
        .map(|body| serde_json::from_str::<Value>(body).unwrap());
    let models: Vec<_> = later
        .filter(|body| {
            let first = body["messages"][0].to_string();
            first.contains("Go on") && !first.contains("\\\"action\\\"")
        })
        .map(|body| body["model"].clone())
        .collect();
    assert_ne!(models, Vec::<Value>::new());
    assert!(models.iter().all(|model| model == HAIKU.1), "{models:?}");
    assert_eq!(asked(&team, &idle), [HAIKU.1, HAIKU.1]);
    exit(team.cli);
}
