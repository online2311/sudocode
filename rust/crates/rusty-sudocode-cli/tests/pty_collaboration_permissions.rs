//! The coordinator delegates writes; members inherit the parent permission ceiling.
mod common;
use common::TestEnv;
use serde_json::json;
use std::time::Duration;

#[test]
fn collaboration_writes_require_both_role_and_parent_permission() {
    for mode in ["danger-full-access", "read-only"] {
        let env = TestEnv::new_mock("collaboration-writes");
        let mut cli = env.spawn_with_env(
            &["--permission-mode", mode],
            &[("SUDOCODE_EXPERIMENT_TEAMWORK", "1")],
        );
        let timeout = Duration::from_secs(20);
        cli.set_default_timeout(timeout);
        common::expect_input_line_cleared(&cli, timeout, "ready");
        let write = |path: &str| {
            env.tool_batch_prompt(&json!([{
                "id":"write", "name":"write_file", "input":{"path":path,"content":"owned"}
            }]))
        };
        let direct = write("direct.txt");
        let before = common::turn_status_marker(&cli);
        cli.send(&format!("/teamwork [skip-interview] {direct}\r"))
            .unwrap();
        common::expect_turn_complete_after(&cli, &before, timeout, "coordinator write");
        assert!(!env.workspace_root().join("direct.txt").exists());
        let delegate = env.tool_batch_prompt(&json!([{
            "id":"delegate", "name":"teamwork", "input":{
                "action":"add", "name":"writer", "brief":write("worker.txt")
            }
        }]));
        cli.send(&format!("{delegate}\r")).unwrap();
        cli.expect("Sub-agent worker writer: completed").unwrap();
        let artifact = env.workspace_root().join("worker.txt");
        if mode == "read-only" {
            assert!(!artifact.exists());
        } else {
            assert_eq!(std::fs::read_to_string(artifact).unwrap(), "owned");
        }
        cli.send("/exit\r").unwrap();
        assert_eq!(cli.expect_eof().unwrap(), 0);
    }
}
