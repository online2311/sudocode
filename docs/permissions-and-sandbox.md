# Permissions and Sandbox

`scode` gates every filesystem and shell tool call through a permission
mode and, on Linux, optionally through a user-namespace sandbox.

## Permission modes

| Mode | Behavior |
|---|---|
| `read-only` | Read tools and web tools execute. Filesystem and shell mutations are denied. |
| `workspace-write` | Writes execute inside the current workspace. Ambient shell mutations request approval. |
| `danger-full-access` | All tool calls execute. |

Select a mode with `--permission-mode <MODE>` or set
`permissions.defaultMode` in `.scode.json`. The runtime default is
`danger-full-access`.

Co-host controllers can also assign the runtime modes `prompt` (each privileged
call requires approval) and `allow` (the runner has approved tool execution).
The standalone `--permission-mode` flag accepts the three modes in the table.

```bash
scode --permission-mode workspace-write
```

## What a session can reach

A session's file tools act on a VFS, with one mount per directory the
session is given. Files are mounted where they live, not copied, so they
remain the source of truth: an editor open beside `scode` edits the same
bytes, and a change made outside the session is visible inside it.

A session is given its workspace. To give it more, list the directories:

```json
{ "additionalDirectories": ["/home/you/other-checkout"] }
```

A path under none of those roots belongs to no mount and is refused — which
is how a second checkout, an ssh key, or a sibling project stays outside a
session that was not given it. The setting is not one the agent can change
for itself; a session that could widen its own reach would not be contained
by it.

This is the same filesystem a co-hosted agent runs on inside
`nexusd-cluster`, reached through the same tools. The two hosts differ in
which kernel answers, not in what a tool call means.

## Tool and workflow guards

These runtime checks apply on top of the session permission mode:

- **Read-before-write (`write_file`).** In active sessions, `FileViews` keeps
  in-memory SHA-256 digests of non-empty files seen through `read_file`
  (partial reads record the whole-file digest; digests are not persisted across
  restarts or resumes). `write_file` (after any `.drafts/` redirection) refuses
  to overwrite an existing non-empty file that has not been read in the session
  or that changed since the last read, asking the model to call `read_file`
  first. Empty files and files `read_file` cannot display are not blocked.
  `edit_file` does not require a prior `read_file`, and refreshes the digest only
  if the stored view was still current. On host workspaces, symlink and case
  aliases are canonicalized; virtual VFS backends use normalized VFS paths.
- **Interview mode (`/grill-me`, experimental).** While `experimental.grillMe`
  runs an interview turn, tool definitions and pre-admission checks restrict the
  model to `read_file`, `glob_search`, `grep_search`, `AskUserQuestion`, and
  `finish_interview`. After confirmed transition to planning, `write_plan`
  replaces `finish_interview`. Other tool calls are denied as read-only and
  calls run serially; `AskUserQuestion`, `finish_interview`, and `write_plan`
  must each be called alone, and handoffs are blocked while skipped decisions
  remain unresolved. Three consecutive rejections stop the interview. See
  [interview mode](usage.md#interview-mode-experimental).
- **Collaboration runs (`/teamwork` and `/swarm`, experimental).** Coordinator
  turns can use only read-only inspection tools (`agent_list`, `read_file`,
  `read_tool_output`, `glob_search`, `grep_search`, `AskUserQuestion`,
  `pid_status`, `pid_output`) plus their mode's coordination tools (`teamwork`,
  or `swarm` and `swarm_*`), and must delegate edits. Members spawn as
  subagents (`worker` as `general-purpose`, `reviewer` as `Explore`, `verifier`
  as `Verification`) inheriting the parent turn's permission mode (never
  exceeding it; defaulting to `workspace-write` without a dispatch context).
  Artifact paths must be workspace-relative; active workers cannot claim
  overlapping paths (capped at 64 written paths per worker), and returned
  workers cannot call `write_file` or `edit_file` outside their assigned
  `scope`. Member `write_file`/`edit_file` checks and verification capture
  refuse paths crossing symbolic links (checked through `FsBackend`, plus host
  metadata when a host workspace root exists). Draft-intent `write_file` calls
  redirect into `.drafts/` through the active filesystem backend (with a
  timestamp suffix on collision and symlink checks on the target); `edit_file`
  never timestamp-redirects and only opens an existing `.drafts/<file_name>`
  when the requested path is absent. Verification directory expansion skips
  `.git`, `.scode`, and `.sudocode-agents`, capped at 1,024 directories, 512
  regular files, and 64 MiB total. See
  [Teamwork and Swarm](usage.md#teamwork-and-swarm-in-the-repl-experimental).

## Model requests through Nexus

Co-hosted agents require a Nexus model mount. Build `nexusd-cohost` with
`--features daemon,driver-ai` and provision an `anthropic` or `openai` mount
through the daemon's typed `Setattr` RPC (`entry_type: 2`). The mount owns
`base_url`, `api_key` and `blob_root` in its `backend_params`.

Point the corresponding provider in `sudocode.json` at that VFS path:

```json
{
  "auth_modes": {
    "api-key": {
      "anthropic": { "baseUrl": "nexus:///model" }
    }
  }
}
```

Keep the normal model-to-provider mapping. Credentials belong to the mount;
scode does not load a provider credential for a `nexus://` route. Requests
and streamed responses use the session's filesystem identity and kernel
hooks. Subagents inherit the same requirement, including fallback models,
summaries, compaction and Anthropic token estimates. A missing or refused
mount returns an error; an HTTP fallback is refused.

The supported formats are Anthropic Messages, OpenAI Chat Completions and
OpenAI Responses. Gemini and Codex subscription routes are refused in a
co-host.

A CLI attached through `~/.nexus/run/node.json` uses that same authenticated
node connection for `nexus:///mount` model requests. Its workspace tools and
history remain local. The node's existing
model mount and native hooks enforce the policy; the CLI has no separate DLP
service. A node record used only for A2A does not change a configured HTTP
model route. Direct HTTP CLI routes have no mandatory DLP; deployment-managed
CLI profiles must select a Nexus model mount to enable it. A CLI without a
node record retains its configured HTTP connections.

## Co-hosted session recovery

The managed-agent RPC returns two identifiers for a co-hosted run:

- `session_id`: the existing process handle for `get_session_v1`, `cancel_v1`
  and `/proc/<pid>`.
- `durable_session_id`: the transcript key at
  `/sessions/<sid>/transcript.jsonl`.

After stopping the old run with `cancel_v1` (`mode: "session"`), call
`start_session_v1` with the same agent, owner, zone and repository mappings,
plus `resume_session_id` set to the saved **durable** ID. Successful recovery
returns a new process handle and the same durable ID. The original messages
are loaded through the VFS and subsequent turns append to that transcript.
Native stream snapshots replace the previously loaded view, so a turn-ending
save or compaction does not duplicate older messages on recovery.
Standalone CLI session paths and `--resume` keep their existing behavior.

A still-running worker holds a kernel advisory lease on the session. Cancel
signals that worker; retry recovery once it has finished its last write and
released the lease. After a daemon crash, the lease expires within 60 seconds.
This is explicit stop-and-resume, not automatic failover or storage fencing
under network partitions.

Ownership and repository bindings are recorded in transcript metadata and must
match on recovery. Old transcripts without these bindings cannot be adopted by
this RPC; they require a separate migration. Missing, malformed or mismatched
sessions fail without falling back to a fresh session. Raw subprocesses keep
using their existing ACP restoration path.

## Linux sandbox

On Linux `scode` can run tools inside a user-namespace sandbox via
`unshare` (no root required).

Filesystem modes:

- `off` — tools share the host filesystem.
- `workspace-only` — tools see the current workspace and the standard
  read-only mounts.
- `allow-list` — tools see the workspace plus an explicit set of mounts.

Network isolation is independently configurable.

`scode` detects Docker, Podman, and other container markers via
`/.dockerenv`, `/run/.containerenv`, env hints, and `/proc/1/cgroup`, and
surfaces the detection through `scode sandbox` and `scode doctor`.

```bash
scode sandbox --status
```

## Inspecting the current state

```bash
scode doctor
```

`scode doctor` reports the resolved permission mode, the active sandbox
configuration, and any container markers detected on the host.
