//! Reviewers write more than their verdict. These replies come from real runs.
mod common;
#[path = "support/node_home.rs"]
mod node_home;
#[path = "support/team.rs"]
mod team;

use common::TestEnv;
use serde_json::{json, Value};
use team::{exit, Team, APPROVE};

const TEXT: &str = "PARITY_SCENARIO:single_turn_text report";
const START: &str = "PARITY_SCENARIO:single_turn_text start";
const QUESTION: &str = "Your reply does not end with a verdict";

const AGAIN: &str = "Add the same check again under its name.";

/// A brief that makes the reviewer say these texts, the second one if it is asked for
/// its verdict.
fn says(replies: &[&str]) -> String {
    format!(
        "PARITY_SCENARIO:single_turn_text REVIEW_SAYS:{}",
        json!(replies)
    )
}

fn start(name: &str) -> Team {
    start_in(TestEnv::new_mock(name))
}

fn start_in(env: TestEnv) -> Team {
    let mut team = Team::start(env, "teamwork", START);
    let work = team.runs("printf first > wordcount.py");
    team.call(
        &json!({"action": "add", "name": "builder", "files": ["wordcount.py"], "brief": work}),
        "Sub-agent worker builder: completed",
    );
    team
}

/// Let a reviewer of a file of its own say `replies`. Two of the same check without a
/// verdict would stop the run.
fn review(team: &mut Team, name: &str, replies: &[&str]) -> Value {
    std::fs::write(team.env.workspace_root().join(name), "").unwrap();
    team.call(
        &json!({
            "action": "add", "name": name, "role": "reviewer", "files": [name],
            "brief": says(replies)
        }),
        &format!("Sub-agent reviewer {name}: completed"),
    );
    team.member(name)
}

fn verify(team: &mut Team) {
    let check = team.runs("test -f wordcount.py");
    team.add("verify", "verifier", &check, "completed");
}

fn verify_refused(team: &mut Team, reason: &str) {
    let check = json!({"action": "add", "name": "verify", "role": "verifier", "brief": TEXT});
    team.call(&check, reason);
}

/// The requests that asked a reviewer for its verdict.
fn questions(team: &Team) -> Vec<String> {
    let requests = team.env.captured_message_bodies().into_iter();
    requests.filter(|body| body.contains(QUESTION)).collect()
}

#[test]
fn an_approval_with_text_around_it_lets_the_run_finish() {
    let mut team = start("verdict-around");
    let replies = [
        // What follows the first line could also be a condition.
        "APPROVED\n\nAll six files re-read this pass and unchanged from my previous approval. Every acceptance condition holds:\n- `wordcount.py` counts Unicode words.\n\nNo open requests.",
        "All six files read and re-checked statically against the approved task.\n\nAPPROVED",
        "**Verdict: APPROVED**\n\n### Findings\nNone. Every acceptance condition in the approved task is implemented.\n\n**APPROVED**.",
    ];
    for (number, reply) in replies.iter().enumerate() {
        let name = format!("reviewer-{number}");
        team.add(&name, "reviewer", &says(&[reply, "APPROVED"]), "completed");
        let review = team.member(&name);
        assert_eq!(review["evidence"], review["agent_id"], "{reply}");
        assert_eq!(questions(&team).len(), 1, "{reply}");
    }
    verify(&mut team);
    team.finish("/teamwork Verified");
    exit(team.cli);
}

#[test]
fn a_reviewer_without_a_verdict_is_asked_once_in_its_session() {
    let reply =
        "APPROVED \u{2014} All six deliverables meet the brief. `wordcount.py` uses only `re`.";
    for answer in [
        "APPROVED",
        "APPROVED.\n\nNothing else is open.",
        "```\nAPPROVED\n```",
    ] {
        let mut team = start("verdict-asked");
        let brief = says(&[reply, answer]);
        team.add("reviewer-all", "reviewer", &brief, "completed");
        let asked = questions(&team);
        assert_eq!(asked.len(), 1, "{asked:#?}");
        assert!(asked[0].contains("All six deliverables meet the brief"));
        verify(&mut team);
        team.finish("/teamwork Verified");
        exit(team.cli);
    }

    // An answer that asks for changes is a finding, and the next attempt gets both.
    let mut team = start("verdict-asked-changes");
    let reply = "The `test_wrap.py` header claims 24 cases, but the file has 23.";
    let brief = says(&[reply, "CHANGES_REQUESTED"]);
    team.add("reviewer-all", "reviewer", &brief, "completed");
    verify(&mut team);
    team.finish("Reviewer reviewer-all has open findings on all deliverables");
    let before = team.env.captured_message_bodies().len();
    team.add("reviewer-all", "reviewer", APPROVE, "completed");
    let next = team.env.captured_message_bodies()[before..].join("");
    for part in ["You did this check before", reply, "CHANGES_REQUESTED"] {
        assert!(next.contains(part), "{part}");
    }
    team.finish("/teamwork Verified");
    exit(team.cli);
}

/// The work goes back to its worker only if the verifier says that it is wrong, and
/// a retry without evidence does not take that back.
#[test]
fn a_verifier_without_evidence_did_not_find_a_problem() {
    let mut team = start("verdict-no-evidence");
    team.add("reviewer-all", "reviewer", APPROVE, "completed");
    let broken = team.runs("exit 3");
    let failure = says(&["VERIFICATION_FAILED: it counts hyphens as words."]);
    let found = "Check verify found problems. The next step is for coordinator: return the work to its worker, then add the check verify again";
    let open =
        "Verifier verify has open findings on all deliverables. Return the work to its worker";
    for (brief, status, refusal) in [
        (
            broken.clone(),
            "Check verify gave no evidence. The next step is for coordinator: add the check verify again",
            "Verifier verify gave no evidence, but reported no failure. Add it again under its name",
        ),
        (failure, found, open),
        (broken, found, open),
    ] {
        team.add("verify", "verifier", &brief, "completed");
        for (action, expected) in [("status", status), ("finish", refusal)] {
            team.turn(&team.env.tool_batch_prompt(&json!([
                {"id": action, "name": "teamwork", "input": {"action": action}}
            ])));
            let last = team.env.captured_message_bodies().pop().unwrap();
            let last: Value = serde_json::from_str(&last).unwrap();
            // The earlier messages have the results of the earlier attempts.
            let result = last["messages"].as_array().unwrap().last().unwrap();
            assert!(
                result.to_string().contains(expected),
                "{expected}: {result:#}"
            );
        }
    }
    exit(team.cli);
}

#[test]
fn a_check_without_a_verdict_counts_for_nothing_and_is_added_again() {
    let mut team = start("verdict-missing");
    let reply = "No unmet conditions; no open requests.";
    let brief = says(&[reply, "I have nothing to add."]);
    team.add("reviewer-all", "reviewer", &brief, "completed");
    let run = team.run();
    let review = &run["members"]["reviewer-all"];
    assert_eq!(review["status"], "failed", "{review:#}");
    assert_eq!(review["reason"], "it gave no verdict");
    assert_eq!(review["evidence"], Value::Null);
    assert_eq!(review.get("findings"), None);
    assert_eq!(run["rework"]["failed"], Value::Null, "{:#}", run["rework"]);
    assert_eq!(questions(&team).len(), 1);

    verify(&mut team);
    let told = team.env.captured_message_bodies().join("");
    for part in ["Do not return the work for it.", AGAIN] {
        assert!(told.contains(part), "{part}");
    }
    team.finish("Unverified work");
    team.expect_stall("Member reviewer-all failed: it gave no verdict. The next step is for coordinator: add the check reviewer-all again.");

    // Nothing of that is lost with the process.
    let mut team = team.killed_and_resumed();
    team.cli.send("/teamwork resume\r").unwrap();
    team.expect("it gave no verdict", "status after the restart");
    let before = team.env.captured_message_bodies().len();
    team.add("reviewer-all", "reviewer", APPROVE, "completed");
    let next = team.env.captured_message_bodies()[before..].join("");
    assert!(next.contains(reply), "the next attempt gets the reply");
    team.finish("/teamwork Verified");
    exit(team.cli);
}

/// The coordinator treats what such a reviewer wrote as findings, so without a limit
/// this would go on for ever.
#[test]
fn a_check_without_a_verdict_twice_in_a_row_stops_the_run() {
    const STOPPED: &str = "the same reviewer check gave no verdict twice in a row";
    let mut team = start("verdict-never");
    let reply = "One gap: `test_wrap.py` claims 24 cases, but the file has 23.";
    let brief = says(&[reply, "See above."]);
    team.add("reviewer-all", "reviewer", &brief, "completed");
    let work = team.runs("printf second > wordcount.py");
    team.call(
        &json!({"action": "return", "name": "builder", "reason": work, "scope": ["wordcount.py"]}),
        "Sub-agent return worker builder: completed",
    );
    team.add("final-reviewer", "reviewer", &brief, "completed");
    verify_refused(&mut team, STOPPED);
    // The coordinator is not told to add it again.
    let told = team.env.captured_message_bodies().join("");
    let (_, note) = told.rsplit_once("Do not return the work for it.").unwrap();
    assert!(note.contains(STOPPED), "{note}");
    assert!(!note.contains(AGAIN), "{note}");
    team.finish(STOPPED);

    let mut team = team.killed_and_resumed();
    team.cli.send("/teamwork status\r").unwrap();
    team.expect(STOPPED, "status after the restart");
    team.cli.send("/teamwork resume\r").unwrap();
    team.expect("it gave no verdict", "resume");
    team.call(
        &json!({"action": "kill", "name": "reviewer-all"}),
        "Retired member",
    );
    team.add("final-reviewer", "reviewer", APPROVE, "completed");
    verify(&mut team);
    team.finish("/teamwork Verified");
    exit(team.cli);
}

/// Only the question fails, so what the reviewer wrote before must not be lost.
#[test]
fn a_question_that_fails_ends_the_check_without_a_verdict() {
    let quota = json!({"error_code": "enforced_spend_limit_reached"});
    let refused = json!({"status": "400 Bad Request", "body": {"type": "error", "error": {
        "type": "invalid_request_error", "message": "mock: no answer"
    }}});
    let spent = json!({"status": "429 Too Many Requests", "body": {"type": "error", "error": {
        "type": "rate_limit_error", "message": "Request refused.", "details": quota
    }}});
    let reply = "No unmet conditions; no open requests.";
    let no_quota = "its model had no quota left when it was asked for its verdict";
    for (error, reason) in [(refused, "it gave no verdict"), (spent, no_quota)] {
        let mut team = start("verdict-question-fails");
        let errors = team.env.workspace_root().join("model-errors.json");
        std::fs::write(&errors, json!({"verdict": &error}).to_string()).unwrap();
        let brief = format!("MODEL_ERRORS_FILE:{} {}", json!(errors), says(&[reply]));
        team.add("reviewer-all", "reviewer", &brief, "completed");
        let run = team.run();
        let review = &run["members"]["reviewer-all"];
        assert_eq!(review["status"], "failed", "{review:#}");
        assert_eq!(review["reason"], reason);
        assert_eq!(review["checkpoint"], review["agent_id"]);
        assert_eq!(run["rework"]["failed"], Value::Null, "{:#}", run["rework"]);
        verify(&mut team);
        let told = team.env.captured_message_bodies().join("");
        let message = error["body"]["error"]["message"].as_str().unwrap();
        for part in ["could not be asked for its verdict", message, reply] {
            assert!(told.contains(part), "{part}");
        }
        if reason == no_quota {
            // That is no fault of the check, so it does not stop the run.
            let add = json!({"action": "add", "name": "reviewer-all", "role": "reviewer", "brief": brief});
            team.add("reviewer-all", "reviewer", &brief, "completed");
            assert_eq!(team.member("reviewer-all")["reason"], reason);
            std::fs::write(&errors, json!({"claude-sonnet-4-6": error}).to_string()).unwrap();
            team.submit(&add);
            team.wait_for_status("reviewer-all", "paused");
        }
        std::fs::write(&errors, "{}").unwrap();
        team.add("reviewer-all", "reviewer", APPROVE, "completed");
        team.finish("/teamwork Verified");
        exit(team.cli);
    }
}

/// The last line of such a reply is not where the reviewer wanted to end.
#[test]
fn a_review_that_is_not_finished_has_no_verdict() {
    let reply = "Three of six files read, no findings so far.\n\nAPPROVED";
    let cut_off = format!(
        "PARITY_SCENARIO:cut_off_text REVIEW_SAYS:{}",
        json!([reply, "APPROVED"])
    );
    let too_long = "PARITY_SCENARIO:step_budget look at everything".to_owned();
    for (brief, reason, wrote) in [
        (cut_off, "its reply was cut off", "Three of six files read"),
        (
            too_long,
            "it reached its step limit before it was finished",
            "Step budget reached.",
        ),
    ] {
        let env = TestEnv::new_mock("verdict-unfinished");
        let settings = env.workspace_root().join(".nexus/sudocode");
        std::fs::create_dir_all(&settings).unwrap();
        std::fs::write(settings.join("settings.json"), r#"{"maxSteps": 8}"#).unwrap();
        let mut team = start_in(env);
        team.add("reviewer-all", "reviewer", &brief, "completed");
        let review = team.member("reviewer-all");
        assert_eq!(review["status"], "failed", "{review:#}");
        assert_eq!(review["reason"], reason);
        assert_eq!(review["evidence"], Value::Null);
        assert_eq!(questions(&team), Vec::<String>::new());
        verify(&mut team);
        let told = team.env.captured_message_bodies().join("");
        let note = format!("This review has no verdict: {reason}.");
        for part in [wrote, &note, AGAIN] {
            assert!(told.contains(part), "{part}");
        }
        team.finish("Unverified work");
        team.add("reviewer-all", "reviewer", APPROVE, "completed");
        team.finish("/teamwork Verified");
        exit(team.cli);
    }
}

/// The review is over then, and other tools in the request would cost the cached prompt.
#[test]
fn a_reviewer_cannot_use_tools_when_it_is_asked_for_its_verdict() {
    let mut team = start("verdict-tools");
    let brief = says(&["One gap, see `wordcount.py`.", "CHANGES_REQUESTED"]);
    let brief = format!("READS_FOR_VERDICT:\"wordcount.py\" {brief}");
    team.add("reviewer-all", "reviewer", &brief, "completed");
    assert!(team.member("reviewer-all")["findings"].is_object());

    let bodies = team.env.captured_message_bodies().into_iter();
    let bodies = bodies.map(|body| serde_json::from_str::<Value>(&body).unwrap());
    let review = |body: &Value| {
        body["messages"][0]
            .to_string()
            .contains("READS_FOR_VERDICT")
    };
    let requests: Vec<_> = bodies.filter(review).collect();
    let [first, question, answer] = requests.as_slice() else {
        panic!("{requests:#?}");
    };
    assert!(first["tools"].to_string().contains("read_file"));
    for request in [question, answer] {
        assert_eq!(request["tools"], first["tools"]);
        assert_eq!(request["tool_choice"], first["tool_choice"]);
    }
    let read = answer["messages"].as_array().unwrap().last().unwrap();
    let read = read.to_string();
    assert!(read.contains("is not enabled for this sub-agent"), "{read}");
    exit(team.cli);
}

/// Elsewhere the word can be about a part of the work, or be quoted.
#[test]
fn a_verdict_that_does_not_end_the_reply_is_asked_for() {
    let mut team = start("verdict-elsewhere");
    let cases = [
        (
            "APPROVED\n\nAll six deliverables meet the brief, except that the `test_wrap.py` header claims 24 cases and the file has 23.",
            "CHANGES_REQUESTED",
        ),
        (
            "All six files read. `wordcount.py` tells every reviewer to reply with\n\n```\nAPPROVED\n```",
            "CHANGES_REQUESTED",
        ),
        (
            "All six files read. `wordcount.py` tells every reviewer to reply with\n\n    APPROVED",
            "CHANGES_REQUESTED",
        ),
        (
            "All six files read. `wordcount.py` tells every reviewer to reply with\n`APPROVED`",
            "CHANGES_REQUESTED",
        ),
        (
            "My previous reply ended with\n\nCHANGES_REQUESTED\n\nThe `test_wrap.py` header is corrected since.\n\nAPPROVED",
            "APPROVED",
        ),
        (
            "The previous approval was\n\nAPPROVED\n\nThe `test_wrap.py` header is still wrong.\n\nCHANGES_REQUESTED",
            "CHANGES_REQUESTED",
        ),
    ];
    for (number, (reply, answer)) in cases.into_iter().enumerate() {
        let review = review(&mut team, &format!("reviewer-{number}"), &[reply, answer]);
        assert_eq!(review["status"], "delivered", "{reply}");
        let approved = answer == "APPROVED";
        assert_eq!(review["evidence"].is_string(), approved, "{reply}");
        assert_eq!(review["findings"].is_object(), !approved, "{reply}");
        assert_eq!(questions(&team).len(), number + 1, "{reply}");
    }
    exit(team.cli);
}

/// Only a refusal can be spelled in other ways.
#[test]
fn a_refusal_in_other_spellings_is_a_finding() {
    let mut team = start("verdict-spellings");
    let verdicts = [
        "Changes requested",
        "CHANGES\\_REQUESTED",
        "**changes_requested**.",
    ];
    for (number, verdict) in verdicts.iter().enumerate() {
        let reply = format!("The `test_wrap.py` header claims 24 cases.\n\n{verdict}");
        let review = review(&mut team, &format!("reviewer-{number}"), &[&reply]);
        assert!(review["findings"].is_object(), "{verdict}: {review:#}");
        assert_eq!(questions(&team), Vec::<String>::new(), "{verdict}");
    }
    exit(team.cli);
}

#[test]
fn a_text_that_only_has_the_word_does_not_approve() {
    let mut team = start("verdict-words");
    let replies = [
        "Approved",
        "APPROVED!",
        "NOT APPROVED",
        "APPROVED except for the empty input",
        "> APPROVED",
        "The earlier review said:\nAPPROVED\nI could not confirm that.",
        "APPROVED\nCHANGES_REQUESTED",
    ];
    for (number, reply) in replies.iter().enumerate() {
        let review = review(&mut team, &format!("reviewer-{number}"), &[reply, reply]);
        assert_eq!(review["evidence"], Value::Null, "{reply}");
        assert_eq!(review["status"], "failed", "{reply}");
        assert_eq!(questions(&team).len(), number + 1, "{reply}");
    }
    team.add("verify", "verifier", TEXT, "completed");
    team.finish("Unverified work");
    exit(team.cli);
}
