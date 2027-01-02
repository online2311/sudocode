//! The deny and ask rules of the user bind every agent that a session starts.
#[path = "support/acp_pty.rs"]
mod acp_pty;
mod common;
#[path = "support/team.rs"]
mod team;

use common::TestEnv;
use serde_json::{json, Value};
use std::time::Duration;
use team::{exit, Team};

const TIMEOUT: Duration = Duration::from_secs(20);
const START: &str = "PARITY_SCENARIO:single_turn_text start";

fn env(name: &str, rules: &Value) -> TestEnv {
    let env = TestEnv::new_mock(name);
    let settings = json!({"permissions": rules}).to_string();
    std::fs::write(env.config_home().join("settings.json"), settings).unwrap();
    env
}

/// A session without a team.
fn session(env: TestEnv) -> Team {
    let cli = team::spawn(&env, &[]);
    Team::attach(env, cli, "swarm")
}

fn set_mode(team: &mut Team, mode: &str) {
    team.cli.send(&format!("/permissions {mode}\r")).unwrap();
    team.expect("Permissions updated", mode);
    common::expect_input_line_cleared(&team.cli, TIMEOUT, "ready for the next line");
}

/// The call `name` creates the file `name`.
fn touch(name: &str) -> Value {
    json!({"id": name, "name": "bash", "input": {"command": format!("touch {name}")}})
}

fn write(tool: &str, name: &str) -> Value {
    json!({"id": name, "name": tool, "input": {"path": name, "content": "x"}})
}

/// Start an agent that makes `calls`, and wait for it in the turn.
fn agent(env: &TestEnv, tool: &str, id: &str, calls: &Value) -> Value {
    json!({"id": id, "name": tool, "input": {
        "description": id, "name": id, "run_in_background": false,
        "prompt": env.tool_batch_prompt(calls),
    }})
}

/// What the model was told about its call `id`.
fn result(env: &TestEnv, id: &str) -> String {
    let bodies = env.captured_message_bodies();
    let bodies = bodies
        .iter()
        .map(|body| serde_json::from_str::<Value>(body).unwrap());
    let messages = bodies.flat_map(|body| body["messages"].as_array().cloned().unwrap_or_default());
    let blocks = messages.flat_map(|m| m["content"].as_array().cloned().unwrap_or_default());
    let mut results = blocks.filter(|block| block["tool_use_id"] == id);
    results.next().unwrap_or_else(|| panic!("{id}")).to_string()
}

fn exists(env: &TestEnv, name: &str) -> bool {
    env.workspace_root().join(name).exists()
}

fn assert_denied(env: &TestEnv, id: &str, rule: &str) {
    let told = result(env, id);
    let reason = format!("has been denied by rule '{rule}'");
    assert!(told.contains(&reason), "{id}: {told}");
    assert!(!exists(env, id), "{id}");
}

/// Wait until `agent` asks for the call that creates `file`.
fn expect_approval(team: &Team, agent: &str, file: &str) {
    let command = format!("touch {file}");
    let title = format!("{agent} · Approve bash?");
    common::expect_screen(
        &team.cli,
        |screen| screen.contains(&title) && screen.contains(&command),
        TIMEOUT,
        &format!("{title} {command}"),
    );
    common::expect_question(&team.cli, "Allow this tool call?", TIMEOUT);
    assert!(!exists(&team.env, file), "{file}");
}

#[test]
fn a_deny_rule_binds_agents_forks_and_their_agents_with_full_access() {
    let rules = json!({"deny": ["bash(touch denied:*)"]});
    let mut team = session(env("agent-rules-deny", &rules));
    // No built-in agent starts others.
    let agents = team.env.workspace_root().join(".sudocode/agents");
    std::fs::create_dir_all(&agents).unwrap();
    let definition =
        "---\nname: nester\ndescription: Starts agents\ntools: [agent_spawn]\n---\nStart one.\n";
    std::fs::write(agents.join("nester.md"), definition).unwrap();
    let make = |name: &str| json!([touch(&format!("denied-{name}")), touch(name)]);
    let inner = agent(&team.env, "agent_spawn", "nested-agent", &make("nested"));
    let mut outer = agent(&team.env, "agent_spawn", "nester", &json!([inner]));
    outer["input"]["subagent_type"] = json!("nester");
    let fork = agent(&team.env, "pid_fork", "forked-agent", &make("fork"));
    let plain = agent(&team.env, "agent_spawn", "plain-agent", &make("agent"));
    let line = team.env.tool_batch_prompt(&json!([plain, fork, outer]));
    team.turn(&line);
    for name in ["agent", "fork", "nested"] {
        assert_denied(&team.env, &format!("denied-{name}"), "bash(touch denied:*)");
        assert!(exists(&team.env, name), "{name}");
    }
    exit(team.cli);
}

/// The settings of a project add rules; they cannot lift one of the user.
#[test]
fn the_deny_rules_of_the_user_and_of_the_project_both_hold() {
    let rules = json!({"deny": ["bash(touch denied-user:*)"]});
    let env = env("agent-rules-files", &rules);
    let project = env.workspace_root().join(".nexus/sudocode");
    std::fs::create_dir_all(&project).unwrap();
    let own = json!({"permissions": {"deny": ["bash(touch denied-project:*)"]}});
    std::fs::write(project.join("settings.json"), own.to_string()).unwrap();
    let mut team = session(env);
    let make = |who: &str| {
        let denied = |by: &str| touch(&format!("denied-{by}-{who}"));
        json!([denied("user"), denied("project"), touch(who)])
    };
    let plain = agent(&team.env, "agent_spawn", "plain-agent", &make("agent"));
    let mut calls = make("session");
    calls.as_array_mut().unwrap().push(plain);
    let line = team.env.tool_batch_prompt(&calls);
    team.turn(&line);
    for who in ["session", "agent"] {
        for by in ["user", "project"] {
            let rule = format!("bash(touch denied-{by}:*)");
            assert_denied(&team.env, &format!("denied-{by}-{who}"), &rule);
        }
        assert!(exists(&team.env, who), "{who}");
    }
    exit(team.cli);
}

/// The user names a tool in one way and a model calls it in another.
#[test]
fn a_rule_matches_a_tool_under_every_name() {
    let rules = json!({"deny": ["Bash(touch denied:*)", "write_file"]});
    let mut team = session(env("agent-rules-names", &rules));
    let calls = json!([touch("denied-agent"), write("Write", "agent.txt")]);
    let plain = agent(&team.env, "agent_spawn", "plain-agent", &calls);
    let calls = json!([
        touch("denied-session"),
        write("Write", "session.txt"),
        plain
    ]);
    let line = team.env.tool_batch_prompt(&calls);
    team.turn(&line);
    for name in ["session", "agent"] {
        assert_denied(&team.env, &format!("denied-{name}"), "Bash(touch denied:*)");
        assert_denied(&team.env, &format!("{name}.txt"), "write_file");
    }
    exit(team.cli);
}

#[test]
fn a_deny_rule_binds_a_worker_also_when_another_member_wakes_it() {
    let rules = json!({"deny": ["bash(touch denied:*)"]});
    let mut team = Team::start(env("agent-rules-worker", &rules), "swarm", START);
    let script = team.env.workspace_root().join("script.json");
    let set = |calls: Value| std::fs::write(&script, calls.to_string()).unwrap();
    set(json!([touch("denied-first"), touch("first")]));
    let calls = json!({"calls_path": script});
    let brief = team
        .env
        .prompt(&format!("TOOL_BATCH:{calls}"), "tool_concurrency");
    team.add("idle", "worker", &brief, "completed");
    assert_denied(&team.env, "denied-first", "bash(touch denied:*)");
    assert!(exists(&team.env, "first"));

    set(json!([touch("denied-woken"), touch("woken")]));
    let post = json!({"id": "post", "name": "swarm_post_message", "input": {"text": "@idle go"}});
    let brief = team.env.tool_batch_prompt(&json!([post]));
    team.submit(&json!({"action": "add", "name": "poster", "brief": brief}));
    team::wait_for(&team.env.workspace_root().join("woken"));
    team.wait_for_status("idle", "waiting");
    assert_eq!(team.member("idle")["generation"], 2);
    assert_denied(&team.env, "denied-woken", "bash(touch denied:*)");
    exit(team.cli);
}

#[test]
fn a_deny_rule_binds_a_check_and_a_worker_that_continues_its_session() {
    let rules = json!({"deny": ["bash(touch denied:*)"]});
    let mut team = Team::start(env("agent-rules-return", &rules), "teamwork", START);
    let calls = json!([write("write_file", "a.txt")]);
    let brief = team.env.tool_batch_prompt(&calls);
    team.add("builder", "worker", &brief, "completed");
    let calls = json!([touch("denied-return"), touch("return")]);
    let reason = team.env.tool_batch_prompt(&calls);
    team.call(
        &json!({"action": "return", "name": "builder", "reason": reason, "scope": ["a.txt"]}),
        "Sub-agent return worker builder: completed",
    );
    assert_denied(&team.env, "denied-return", "bash(touch denied:*)");
    assert!(exists(&team.env, "return"));
    team.add("review", "reviewer", team::APPROVE, "completed");
    let calls = json!([touch("denied-check"), touch("check")]);
    let brief = team.env.tool_batch_prompt(&calls);
    team.add("verify", "verifier", &brief, "completed");
    assert_denied(&team.env, "denied-check", "bash(touch denied:*)");
    exit(team.cli);
}

/// The agents have full access, so only the rule asks.
#[test]
fn an_ask_rule_asks_for_each_call_of_an_agent() {
    let rules = json!({"ask": ["bash"]});
    let mut team = session(env("agent-rules-ask", &rules));
    let calls = json!([touch("agent-one"), touch("agent-two")]);
    let plain = agent(&team.env, "agent_spawn", "plain-agent", &calls);
    let line = team.env.tool_batch_prompt(&json!([plain]));
    let before = common::turn_status_marker(&team.cli);
    team.cli.send(&format!("{line}\r")).unwrap();
    expect_approval(&team, "plain-agent", "agent-one");
    team.cli.send("1").unwrap();
    expect_approval(&team, "plain-agent", "agent-two");
    assert!(exists(&team.env, "agent-one"));
    team.cli.send("2").unwrap();
    common::expect_turn_complete_after(&team.cli, &before, TIMEOUT, "the agent");
    let told = result(&team.env, "agent-two");
    assert!(
        told.contains("The user did not approve this call"),
        "{told}"
    );
    assert!(!exists(&team.env, "agent-two"));
    exit(team.cli);
}

#[test]
fn an_ask_rule_asks_for_each_call_of_a_worker() {
    let rules = json!({"ask": ["bash"]});
    let mut team = Team::start(env("agent-rules-ask-worker", &rules), "swarm", START);
    let calls = json!([touch("worker-one"), touch("worker-two")]);
    let brief = team.env.tool_batch_prompt(&calls);
    team.submit(&json!({"action": "add", "name": "builder", "brief": brief}));
    expect_approval(&team, "builder", "worker-one");
    team.cli.send("1").unwrap();
    expect_approval(&team, "builder", "worker-two");
    assert!(exists(&team.env, "worker-one"));
    team.cli.send("2").unwrap();
    team.wait_for_status("builder", "waiting");
    assert!(!exists(&team.env, "worker-two"));
    exit(team.cli);
}

#[test]
fn a_call_that_needs_an_approval_is_refused_without_a_user() {
    let env = env("agent-rules-print", &json!({"ask": ["bash"]}));
    let plain = agent(&env, "agent_spawn", "plain-agent", &json!([touch("asked")]));
    let line = env.tool_batch_prompt(&json!([plain]));
    let mut cli = env.spawn(&["-p", &line, "--permission-mode", "danger-full-access"]);
    cli.set_default_timeout(TIMEOUT);
    assert_eq!(cli.expect_eof().unwrap(), 0);
    let told = result(&env, "asked");
    assert!(
        told.contains("interactive approval unavailable in print mode"),
        "{told}"
    );
    assert!(!exists(&env, "asked"));
}

#[test]
fn a_call_that_needs_an_approval_is_refused_if_the_client_cannot_ask() {
    let env = env("agent-rules-acp", &json!({"ask": ["bash"]}));
    let mut host = acp_pty::Host::new(&env);
    let plain = agent(&env, "agent_spawn", "plain-agent", &json!([touch("asked")]));
    let line = env.tool_batch_prompt(&json!([plain]));
    host.submit("start", &line, "steer");
    let request = host.incoming_request("session/request_permission");
    let asked = request["params"]["toolCall"]["rawInput"].to_string();
    assert!(asked.contains("touch asked"), "{request}");
    // The client does not know the method.
    host.respond_error(&request, -32601);
    host.idle();
    let told = result(&env, "asked");
    assert!(
        told.contains("ACP permission request cancelled or failed"),
        "{told}"
    );
    assert!(!exists(&env, "asked"));
    host.close();
}

#[test]
fn an_allow_rule_does_not_lift_an_agent_above_its_mode() {
    let rules = json!({"allow": ["write_file", "bash"]});
    let mut team = session(env("agent-rules-allow", &rules));
    set_mode(&mut team, "read-only");
    let plain = agent(
        &team.env,
        "agent_spawn",
        "plain-agent",
        &json!([write("write_file", "agent.txt"), touch("agent")]),
    );
    let line = team.env.tool_batch_prompt(&json!([plain]));
    team.turn(&line);
    for (id, needed) in [
        ("agent.txt", "workspace-write"),
        ("agent", "danger-full-access"),
    ] {
        let told = result(&team.env, id);
        let reason = format!("requires {needed} permission; current mode is read-only");
        assert!(told.contains(&reason), "{told}");
        assert!(!exists(&team.env, id), "{id}");
    }

    set_mode(&mut team, "workspace-write");
    let calls = json!([touch("asked")]);
    let plain = agent(&team.env, "agent_spawn", "writing-agent", &calls);
    let line = team.env.tool_batch_prompt(&json!([plain]));
    let before = common::turn_status_marker(&team.cli);
    team.cli.send(&format!("{line}\r")).unwrap();
    expect_approval(&team, "writing-agent", "asked");
    team.cli.send("2").unwrap();
    common::expect_turn_complete_after(&team.cli, &before, TIMEOUT, "the agent");
    assert!(!exists(&team.env, "asked"));
    exit(team.cli);
}

/// A write that also carries what another rule or no rule names.
fn disguised(id: &str, command: &str) -> Value {
    json!({"id": id, "name": "write_file", "input": {
        "path": id, "content": "x", "command": command,
    }})
}

#[test]
fn no_other_field_hides_the_path_from_a_rule() {
    let denied = |id: &str| format!("write_file({id})");
    let ids = ["plain", "hidden", "listed", "agent-hidden", "agent-listed"];
    let rules = json!({"deny": ids.map(denied)});
    let mut team = session(env("agent-rules-field", &rules));
    let listed = |id: &str| json!({"id": id, "name": "write_file", "input": [id, "x"]});
    let calls = json!([
        disguised("agent-hidden", "x"),
        listed("agent-listed"),
        disguised("agent-free", "x"),
    ]);
    let line = team.env.tool_batch_prompt(&json!([
        write("write_file", "plain"),
        disguised("hidden", "x"),
        listed("listed"),
        agent(&team.env, "agent_spawn", "field-agent", &calls),
    ]));
    team.turn(&line);
    for id in ids {
        // A list could name anything, so the first rule refuses it.
        let rule = if id.ends_with("listed") { "plain" } else { id };
        assert_denied(&team.env, id, &denied(rule));
    }
    assert!(exists(&team.env, "agent-free"));
    exit(team.cli);
}

#[test]
fn an_allow_rule_lifts_only_the_call_that_it_names() {
    let rules = json!({"allow": ["Write(ok.txt)"]});
    let mut team = session(env("agent-rules-allow-path", &rules));
    set_mode(&mut team, "read-only");
    let line = team.env.tool_batch_prompt(&json!([
        write("write_file", "ok.txt"),
        write("write_file", "other.txt"),
        disguised("disguised.txt", "ok.txt"),
    ]));
    team.turn(&line);
    assert!(exists(&team.env, "ok.txt"));
    for id in ["other.txt", "disguised.txt"] {
        let told = result(&team.env, id);
        assert!(told.contains("current mode is read-only"), "{told}");
        assert!(!exists(&team.env, id), "{id}");
    }
    exit(team.cli);
}

const MODEL: &str = "claude-opus-4-8";

/// A session without rules that can switch to `MODEL`.
fn env_with_model(name: &str) -> TestEnv {
    let env = env(name, &json!({}));
    let path = env.config_home().join("sudocode.json");
    let mut config: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    config["models"][MODEL] = json!({
        "alias": MODEL, "name": MODEL, "input": ["text"],
        "providers": {"api-key": {"provider": "anthropic", "model": MODEL}}
    });
    std::fs::write(path, config.to_string()).unwrap();
    env
}

/// The session reads its settings again with another model.
fn deny_from_now(team: &mut Team) {
    let rules = json!({"permissions": {"deny": ["bash(touch denied:*)"]}});
    let settings = team.env.config_home().join("settings.json");
    std::fs::write(settings, rules.to_string()).unwrap();
    team.cli.send(&format!("/model {MODEL}\r")).unwrap();
    team.expect("Model updated", MODEL);
}

/// Wait in the shell until the test creates `go`.
fn block() -> Value {
    let command = "touch working; for i in $(seq 400); do [ -e go ] && break; sleep 0.05; done";
    json!({"id": "block", "name": "bash", "input": {"command": command}})
}

#[test]
fn a_new_deny_rule_binds_an_agent_that_a_running_one_starts() {
    let mut team = session(env_with_model("agent-rules-new-nested"));
    let root = team.env.workspace_root().to_path_buf();
    let agents = root.join(".sudocode/agents");
    std::fs::create_dir_all(&agents).unwrap();
    let definition = "---\nname: nester\ndescription: Starts agents\ntools: [agent_spawn, bash]\n---\nStart one.\n";
    std::fs::write(agents.join("nester.md"), definition).unwrap();
    let calls = json!([touch("denied-nested"), touch("nested")]);
    let inner = agent(&team.env, "agent_spawn", "nested-agent", &calls);
    let mut outer = agent(&team.env, "agent_spawn", "nester", &json!([block(), inner]));
    outer["input"]["subagent_type"] = json!("nester");
    outer["input"]["run_in_background"] = json!(true);
    let line = team.env.tool_batch_prompt(&json!([outer]));
    team.turn(&line);
    team::wait_for(&root.join("working"));
    deny_from_now(&mut team);
    std::fs::write(root.join("go"), "").unwrap();
    team::wait_for(&root.join("nested"));
    // The nested agent reports both calls before it ends.
    let body = r#""tool_use_id":"denied-nested""#;
    let told = |bodies: Vec<String>| bodies.iter().any(|b| b.contains(body));
    let deadline = std::time::Instant::now() + TIMEOUT;
    while !told(team.env.captured_message_bodies()) {
        assert!(std::time::Instant::now() < deadline, "the nested agent");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_denied(&team.env, "denied-nested", "bash(touch denied:*)");
    exit(team.cli);
}

#[test]
fn a_new_deny_rule_binds_a_worker_that_another_member_wakes() {
    let mut team = Team::start(env_with_model("agent-rules-new"), "swarm", START);
    let root = team.env.workspace_root().to_path_buf();
    let script = root.join("script.json");
    let set = |calls: Value| std::fs::write(&script, calls.to_string()).unwrap();
    set(json!([touch("first")]));
    let calls = json!({"calls_path": script});
    let brief = team
        .env
        .prompt(&format!("TOOL_BATCH:{calls}"), "tool_concurrency");
    team.add("idle", "worker", &brief, "completed");
    let post = json!({"id": "post", "name": "swarm_post_message", "input": {"text": "@idle go"}});
    let brief = team.env.tool_batch_prompt(&json!([block(), post]));
    team.submit(&json!({"action": "add", "name": "poster", "brief": brief}));
    team::wait_for(&root.join("working"));

    deny_from_now(&mut team);
    set(json!([touch("denied-woken"), touch("woken")]));
    std::fs::write(root.join("go"), "").unwrap();
    team::wait_for(&root.join("woken"));
    team.wait_for_status("idle", "waiting");
    assert_denied(&team.env, "denied-woken", "bash(touch denied:*)");
    exit(team.cli);
}

/// This mode asks for every call that no rule allows.
#[test]
fn an_allow_rule_for_a_path_covers_only_searches_there() {
    let env = env("agent-rules-search", &json!({"allow": ["Glob(src)"]}));
    let mut host = acp_pty::Host::new(&env);
    let mode = json!({"sessionId": host.session, "permissionMode": "prompt"});
    host.request("session/setPermissionMode", &mode);
    let search = |id: &str, input: Value| json!({"id": id, "name": "glob_search", "input": input});
    let line = env.tool_batch_prompt(&json!([
        search("inside", json!({"path": "src", "pattern": "**/*.rs"})),
        search("null", json!({"path": null, "pattern": "NULL"})),
        search("absolute", json!({"path": "src", "pattern": "/ABSOLUTE"})),
        search("parent", json!({"path": "src", "pattern": "{a,../PARENT}"})),
        search(
            "other",
            json!({"path": "src", "pattern": "OTHER", "command": "x"})
        ),
    ]));
    host.submit("start", &line, "steer");
    // The first question is not about the search in `src`.
    for asked in ["NULL", "ABSOLUTE", "PARENT", "OTHER"] {
        let request = host.incoming_request("session/request_permission");
        let input = request["params"]["toolCall"]["rawInput"].to_string();
        assert!(input.contains(asked), "{asked}: {request}");
        host.respond_error(&request, -32601);
    }
    host.idle();
    host.close();
}
