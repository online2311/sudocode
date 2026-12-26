//! Verify `TaskTurn::record_workspace` clears the recorded commit mark when
//! entering an unborn/orphan branch (even when the turn executes tools) and
//! emits `entered_notice()` upon returning to a commit-backed branch.
#[path = "support/capture_server.rs"]
mod capture_server;
mod common;

use capture_server::CaptureServer;
use common::TestEnv;
use pty_expect::PtySession;
use serde_json::json;

const COMMIT: &str =
    "git -c user.name=Fixture -c user.email=test@example.org -c commit.gpgsign=false commit -q -m init";
const NOTICE: &str = "The workspace changed since your last turn.";

fn sh(dir: &std::path::Path, script: &str) {
    let status = std::process::Command::new(common::resolve_sh())
        .current_dir(dir)
        .args(["-ec", script])
        .status()
        .unwrap();
    assert!(status.success(), "script failed: {script}");
}

fn latest_user_request_for(capture: &CaptureServer, prompt: &str) -> String {
    capture
        .bodies()
        .into_iter()
        .rev()
        .find_map(|body| {
            let messages = body["messages"].as_array()?;
            let first_user = messages
                .iter()
                .rev()
                .find(|m| m["role"] == "user" && !m.to_string().contains("\"tool_result\""))?;
            let text = first_user.to_string();
            text.contains(prompt).then_some(text)
        })
        .unwrap_or_else(|| panic!("missing request for prompt {prompt}"))
}

#[test]
fn orphan_branch_turn_with_tools_clears_workspace_once_and_reentry_notifies() {
    let env = TestEnv::new_mock("workspace-orphan-drift");
    let repo = env.workspace_root();
    sh(
        repo,
        &format!("git init -q -b main; echo v1 > tracked.txt; git add tracked.txt; {COMMIT}"),
    );

    let capture = CaptureServer::new(Box::new(|request, _| {
        let last = request["messages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()
            .to_string();
        if !last.contains("\"tool_result\"") {
            return json!({
                "type": "tool_use",
                "id": "probe-read",
                "name": "read_file",
                "input": {"path": "tracked.txt"}
            });
        }
        json!({"type": "text", "text": "DRIFT_TURN_OK"})
    }));
    capture.configure_env(env.config_home());

    let timeout = env.timeout();
    let send_turn = |cli: &mut PtySession, prompt: &str| {
        let before = common::turn_status_marker(cli);
        cli.send(&format!("{prompt}\r")).unwrap();
        cli.expect("DRIFT_TURN_OK").unwrap();
        common::expect_turn_complete_after(cli, &before, timeout, prompt);
        latest_user_request_for(&capture, prompt)
    };

    // Turn 1 on commit-backed `main` (runs `read_file`, recording `main`'s commit mark).
    let mut cli = env.spawn(&["--permission-mode", "read-only"]);
    common::expect_input_line_cleared(&cli, timeout, "ready 1");
    let turn1 = send_turn(&mut cli, "ON_MAIN_INITIAL");
    assert!(!turn1.contains(NOTICE), "{turn1}");
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);

    // Switch externally to an unborn orphan branch (still keeping tracked.txt in working tree).
    sh(repo, "git checkout -q --orphan unborn-branch");

    // Turn 2 on `unborn-branch` (also runs `read_file`, so `used_tools == true`!):
    // MUST emit `left_notice()` once and clear `state.workspace`.
    let mut cli = env.spawn(&["--permission-mode", "read-only", "--resume", "latest"]);
    common::expect_input_line_cleared(&cli, timeout, "ready 2");
    let turn2 = send_turn(&mut cli, "ON_ORPHAN_FIRST");
    assert!(
        turn2.contains(NOTICE) && turn2.contains("unborn or unavailable HEAD"),
        "expected left_notice when entering orphan branch: {turn2}"
    );

    // Turn 3 still on `unborn-branch` (also runs `read_file`):
    // MUST NOT repeat `left_notice()`.
    let turn3 = send_turn(&mut cli, "ON_ORPHAN_SECOND");
    assert!(
        !turn3.contains(NOTICE),
        "orphan branch notice must not repeat after a tool-using turn on the orphan branch: {turn3}"
    );
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);

    // Switch externally back to commit-backed `main`.
    sh(repo, "git checkout -q -f main");

    // Turn 4 back on `main`: MUST emit `entered_notice()`.
    let mut cli = env.spawn(&["--permission-mode", "read-only", "--resume", "latest"]);
    common::expect_input_line_cleared(&cli, timeout, "ready 4");
    let turn4 = send_turn(&mut cli, "BACK_ON_MAIN");
    assert!(
        turn4.contains(NOTICE) && turn4.contains("HEAD: null ->"),
        "expected entered_notice when returning from orphan branch to main: {turn4}"
    );
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
}
