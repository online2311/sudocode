//! Opt-in acceptance target; original individual Cargo test targets stay available.

#![allow(
    clippy::duplicate_mod,
    reason = "Original test modules keep their own helper namespaces."
)]

#[path = "../pty_agent_rules.rs"]
mod pty_agent_rules;

#[path = "../pty_approval_keys.rs"]
mod pty_approval_keys;

#[path = "../pty_bash_looks.rs"]
mod pty_bash_looks;

#[path = "../pty_board_reading.rs"]
mod pty_board_reading;

#[path = "../pty_collaboration_dag_and_return.rs"]
mod pty_collaboration_dag_and_return;

#[path = "../pty_collaboration_interrupted.rs"]
mod pty_collaboration_interrupted;

#[path = "../pty_collaboration_permissions.rs"]
mod pty_collaboration_permissions;

#[path = "../pty_collaboration_resume.rs"]
mod pty_collaboration_resume;

#[path = "../pty_collaboration_rework.rs"]
mod pty_collaboration_rework;

#[path = "../pty_collaboration_schedule.rs"]
mod pty_collaboration_schedule;

#[path = "../pty_collaboration_verdict.rs"]
mod pty_collaboration_verdict;

#[path = "../pty_coordinator_wake.rs"]
mod pty_coordinator_wake;

#[path = "../pty_experimental_gating.rs"]
mod pty_experimental_gating;

#[path = "../pty_goal_budget_and_stall.rs"]
mod pty_goal_budget_and_stall;

#[path = "../pty_goal_budget_stall.rs"]
mod pty_goal_budget_stall;

#[path = "../pty_goal_completion_check.rs"]
mod pty_goal_completion_check;

#[path = "../pty_goal_verification.rs"]
mod pty_goal_verification;

#[path = "../pty_grill_me.rs"]
mod pty_grill_me;

#[path = "../pty_handoff.rs"]
mod pty_handoff;

#[path = "../pty_kill_after_end.rs"]
mod pty_kill_after_end;

#[path = "../pty_long_report.rs"]
mod pty_long_report;

#[path = "../pty_member_contract.rs"]
mod pty_member_contract;

#[path = "../pty_member_guard.rs"]
mod pty_member_guard;

#[path = "../pty_member_lineage.rs"]
mod pty_member_lineage;

#[path = "../pty_member_model.rs"]
mod pty_member_model;

#[path = "../pty_member_quota.rs"]
mod pty_member_quota;

#[path = "../pty_member_takeover.rs"]
mod pty_member_takeover;

#[path = "../pty_memory_provenance_staleness.rs"]
mod pty_memory_provenance_staleness;

#[path = "../pty_peer_teamwork.rs"]
mod pty_peer_teamwork;

#[path = "../pty_refused_calls.rs"]
mod pty_refused_calls;

#[path = "../pty_run_stats.rs"]
mod pty_run_stats;

#[path = "../pty_swarm.rs"]
mod pty_swarm;

#[path = "../pty_swarm_brief_status.rs"]
mod pty_swarm_brief_status;

#[path = "../pty_swarm_channels.rs"]
mod pty_swarm_channels;

#[path = "../pty_swarm_direct_wake.rs"]
mod pty_swarm_direct_wake;

#[path = "../pty_swarm_groups.rs"]
mod pty_swarm_groups;

#[path = "../pty_swarm_helper.rs"]
mod pty_swarm_helper;

#[path = "../pty_swarm_rate_limits.rs"]
mod pty_swarm_rate_limits;

#[path = "../pty_task_decision_ledger.rs"]
mod pty_task_decision_ledger;

#[path = "../pty_teamwork.rs"]
mod pty_teamwork;

#[path = "../pty_teamwork_interview.rs"]
mod pty_teamwork_interview;

#[path = "../pty_teamwork_offer.rs"]
mod pty_teamwork_offer;

#[path = "../pty_teamwork_retry.rs"]
mod pty_teamwork_retry;

#[path = "../pty_tool_failure_kind.rs"]
mod pty_tool_failure_kind;

#[path = "../pty_verifier_evidence.rs"]
mod pty_verifier_evidence;

#[path = "../pty_workspace_changes.rs"]
mod pty_workspace_changes;

#[path = "../pty_workspace_drift.rs"]
mod pty_workspace_drift;

#[path = "../pty_write_guard.rs"]
mod pty_write_guard;
