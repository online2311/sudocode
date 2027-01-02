# Usage

Day-to-day `scode` workflows.

## Installation and updates

Choose daemon-free execution or shared local services with
[`scode setup`](shared-services.md). The runtime owner, installation behavior
and separate collaboration-enrollment boundary are defined there.

Install macOS/Linux with the [installer](../install.sh), or choose a platform
package from [GitHub Releases](https://github.com/sudoprivacy/sudocode/releases/latest).
Release builds check for updates in the background when an interactive terminal
session starts. A cached newer release offers **Update now**, **Skip**, or
**Skip until next version** before the session starts. The next launch shows a
newly discovered version. The check runs at most once per 20 hours after
a successful refresh, in the local config home's `cache/release.json`.

```sh
scode update --check
scode update
scode update --version vX.Y.Z
```

Selecting **Update now** installs the checked release and restarts with the same
arguments and working directory. Self-update works on macOS, Linux and Windows;
`scode update` also provides an explicit installation command. Set
`SCODE_CHECK_UPDATES=0` to disable startup checks; `1` enables them in a source
build as well. An unavailable service leaves the terminal usable and retains the
previous metadata.

On Windows another program, often a virus scanner, can have `scode.exe` open
for a moment. An update waits up to ten seconds for it. If the file stays in
use, the update reports that it was not installed and the installed version is
unchanged; run `scode update` again.

The default source is GitHub, with COS as the metadata fallback. Choose the China
mirror explicitly with `SCODE_MIRROR`:

```sh
export SCODE_MIRROR=https://sudowork-release-1309794936.cos.ap-beijing.myqcloud.com/sudocode/release/latest
```

An explicit mirror supplies its version pointer, archive and published checksum
manifest. Both the installer and updater resolve `/latest` once, then download
from the immutable sibling `vX.Y.Z` directory. A versioned mirror directory pins
its own version. The publisher verifies the complete mirror before promoting the
pointer; the client verifies the downloaded archive's SHA-256 before installation.

## Terminal startup information

The startup information frame fits the terminal's current column width. Long
paths, endpoints and other values wrap without truncation. ANSI styles and
Unicode graphemes use the same terminal-cell layout as conversation scrollback.
Narrow terminals show a compact wordmark instead of wrapping the large logo;
when there is no room for a frame and its padding, information appears unboxed.

## Persistent peer descriptions

Model-backed compaction publishes what each peer wants other agents to know
about its current work, so that they can tell whether to coordinate, avoid
overlapping work, or ask it something. The agent decides what matters; the text
is one paragraph of at most 600 characters, and longer text is shortened. This
is always on; a leftover `experimental.peerDescriptions` setting is accepted and
ignored.

The existing compaction call produces optional description metadata alongside
its checkpoint. It adds no separate summarizer or repair request. Tool-output pruning, skipped or
failed compaction, and ordinary turns preserve the previous description and
its timestamp. Child agents retain their existing task descriptions.

The source of truth is `/agents/<name>/description.json` in the actual peer
mailbox namespace. Without a Nexus node, that path is relative to
`~/.nexus/sudocode/local-mailbox/`. The record contains `description`,
`updated_at`, and `source_session_id`. It survives process exit and resume;
resuming an older session does not restore an older description. The owning
agent publishes its task description after its checkpoint commits. A description changed
during compaction is preserved. Native filesystem locks exclude concurrent
writers; node backends retain their advisory lease guarantee unless they
provide conditional writes.

When an interactive scode or a stock Codex or Claude Code bridge attaches to a
Node, it publishes its frontend, machine name and workspace basename in the
optional `attachment` field. Peers see this label before the first task
description.
Reattaching preserves the last task and its timestamp. A later compaction
updates the task and retains the attachment.

`agent_list` reads these records and returns optional `attachment`,
`description` and `description_updated_at` fields. Terminal cards show the description and its
age. Missing or unreadable metadata never removes an otherwise reachable peer.
The timestamp records the last description refresh and does not assert that a
peer is running. Descriptions persist until replaced or explicitly removed.

An agent's name is its identity: the `agentName` setting, or by default the
workspace folder name plus a short hash of its path. For a long-lived role, set
a readable `agentName` when the agent is first created. Renaming an existing
agent gives it a new identity and leaves its conversations under the old name.

Standalone workspaces can have spaces, Unicode characters, and percent signs in
their names. Local file tools and peer messaging use the same workspace spelling.

Liveness is separate from these stored descriptions. Each `agent_list` row
carries one `active` bit: a peer seen online in the zone, or a running subagent
task. `active_only` keeps those rows. `active: false` means not seen online.

Stored descriptions are not injected into ordinary system prompts or compacted
continuations. Description instructions and a bounded hint of the latest
preserved user intent are appended only to the existing final compaction
instruction. Cached system/tool definitions, historical messages, and the
retained recent tail keep their existing bytes and boundaries. The experiment
is off by default; disabling it preserves the original request and listing
shape.

## Editing a prompt

`Ctrl+U` clears the current draft. You can immediately continue typing or paste
replacement text. Pasting inserts at the cursor and preserves text on either
side. Long or multiline pastes appear as compact placeholders; submitting the
prompt expands them back to the original content, including subsequent typing.

`Up` first moves to the start of the logical line, then walks prompt history;
`Down` moves to its end or restores the saved draft from history. Real newlines,
not terminal wrapping, define these boundaries. Navigation and subsequent
typing share the editor's current buffer and cursor, even in one key burst;
no redraw is required between them. On an empty draft, `Up` recalls queued
human messages before history, leaving inbound peer messages queued.

## Steering, queueing and cancellation

These controls apply to the REPL. Starting with
`SUDOCODE_INTERRUPT_QUEUE_MODE=off`, like `/config set queue off`, disables
the queue: a message that would wait for the next turn is refused instead.

While the model or tools are working:

| Key | Behavior |
| --- | --- |
| Enter | Offer the message within the current task. |
| Tab | Queue the message for the next turn; slash command completion keeps Tab. |
| Esc with queued messages | Flush the entire queue into the current task. |
| Esc with a sent message still waiting and nothing queued | Interrupt the current turn and start the next one with that message. |
| Esc without pending messages, or Ctrl+C | Cancel the current turn. Ctrl+C always cancels. |

Steering adds ordinary input to the conversation, without an instruction to
abandon the original task. The model can use a suggestion or treat it as FYI.
Sampling yields at replayable text or before a tool is admitted. Consecutive
thinking blocks remain complete and unchanged. Already admitted tools finish
and their results reach the model before the new input.
Flush preserves the unsent draft and does not add an interruption marker.
A message that was sent can therefore wait as long as a tool runs. Esc then
stops that tool: the turn ends as a cancelled turn does, and the waiting
message starts the next turn at once. The footer shows `Esc interrupt and
send` while Esc does this.
Cancelling with Esc also keeps the unsent draft; Ctrl+C clears it.

The pending area distinguishes `queued` from `steering`. A steering message
stays visible until it enters the conversation. `Up` recalls explicitly queued
human input, keeping peer messages and accepted steering out of the editor.
Cancellation preserves unapplied messages without automatically restarting
work; Enter or Esc resumes that retained queue. A second Ctrl+C within 800 ms
exits. Session management commands require an idle turn and return immediately
when work is active.

Exit (`/exit`, `/quit`, Ctrl+D or the second Ctrl+C) ends a running turn; a
slash or `!` command that is already running finishes first. Input submitted
before the exit that had not started does not run, and exit prints how many
such inputs there were.

For an interactive peer, `send` accepts `delivery: "steer"` (default) or
`delivery: "queue"`. Peer provenance and message bodies remain intact. Other
hosts deliver at their turn boundaries. Delivery intent never grants a peer
permission to cancel the human's task; the existing structured subagent
shutdown request remains a separate control operation.

## Goals, plans and progress

Start a persistent goal in the interactive terminal with
`/goal Reproduce the resize bug and verify the fix in a PTY`. An ordinary
prompt does not opt the session into automatic continuation.

| Command | Effect |
| --- | --- |
| `/goal` or `/goal get` | Show the objective, status, usage and any proposed changes. |
| `/goal <objective>` or `/goal create <objective>` | Start a goal. Only one unfinished goal can exist in a session. |
| `/goal edit <objective>` | Correct the objective and invalidate the old implementation approval. |
| `/goal accept` or `/goal reject` | Decide whether to apply a proposed task correction. |
| `/goal pause` or `/goal resume` | Stop or restart automatic turns. Use Ctrl+C to cancel work in progress. |
| `/goal --max-turns 20 --max-tokens 500000 --max-time 30m <objective>` | Start a goal with a budget. Each limit is optional. |
| `/goal resume --max-turns +10` | Extend a limit. Without `+`, the number replaces the limit. |
| `/goal complete` or `/goal clear` | Retain the finished goal or remove the current task and its progress. |

The task definition answers four different questions. **Objective** names
the outcome. **Context** explains the starting point. **Constraints** limit
implementation choices, for example keeping terminal input event-driven.
**How to verify** names an observable check, for example measuring p95
keystroke latency before and after the change on the same PTY workload.
Commands in backticks there are required checks, and `/goal` lists them as
`Required checks`. A fenced block holds one command per line. The rest is for
whoever judges the result.

A goal tracks execution status and usage. A plan adds an implementation and
a review revision. It inherits the goal's task definition, so the model can
submit just the implementation. Reviewing a revised definition changes the
goal only when the user approves that revision. The model can also suggest a
correction independently through `update_goal` with `proposed`. Automatic turns
wait for a decision. A plan alone never enables automatic continuation.
Use `TodoWrite` for visible multi-step progress. A single step can skip it.

### What completes a goal

After files change for a goal (or whenever the goal has required checks in
`how_to_verify`), the model cannot complete the goal on its word. The engine
compares the claim with its own record of shell commands:

| The model's claim | Result |
| --- | --- |
| No file changed for this goal and there are no required checks. | The goal completes. |
| Every required check and every command it names passed on the final files, and there is at least one. | ``Goal · complete · Checked with `cargo test` `` |
| There are no required checks and it says why no command can check the result. | `Goal · complete · Not verified: <reason>` |
| Anything else (including `unverified` or no edits while required checks remain), or a background agent is still working. | The goal stays active, and the model learns which command is missing, failed or out of date. |

The exit code has to speak for the check. `cargo test; echo done` and
`cargo test | tail` report success after a failed test, so they do not count
unless they are user-authored or user-approved required checks. The same goes
for a check inside a loop, an `if` or a function, for `! cargo test`, for
`PowerShell` commands (unless user-approved as required checks), and for
anything else whose exit code is unclear. If a match is the check, use
`grep -q`; `! grep -q` checks that there is none. The rules read the command as
Bash. Use `&&`, or run the check by itself. A leading `cd` to the workspace
makes no difference. When the model starts a goal itself, its required checks
have to meet these rules too and remain unapproved until you review them.

A passing command stops counting when a changed file, the task or the Git commit
changes after the command starts. Committing only the changed files keeps it. A
background command counts once it has exited with code 0. Work by subagents counts
too. `/goal complete` is your own decision and needs no check. Required checks
in `how_to_verify` stay enforced even when no file changed or the model passes
`unverified`; if a required check cannot run, the model must propose a revised
`how_to_verify` for your review or ask you to run `/goal complete`.

The record has limits. It covers workspace files changed by `write_file` or
`edit_file`, files changed by `bash` or `PowerShell` on local workspaces, and
the latest 64 commands. With more than 512 changed files, more than 64 MiB of
them, or a changed file behind a symbolic link inside the workspace, no check
can prove the result, so the goal ends only as `Not verified` (when there are
no required checks) or by your `/goal complete`. Shell edits on virtual
filesystems without a host workspace root, and changes made only by an MCP
server, a plugin or an external caller, are not tracked; outside Git, the shell
diff scan is bounded to 4,096 files (skipping common build/cache directories).
Uncommitted changes to other files are not noticed. Edits count while the goal
is paused or complete too, so a goal that you resume can need a new check. A
check proves that a command passed, not that it tests the right thing.

### Budgets and early stops

A goal stops by itself when more automatic turns are unlikely to help. The
terminal shows the reason once, and `/goal` shows it again later.

| Status | When a goal gets it |
| --- | --- |
| `budget_exhausted` | A turn, token or time limit is reached. |
| `stalled` | Three automatic turns in a row call no tools, or four turns repeat a failed call without progress in between. |
| `blocked` | The same call fails in two turns in a row because of its environment, without progress, or the model reports a blocker. |
| `paused` | You pause it, or a turn fails or is interrupted. |

Limits are checked after each turn, so the last turn can go past a token or
time limit. Progress is a successful `write_file` or `edit_file`, a newly
completed todo, a new confirmed or rejected entry in the decision ledger, or
success of a call that failed before. Files that a shell command changes do not
count. A different failing command starts the count again, but a refused
completion counts as the same call whatever it names. The model gets a
warning before the goal stalls. `/goal resume` moves a reached limit by the amount that the goal started
with. For example, `--max-turns 20` becomes 40, then 60. A new limit must be
higher than what the goal has already used. `--max-time` accepts `ms`, `s`, `m`
and `h`, and plain numbers are seconds.

Set default limits for new goals in `settings.json`. Goals have no limits
unless you set them here or in the command.

```json
{"goal": {"defaultBudget": {"maxTurns": 50, "maxTokens": 2000000, "maxElapsedMs": 3600000}}}
```

### Decision ledger

The model can save confirmed facts, rejected hypotheses with their evidence and
open questions through the `decisions` field of `TodoWrite`. The ledger is part
of the session's task state. It survives compaction and resume, so the model does
not test a rejected idea again. Each list holds up to 16 entries of 512 bytes.
The engine sends the ledger with a user turn when it changed or when the model
has not seen it for ten turns. It never changes the cached system prefix. The
first goal of a session keeps the entries saved before it. A later goal starts
with an empty ledger, and `/goal clear` also empties it.

### How automatic turns are admitted

The engine drains controls and real inputs before considering internal goal
work. Human guidance, peer messages, answered questions and background results
keep their original delivery semantics. An internal continuation carries a
ticket through the prompt path. It has no editable queue entry or user echo.
Pending interactions and active background tasks delay continuation. An
interrupted or failed goal turn pauses the goal.

The engine injects the current task at the turn boundary. Its variable text
stays outside the cached system prefix. The model can read the same facts with
`get_goal`, create a goal on explicit request with `create_goal`, or use
`update_goal` to propose a correction or report status, with `checks` or
`unverified` when it completes a goal. Only the user can
resume a paused goal. Hosts using the native ACP input queue can expose the
same commands without starting a separate scheduler.

### What two contexts share

The session owns its task state beside the transcript at `*.tasks.json`.
Each task snapshot is limited to 2 MiB.
Task definitions have immutable revisions. Goal and Plan reference them.
The latest successful whole-list Todo write wins for the same goal. A tool
from a replaced goal cannot overwrite the next goal's progress. The snapshot also
holds which files changed for the goal and digests of the commands that checked
them, without the command text. An explicit
`SUDOCODE_TODO_STORE` remains a host override. Older workspace checklists can
still be read. Compaction reassembles progress after the summary arrives and
checks the resulting history against the current budget.

With shared session history enabled, two processes resuming the same SID have
separate model contexts. They share task facts and bounded reports of completed
work. Reports are evidence to check, and never grant permission to run a tool.
A fork receives a new SID and no automatic execution ticket. A continuation
requires a confirmed commit. The session releases its writer lock before
inference. If the previous owner's retirement cannot be established, the
claim stays fenced.

Task state and pending interactions use the same storage rules. Native
sessions update snapshots under an OS lock. Remote files use conditional
writes. When a managed sessions mount reports that conditional access is
unsupported, a fresh path can use its durable append log. Existing files
stay in their original format. The first committed successor of a revision
wins. A writer must observe its own accepted record before dispatching work
or acknowledging a decision. If the result is uncertain, reopen the session
to read the committed state before deciding what to do next.

Back up the transcript, tasks and interactions together. A managed log
retains earlier revisions and can exceed the size of a single snapshot.
Restoring the session requires a runtime that can replay that format.

## Global and project directories

All native config paths resolve through `runtime::config`. The same roots own
settings, model configuration, memory, and explicitly installed CLI packages:

| Scope | Directory override | Default |
| --- | --- | --- |
| Global | `SCODE_GLOBAL_CONFIG_DIR` | `~/.nexus/sudocode` |
| Project | `SCODE_PROJECT_CONFIG_DIR` | `<cwd>/.nexus/sudocode` |

`SCODE_GLOBAL_CONFIG_DIR` takes priority over the legacy `SUDO_CODE_CONFIG_HOME`
spelling, which remains supported. Empty config-directory overrides are ignored.
A relative project override resolves against the session working directory.
A relative global override retains the existing process-cwd-relative behavior;
use an absolute path for a global root shared across projects.

The local log is `~/.nexus/logs/scode.log`. With an override of the global directory
it is `logs/scode.log` in that directory instead, so an isolated run does not write
to your log. When Sudowork starts `scode`, the log is always
`~/.nexus/logs/sudoclaw.log`. `SCODE_LOG_PATH` names the file itself and takes
priority over all of these.

Within each root, `settings.json` contains runtime settings and `sudocode.json`
contains model/provider configuration. The global `sudocode.json` supplies the
base; the project file deep-merges on top. Project `settings.local.json` adds
machine-local overrides. Legacy global `scode.json` and project `.scode.json`
remain readable. Existing files keep their names; no duplicate config file or
automatic migration is introduced. The account selection (`auth_profile`)
remains owned by global `settings.json` and project `settings.local.json`.

Responses stream by default. Set `"streaming": false` in `sudocode.json`
to show each response after it completes. Through a Claude Messages gateway,
this requests a complete JSON response.

### Standalone sessions and the local Nexus node

To let the local Nexus service manage a native CLI in your current terminal,
use an existing controller identity authorized to manage sessions:

```bash
scode managed --controller-agent-name my-controller -- --model sonnet
scode managed --controller-agent-name my-controller -- --resume
```

Use the controller’s `agent` name from its `credential.json` in the local node’s
`agents_dir`. The terminal workspace uses a separate agent name. Arguments after `--` are ordinary
scode options. This entry requires a local loopback node and a terminal on all
three standard streams. It does not create a terminal or offer terminal detach/history replay. ACP
clients can recover bounded live output or a separate persisted conversation
snapshot through the shared recovery handler described in [ACP](acp.md).

The same scode process completes admission and runs in your existing terminal.
Your shell retains OS process ownership; no resident launcher is created.
Typing, rendering and scrollback stay on the native CLI path. The service owns
admission, instance status and cancellation. Terminal and external ACP clients
can submit prompts and answer approvals in the same session. The engine owns
the input queue and pending requests: the first valid answer wins and the other
surface dismisses its matching prompt. Slash commands and session settings stay
in the terminal. ACP clients may also list, inspect, cancel and close this session.
Closing the management connection requests normal CLI shutdown and terminal
restoration. The service retires the managed instance but does not attest OS
exit or forcibly kill a suspended host. Direct `scode` remains available without
managed admission.

Clearing, resuming or forking inside the CLI changes the active transcript while
retaining its control address. Managed status reports the current durable session
ID; it is distinct from the service instance ID. See [ACP](acp.md) for the control
capabilities and identity fields.

Standalone `scode` reads `~/.nexus/run/node.json` when selecting its peer
namespace. Starting or resuming an ordinary session does not require that node
to answer or this agent's bundle to be ready. A present but unusable record,
missing credential files or an identity mismatch leave A2A unavailable with
the actual cause in `/status` and tool results. They do not redirect messages
to a disk inbox or prevent ordinary model and workspace work.

Background receive failures share one diagnostic reporter across the receiver's
conversations. It retains the first error, changed errors and repeat counts in
the existing rotated local `scode.log` / `sudoclaw.log`; `SCODE_LOG_PATH` can
select the file. A healthy peer does not hide another peer's failure. Retrying
task-completion persistence uses the same reporting implementation. Services
which own terminal notices emit at most one reminder per minute and report
recovery only after all observed failures clear and checks stay healthy.
See [background retry diagnostics](design/background-retry-diagnostics.md)
for the shared implementation and repository audit.

Background receiver errors are available as `Last RX error` in `/status` and
`last_receiver_error` in the structured peer status. This is the most recent
failure in the current process, not a claim that the node remains offline.
It is retained with the receiver's transient state and removed when its last
receiver stops. Hosts can also subscribe to structured tracing. Ordinary
receivers use this status and the local log without emitting terminal notices;
retries continue without writing into the terminal's input area.

The current condition is reported separately as `Health` in `/status` and
`health` in the structured peer status. It reads the same retry diagnostics, so
it clears when they confirm recovery: every failed check has succeeded again
after a short quiet period. An outage younger than 30 seconds stays `ok`, and
`/status` lists the scope being retried; most outages recover on the next
attempt. A longer one is `degraded`, with each failing scope and its detail.
The REPL footer then shows `A2A: <scope> failing for <time> · /status` until
receiving recovers. `failing` means the node binding itself cannot be used.
`SUDOCODE_A2A_DEGRADED_GRACE_MS` changes the 30 second grace period.

Sending is reported as `Sending` in `/status` and `sending` in the structured
peer status: how many sends wait in the queue for an unconfirmed delivery to
be retried, and how long the oldest has waited. Once it has waited past the
same grace period, the footer shows `A2A: <n> sends queued for <time>`, beside
any receiving problem, until the queue empties. A queued send is retried, less
often the longer it waits, for up to 24 hours; one that never gets through is
then dropped and the model is told to resend it if it still matters.

The connection record alone does not start Nexus. In shared mode, an
interactive or ACP session whose workspace-derived Agent has no credential yet
is issued one by this OS user's registered local Box in the background, without
a prompt or restart. `scode setup --mode shared` does the same for the current
workspace and reports the outcome; `scode setup --check` shows the Agent's
actual credential state. Configured `agentName` values are never claimed: ask
the node owner to mint them. A node this user does not own is never asked to
issue: the footer says A2A is not joined, and `/status` and setup say whether
`scode setup --mode shared` or the node owner can fix it. Shared mode
covers every workspace, so a verified peer is any session of the node owner.
An explicit [local-owner registration](shared-services.md#recover-an-existing-local-box)
can resume the same locally owned Box after shared selection. A missing record still
selects the same-machine disk namespace for that process. When a node was
selected, its tools and original receiver share one binding: the receiver
retries local configuration and credential resolution, then retries node IO
through the same client. Preparing the missing bundle can therefore make
that binding usable without starting another receiver. A failed or uncertain
send is never automatically resent. Receiver `unavailable` means the receiver
could not initialize; `standby` means another instance holds its seat.

Automatic shared-service preparation keeps ordinary startup usable when that
configured record is unusable; the receiver retains the selected namespace and
reports its cause. Explicit `scode setup` and `setup --check` still return their
actual failures. A dangling node-record symlink is a configured but unusable
record, not permission to prepare a replacement service.

A constructed client is not proof that TLS authentication succeeds. The
client's credentials remain fixed after construction; rotation or replacing
an unusable constructed client is not covered by local binding retries.
Changing a running session from disk to node remains an explicit handoff.
Receiver ownership and a selected node endpoint in `/status` are not proof
that a remote peer is online. Cohost continues using its injected mailbox and
requires its host services.

An ordinary HTTP model can run while A2A is unavailable. A model explicitly
configured through a `nexus://` mount still needs the selected node's
authenticated filesystem; model traffic keeps that mount's authorization and
hooks.

### CLI packages

Install a package directory, or symlink its **whole package root**, under
`<global config directory>/cli-tools/` or
`<project config directory>/cli-tools/`. Each package must contain `tools/`:

```text
~/.nexus/sudocode/cli-tools/
  feishu-automation -> /path/to/feishu-automation
                       ├── README.md
                       └── tools/
                           └── send_message.py
```

For example, using the default global root:

```bash
mkdir -p ~/.nexus/sudocode/cli-tools
ln -s /absolute/path/to/feishu-automation ~/.nexus/sudocode/cli-tools/feishu-automation
```

At session creation, scode advertises the installed package names and canonical
`tools/` paths in stable name order, plus a fixed instruction to inspect relevant
entrypoints and help. Project installations override global ones with the same
name. Broken links, unreadable entries, names beginning with `.` or `_`, and
packages without a `tools/` directory are skipped. A plain `tools/` elsewhere in
the workspace or an `additionalDirectories` entry is not an installation.

Discovery neither executes package code nor adds model tool schemas. The model
uses its shell tool, retaining each package's launcher, filenames, help, and
working-directory conventions. The catalog is frozen in the session snapshot;
new installations appear in a new session or an explicit feature reload.

### Memory that can go stale

A memory file can say how long its facts hold. `expires_at` and `paths` are
optional.

```markdown
---
name: release-freeze
description: No merges to main before the release
type: project
expires_at: 2026-12-31
paths:
  - docs/release.md
---
```

After the `expires_at` day, new sessions leave out the memory and its line in
`MEMORY.md`. If a file in `paths` no longer exists in the workspace, the memory is
marked as stale, so the model checks it before use. Both checks run when a session
starts. An expired project memory no longer hides a global one with the same name.

### Memory scopes

Native sessions read `<project config directory>/memory/` and
`<global config directory>/memory/`. Put cross-project preferences in global
memory and project-specific facts in project memory. Both use the existing
`MEMORY.md` index and typed Markdown entries. Same-filename precedence is
project, legacy project, then global; every rendered entry includes its source
path so updates and deletions target the right file. All layers share one prompt
budget. Per-agent-type stores use `agent-memory/<type>/` under the same roots.

Existing `~/.scode/projects/<git-root-or-cwd-slug>/memory/` and `agent-memory/`
files remain compatibility sources without being moved or rewritten. New project
facts go in the project config directory. When forgetting a fact, remove its
shadowed copies too so they cannot reappear later.

`SUDOCODE_MEMORY_DIR` remains an explicit, isolated memory root; it does not merge
global or legacy memory. Backend-owned memory roots are isolated the same way.
Disabled memory neither reads nor creates memory directories. Automatic memory-write
permissions respect read-only mode and explicit deny/ask rules, including live
permission-mode switches. Changes to memory files become prompt context in a new
session; compact and resume keep the snapshot.

## Web search with Bocha

Set `web_search` in `~/.nexus/sudocode/sudocode.json`:

```json
{
  "web_search": {
    "provider": "bocha",
    "apiUrl": "https://api.bocha.cn/v1/web-search"
  }
}
```

Export `BOCHA_API_KEY` before starting `scode`, or set `web_search.apiKey`
in your private configuration. `.env` files are not loaded automatically.
`BOCHA_API_KEY` takes precedence over the config key. Bocha uses its own
credentials; it does not reuse the model proxy key.

The API URL above is the default when `provider` is `bocha`; it can be
omitted. `SUDOCODE_BOCHA_API_URL` overrides it, and
`SUDOCODE_WEB_SEARCH_PROVIDER=bocha` selects Bocha for a single process.
The existing `WebSearch` tool returns titles, URLs, and summaries, with
domain inclusion/exclusion, deduplication, and at most eight results.
Existing Tavily configurations continue to use `provider: "tavily"`.

```bash
scode --allowedTools WebSearch "Use WebSearch to find the Rust official website and cite the result URLs."
```

## Interactive REPL

```bash
scode
```

The REPL accepts prose and slash commands. Tab completion expands slash
command names, model aliases, permission modes, and recent session IDs.

The live status follows the foreground engine lifecycle. A four-cell amber
animation approximates the rotating Sudoprivacy logo in one row, using twelve
precomputed frames. Model work shows `Working...` or `Thinking...`.
The activity label uses the terminal foreground, with the theme's warning color
for retries or stalled output; model, elapsed time and
tokens use its muted color so they remain secondary to the activity.
Elapsed time and ETA refresh in whole seconds; tokens and the brand animation
remain live. Final turn statistics retain their precise duration.
Foreground tools use the same row and show available progress first. Quiet
tools show `Running Bash…` or `Running 2 tools…`. Long descriptions truncate
before the time/token details.
Manual and automatic context compaction use this same foreground row:
The row shows `Compacting context`, elapsed time, and the current stage
(waiting for the model, thinking when observed, generating the summary,
checking it, or saving the checkpoint). For example,
`Compacting context · Section 3/8 · ↓ ~1.2k tokens (12s)` means the model
has started the third recognized section of the summary. Sections vary in
length. The count estimates received output from UTF-8 bytes, not time
remaining. With no recognized outline the row shows `Summarizing` and
the estimate. A provider that buffers its answer can stay at waiting until
the response arrives. A new request shows its attempt number and resets the
section and output counts. Narrow screens drop details before the timer.
The final report includes the elapsed time through validation. When the
provider rejects the summary request, Sudo Code shows the provider error and
keeps the existing history. A failed preflight compaction also stops the
pending model request.
Queued messages remain visible above it. With no pending input the footer
shows `Esc/Ctrl+C cancel`; with pending input it shows `Esc flush` and
`Ctrl+C cancel` separately. Flushing requests delivery of pending input;
compaction finishes before that input can reach a model request. Once the
input is flushed the footer shows `Esc interrupt and send`: a second Esc
cancels the compaction and starts a turn with that input. Cancellation
keeps unapplied queued input available for explicit continuation.
While working or holding pending input, flush/cancel controls lead the other keys and workspace
position so a long branch name does not hide them on an 80-column terminal.
Questions and approvals stop the animation and use the existing input panel;
there is no additional waiting row. After the turn ends, the normal result and
footer return. Remaining background work uses the same status row as described
under [Background tasks](#background-tasks-in-the-repl).

### Agent navigation and attention

Press **Left** with an empty input to open **Subagents**. **Left/Right** cycles
between background terminals, subagents, peers and scheduled jobs in the existing
inline task browser. With text in the editor, Left still moves the cursor.
Navigation never submits input or cancels the current turn.

A key belongs to whatever had the last one, until you press no key for half a
second. So a question or an approval that opens while you type leaves the keys
to your message, and takes them once the input is empty and you paused. To
answer first, press **Shift+Left** or **Alt+Q**; your unfinished message returns
after the answer. Enter does nothing within half a second of the previous key if
that key was for something else, such as the question before this one. That does
not hold for a question that you go back to, nor for menus and panels that you
open yourself.

Once a question has the keys:

- Its options take the arrow keys, Enter and digits. A digit selects at once, so
  a message that starts with one would answer. You can paste such a message.
- Other text starts a message, except where the question takes text: a question
  that you answer in your own words, and a list with more than nine options,
  which uses it as a filter.
- **Esc** and **Ctrl+C** cancel the question and a running turn. While your
  message still has the keys, they stop only the turn, and Ctrl+C clears the
  message; a subagent's request stays open. If a sent message still waits for the
  turn, the first Esc delivers it instead.

If you deny the call of a subagent or a team member, or leave its approval with
**Esc** or **Ctrl+C**, the call does not run. A line such as
`Not approved · builder · command cargo publish` stays in the transcript, and the
agent is told that you did not approve the call and must not try it again. In the
separate panel of the experiment `nonblockingInteractions` there is no such line, and
**Esc** only closes the panel; the request stays open.

You are not asked about a call that a team or the role of an agent rules out, such
as a command of the coordinator. The agent is told why.

Subagent rows and the footer show **Waiting on you** from outstanding engine
requests. Details identify the requesting child and include a bounded preview;
the actual approval/question panel retains the complete request. Queued requests
wait behind the currently presented request. A background child can still ask
after its parent's turn ends, and answering or cancelling removes the request
from every view.

**Peers** is an on-demand directory snapshot. Open the tab or press **r** to
refresh it; Enter opens details. Discovery uses the same directory and zone
presence as `agent_list`, with one row per addressable peer. **Online** means
the zone has seen that peer online; it does not establish whether its model is
running or waiting for input. Discovery grants no authority to answer or
interrupt that peer.
The browser does not introduce a periodic discovery poll or a new rendering engine.

`/memory` opens the discovered instruction file in `$VISUAL`, then `$EDITOR`,
or `vi` when neither is set. With several instruction files, type to filter
the file picker, press Enter to edit, or Esc to cancel. With none, it creates
`AGENTS.md` in the current directory. Finish the current turn before editing.
Editor commands accept quoted arguments, for example `EDITOR='code --wait'`;
shell expansions are not evaluated. An existing executable path can be used
directly, including paths containing spaces.

External editors and the `$PAGER` used by long `/status` and `/diff` reports
temporarily receive terminal input and output. Closing them restores the
same REPL and its input state; an editor launch error or unsuccessful exit
also returns to the prompt. A blank `PAGER` disables paging. Scode keeps its
inline display; external programs control their own terminal presentation.

Assistant responses start with a bold text bullet (`•`, U+2022); continuation
lines use a two-column margin. The marker is a text character rather than an
emoji-capable record symbol, avoiding emoji font fallback for this prefix.

Unfinished ordinary paragraphs and top-level fenced code stream above the live status area by default.
Finalized text
moves into native scrollback in the same presentation as preview removal,
and a draft typed during the response stays available. Parallel tool output
keeps unfinished Markdown formatting intact. The preview keeps
at most 8 KiB of source and fits around the input; longer paragraphs freeze
their preview until finalization, which still retains the entire response.
Complete code lines retain syntax parser state across deltas; the unfinished
last line stays literal until its newline arrives. Finalization uses the same
highlighter as replay. Nested/indented fences, Mermaid diagrams, tables, lists, headings and emoji with ambiguous terminal widths use
the existing complete-block rendering path. On Windows, this also applies to
combining sequences whose widths legacy console hosts cannot reliably preserve;
the original Unicode text is retained without normalization. A clipped paragraph or an
unusually long result summary can still change its visible position.

Completed `mermaid` fences render as terminal diagrams through the same Markdown
path for streamed answers, replay and Markdown prompts. The renderer reuses
Codex's pinned native engine; no browser, JavaScript runtime or external process
is needed. Diagram borders use the existing theme and `NO_COLOR` remains supported.

Use compact flowcharts, sequence diagrams, flat state diagrams, class diagrams
or ER diagrams. Prefer `flowchart TD` on narrow terminals. See the upstream
[supported syntax and limits](../rust/vendor/codex-mermaid/README.md): this is a
bounded subset rather than full Mermaid support. Unfinished fences stay source;
unsupported syntax or diagrams that cannot fit show a reason and the original
source. Control characters in source fallback display as escapes. The persisted
Markdown stays unchanged, and replay renders against its current terminal width;
diagrams already committed to native scrollback do not reflow on resize.

The default system prompt advertises when a diagram helps and how to stay within
this subset. Explicit system-prompt replacement still replaces those defaults.

### Tool history

Each completed Read shows its path and, for partial reads, the returned range.
Grep and Glob show the pattern, explicit scope and filters, and the filenames
the tool returned. They cannot enumerate files the backend scanned without
returning. Consecutive successful reads and searches share a short summary.
Match totals appear only when all searches supplied counts. Each operation
appears immediately, even if another tool is still running.

Short results use `✓` for success, `✗` for failure and `•` for a background
launch. A wrapped title or output gets a continuous left border in the same
status color. Without color, the mark stays in the frame title. A background
launch identifies the task. Shell commands show their purpose when supplied,
a highlighted command preview and a few lines of output. If the command
would break across title rows, it starts on its own `$` row. Failures prioritize
diagnostics. Unified patches keep additional context. Approvals still show the
proposed operation before execution.

Press `Ctrl+O` in the composer or type `/inspect` to browse completed calls
in the current history, newest first. Type to filter the displayed page,
choose **Older calls** for the next page, or use `/inspect <text>` to search
across pages by action or input. Press Enter or → to view the saved arguments,
output and any recorded patch. Use ↑/↓, PgUp/PgDn or Home/End to scroll.
Esc or ← returns to the same selection and filter. Esc from the list restores
your draft. Details stay in the panel and leave terminal history unchanged.
During document review, `Ctrl+O` still shows the review document.

Inspection also works after `--resume`. It reads separately stored results
only on selection. If the attachment is unavailable the inspector labels the
remaining preview. A compacted-away call or data the tool never retained
cannot be recovered by the inspector.

Colors adapt to dark/light backgrounds and terminal
color depth. `ColorTheme` resolves semantic text roles into complete styles for
transcript, chrome and input surfaces. Brand accents and the activity logo use
Sudoprivacy amber (#F59E0B), with a darker shade on light backgrounds. Error and
success roles use the terminal's regular red and green slots, as Codex does;
the emulator owns their exact RGB values. Informational marks and successful
tool marks share the syntax theme's soft green. Thinking/Reasoning labels use
the terminal foreground; stalled activity uses the warning role. Syntax-backed
roles and terminal capabilities are resolved once and cached.
Tool names use the shared Codex blue accent. Live previews adapt to the
current width, and titles occupy one row with an ellipsis when they exceed the
available width. Completed records remain as printed in native scrollback.
Bash commands that cannot fit the title are preserved in the card body. How a
shell command ended, such as `exit 1`, or the background task it became, has its
own row below the title, so a long command does not hide it. Long list items
keep their continuation lines aligned with the item text, including in session
replay. Replayed message blocks have one blank separator.

In the live REPL UI, Bash and MCP progress takes priority in the existing
status row; input requests take priority over activity. It does not append partial
output or spinner summaries to terminal history. The completed tool card
retains its normal output preview. Progress
is laid out with the same column and grapheme rules as other terminal text;
external cursor/screen commands cannot take ownership of the live region.
Paths without a live UI retain bounded progress log lines. Buffered answer and
reasoning text closes at model content transitions and message/turn boundaries,
without filtering literal words from the model's response. Asynchronous tool
results, notices and interactive prompts do not terminate an unfinished Markdown
block; completed results remain visible while the provider is still streaming.
Captured diagnostics use the same line framing and preserve UTF-8 characters
split across reads.

For local input/resize diagnosis, set `SCODE_TRACE_INPUT` to a writable file
path before starting the REPL. It appends JSON lines when the UI observes
keys and bracketed paste: the PID, a per-process sequence, event category, callback frame
dimensions, reviewability and the existing frame guard's result. Function-key
numbers are recorded; typed characters, paste contents, modifiers and model
traffic are not. This is opt-in local output and does not change admission or
chrome. A size warning acknowledges a rendered frame, not delivery of input;
diagnostics can distinguish those two boundaries without adding timing delays.

Independent reads, searches, sub-agent calls, and recognized read-only Bash
commands can execute concurrently, with a default limit of ten. Each complete
tool input becomes eligible while the provider is still streaming. Pre/post
tool hooks run asynchronously; a pre-hook rewrite is classified again before
execution. Writes and unrecognized Bash commands fence later calls until they
finish. Recognized Bash forms include read-only `git branch`, `fd`, `diff`,
selected `gh` queries, literal globs, and file input redirects; unknown or
mutating flags remain serial.

`AskUserQuestion` accepts a nonempty `questions[]`, with `id` and `prompt` on
each question. An option needs a `label`; its `value`, which the answer returns,
defaults to the label. Answers outside the suggested options are allowed by default;
`allowCustomInput: false` requests a closed choice. Questions without options
and text questions always accept typed answers. The terminal shows a `[+]` row
for short lists. Searchable lists use Enter to select a match, or submit the
filter text when no option matches and custom input is allowed.

The experimental `nonblockingInteractions` setting lets questions, plan reviews,
and model tool permissions return pending requests while the agent continues
independent work. It is off by default and still undergoing acceptance.
A highlighted preview above the input shows the next pending request even
while the agent is working. It shows the plan objective or heading, the first
question, or the tool name for a permission request. It uses up to three rows,
shrinks in small terminals, and disappears when nothing needs review.
Press **Shift+Left** or **Alt+Q** to open the full request before deciding.
Press either shortcut again to cycle through pending requests.
Finish an answer before switching requests or
press **Esc** to discard unfinished answers and return to the chat draft.
Use `/questions` to see request IDs and open the first request,
`/questions <id>` to review a specific one, or `/questions cancel <id>`
to cancel an obsolete request.
Review preserves the unsent draft and cursor. An explicit answer is
saved with the session and delivered through the normal input queue; ordinary
chat text does not answer a question. Pending requests survive `--resume`.
Pending plans allow read-only investigation and plan revision. Implementation
waits for approval of the exact saved document. Approval can preserve context
or clear exploration while retaining the approved plan and decision.
In the review, choose **2** to keep context or **1** to clear exploration.
Typing "approve" in chat leaves the plan pending.
Publishing a revised plan supersedes earlier pending reviews and undelivered
approvals. Their queued replies cannot execute or clear context. Dismissing
a review grants no write permission; read-only work and a new review remain
available.
`/questions` uses the same command registry as `/help` and Tab completion.
These controls remain available during a running turn.
Permission approval resumes the captured operation through the normal hooks
and policy checks; a denial never runs it. If an interruption leaves execution
uncertain, recovery reports that uncertainty without repeating the operation.
Delegated workers use the same inbox for questions and permissions. When a
worker needs human input, a synchronous spawn or blocking `pid_output` returns
control to the parent so it can continue independent work. The reply goes to
that live worker; the parent never executes the child's operation. Closing
the session or cancelling the worker retires its outstanding requests. After
a process loss, an orphaned worker request cannot authorize a new execution.

With interactions enabled, an ACP direct host call that needs permission
returns `pendingInteraction` and releases the host's session lane. Answer it
through `_sudocode/session/interactions`, then use the same method with
`action: "result"` and `interaction_id` to read its saved outcome. This path
retains the original call identity and does not invoke a model. A pending
receipt is not evidence that the operation executed.

Delegated and direct routes are implemented experimentally; their acceptance,
shared-context ownership, and the Mosswork consumer remain incomplete. Keep
the experiment disabled in production until those checks pass.

With the experiment disabled, `AskUserQuestion` can wait alongside independent reads. Questions and permission
requests share one input queue, so only one prompt owns the editor at a time;
other results continue to render while it waits. When one call asks several
questions, ← or Shift+Tab returns to the previous question with its answer
selected, so an answer can be changed before the last one is given. MCP tools
can overlap when they declare `readOnlyHint` and use stdio or Streamable HTTP;
other MCP transports and resource/prompt wrappers remain serial.

When several calls are pending, each gets one line. `●` means running and `○`
means queued, even with `NO_COLOR`. The status row shows counts such as
`2 running · 3 queued` unless a tool is reporting progress. A batch can run
one call at a time. For example, `Send`, a file-writing command, `Monitor`
startup and `TodoWrite` each wait for earlier calls to finish.
The ten-row preview reserves space for messages, then running tools, then
queued tools. Visible rows keep their arrival order. A count shows how many
calls were folded.

A single call keeps its open frame with a dashed `╎` tail when it fits.
The running marker or frame pulses amber and stays steady with 16 colors or
`NO_COLOR`. When a call finishes, its live row disappears and its result
appears immediately in [tool history](#tool-history), even while another
call is still running.
Captured stdout/stderr belongs to that Bash invocation; a concurrently spawned
sibling cannot keep its output pipes open after the command exits.
Cancellation or a broken provider stream stops unfinished calls and preserves
finished outputs. An interrupted provider response is not automatically replayed
once tools have started. Streamed calls are saved before dispatch; append-log
`assistant_update` records extend the current assistant message without rewriting
old history. Normal snapshots fold them into ordinary messages. Reading an
append log that still contains these records requires a version that supports
streamed tool execution; this includes native append streams retaining earlier
snapshots. Ordinary rewritten transcript snapshots remain compatible.

A second `message_start` in the same upstream response is a protocol error.
Sudo Code preserves received partial progress and stops without replaying the
request or combining usage from the two responses. HTTP failures before a
response starts remain eligible for the normal transport retry policy.

If a connection drops while the only output is unsigned thinking, Sudo Code
keeps the prompt unanswered and retries within the stream recovery limit.
The unchanged history lets a provider that saved the answer return it again.
Providers without replay support may run and bill the request again.
Once the stream has delivered answer text, signed or redacted thinking, or a
tool call, Sudo Code preserves that progress and any finished tool results
for continuation. Session totals include usage reported on failed attempts.

In a batch, each outgoing `Send` row shows its recipient followed by the
summary, or the first nonempty message line if there is no summary. This
preview fits one terminal row. In scrollback and on `--resume`, long send,
incoming message and agent directory titles wrap so addresses, verification
labels and counts stay visible.

Incoming peer messages appear in a separate `Message from <peer>` frame with
muted framing and a blue peer name. Sender-supplied `Summary:` text appears above
the complete body and is preferred in the one-line queued preview. Live display
and resumed history use the same presentation; older messages without a summary
continue to show their body. The summary travels with the existing envelope into
the saved turn and model context.

If a peer message or scheduled job starts a turn and that turn fails, the
message stays queued and unread. Press Esc to retry the queue, or send a
prompt to continue with it. The mailbox advances after success or explicit
cancellation. Exiting while the message is pending leaves it available to
the next receiver.

Outgoing `send` cards keep the summary concise and preview up to six source
lines of the body, with a character cap. Lines wrap to the terminal width; a
truncation notice points to the complete message preserved in the session.

Queued messages use muted labels and normal-intensity bodies, and Todo
items distinguish active and completed states. This uses the same palette as
the transcript; it does not introduce a new color theme. Completed Todo labels
retain their dim strikethrough. Todo summaries use one muted foreground for all
labels and punctuation, with every count in bold terminal foreground, including
zero. Ordinary task descriptions also retain the terminal foreground instead
of a slot-wide grey; active labels remain bold and completed labels retain dim
strikethrough. Amber is reserved for accent/activity, not neutral quantities.
Per-turn status uses syntax-derived accents for the model and usage, with
secondary labels and separators. The footer's workspace path and branch use
accents from that same syntax asset. Cache health indicators keep their semantic
colors. None of these accents adds a dim attribute. Emphasis and color are scoped
to individual spans so they do not leak into following labels or input.

Ordinary footer tips use the theme's readable muted foreground, actionable
recommendations use its subdued notice role, and urgent tips use its warning role,
without an additional dim attribute; separators use the border role. The input draft
retains the terminal foreground. A slot's initial color is decoded as text
state, not applied again as a fallback to every span: ANSI foreground/full
resets restore the terminal default instead of silently inheriting a parent
color. The same structured spans feed the live UI and transcript adapters.
No-color chrome does not force a palette color. Secondary text blends the
reported terminal foreground and background and maintains readable contrast.
On explicit selection surfaces, role colors are checked against the selected
background. ANSI status colors remain terminal-owned.

Markdown, code, links, tables and chrome share structured text runs. Live prose
and question documents consume those runs directly; native scrollback serializes
ANSI only at the terminal boundary. External program output still has one ANSI
decoder. There is no second Markdown implementation for the live canvas, and
these presentation changes do not alter stored messages or model input.

Code colors follow Codex's default Catppuccin Mocha (dark) and Latte (light)
themes, including inline code, Bash command previews, language grammars, and
added/removed diff fills. Bash commands are highlighted in both running and
completed cards; stdout/stderr retain the producing program’s own colors.
Recognized plain unified diffs reuse the Edit palette; ordinary logs stay plain.
Write and Edit share numbered, syntax-highlighted source previews. New files
show added lines; replacements show removed/added lines with nearby context.
Running Write previews show the submitted content; completed cards use the
tool's returned content. Preview lines and characters are bounded before
highlighting, with explicit omission notices. The complete source is preserved
in the session and file. Markdown files keep literal Markdown source in these
tool cards rather than becoming rendered documents.
When a large tool result is offloaded, the card labels its retained request
content as an input preview instead of claiming an empty file or guessing
whether the operation created or replaced it. Replay uses the recorded request;
the complete tool result remains available through the session's output record.
On Unix, the default REPL queries the terminal palette once at startup, with
a shared 250 ms deadline and preservation of queued keys and pastes. Windows
does not send OSC 10/11 color queries: some console hosts deliver replies as
input, so startup uses `COLORFGBG` instead (dark if absent or invalid). This
also avoids treating ConPTY's backing-console colors as the visible theme.
Unsupported Unix queries use the same fallback. `NO_COLOR` skips the query and
colors; noninteractive commands do not query the terminal. Running tool previews cache syntax highlighting; repainting
or editing input does not reparse their code. Output stays in native terminal
scrollback, with no alternate screen. Terminal theme changes take effect on
the next launch.

Markdown uses Codex's typographic hierarchy: headings and emphasis keep the
terminal foreground, inline code and file links use the syntax theme's green,
and web links are blue and underlined. Inline code omits literal backticks;
fenced code has no extra frame or background. An indented code block keeps its
indentation of four spaces, and its long lines wrap between words. Amber remains
the UI brand accent.
Tables follow Codex's column allocation: paths and long tokens surrender width
before prose and compact values. Cells wrap with their styles and links;
tables that cannot remain readable become labeled key/value records. Layout
uses the available width when rendering, including replay and plan review.
Already printed native scrollback keeps the terminal's own resize/reflow behavior.

Markdown web links use terminal-native OSC 8 hyperlinks. Supported terminals
show the label (for example `[PR #891](https://github.com/sudoprivacy/sudocode/pull/891)`);
unknown terminals and multiplexers also retain the destination. Pipes and dumb
terminals keep readable text. `NO_COLOR` removes color and text styling while
preserving supported links. Only bounded HTTP(S) destinations become hyperlinks;
file references keep their existing path display. The terminal owns click gestures,
selection and copying: ordinary selection copies visible text, not the hidden URL.

Links share the structured text and layout implementation across scrollback,
resumed history and interactive Markdown prompts. They do not add model tools,
network lookups, system-prompt instructions or mouse capture.

Plan approval and model question descriptions use the same Markdown renderer
as assistant answers and transcript replay. Both choice widgets and the legacy
REPL preserve headings, lists, code, tables, and links. Plain configuration and
permission descriptions keep their literal text. The full description is
written once to native terminal history when review opens. Use the terminal's
normal scrollback to read it; the input slot contains the current choices and
feedback. Moving between fields, typing and status updates do not reprint the
document or move its content into a clipped live panel.
During review, `Ctrl+O` opens the same frozen description through `$PAGER`,
including content beyond the terminal's scrollback limit. Closing the pager
restores the pending choice and feedback without answering the question.

Live slots share one row budget. InputSlot has priority. When a long draft or
small window leaves insufficient space, PendingSlot, StatusSlot, TodoSlot and
FooterSlot fold into explicit summaries. AttentionSlot uses at most one row
for pending reviews and releases it when the last request is answered.
Growing the window restores their full contents. Long drafts scroll within the
same editor, preserving the complete text and cursor.

In the interactive REPL, the TodoSlot owns the current todo list. Successful
`TodoWrite` calls leave only `✓ Todos updated` in scrollback, with
`✓ Todos cleared` for an empty list or `✓ All todos complete` when every item
is finished. Resuming a session uses the same compact receipts. Hook feedback
remains visible, and failures or unrecognized results retain their detailed
tool cards. The saved session and model still receive the complete result.
Terminal rendering without a live todo panel retains the full checklist card;
structured output retains the complete tool result.
The list of a sub-agent, such as a member of a `/teamwork` or `/swarm` run, stays in
the session of that agent. It is not written to `.sudocode-todos.json` in the project
and never shows as the list of your session.

The choice controls stay visible while the document is read in native history
or the pager. If the terminal is too small to show those controls
safely, an enlargement warning replaces the panel; confirmation and hidden
edits are disabled. Ctrl+C can still cancel; Esc follows the pending-message
controls described above. Resizing does not answer a question, alter the saved
plan, or clear conversation history.

For well-specified work, the agent can choose implementation details and
use `TodoWrite` to show progress, even across many files. Ask to review the
plan first if you want to approve the approach. The agent can also request
review when an important trade-off needs your judgment. Once it submits a
plan, implementation waits for your approval. Tool permissions still apply.
On resume, built-in tool guidance follows the installed version. Your custom
system prompt, appended instructions and saved project context stay intact.

`write_plan` saves the resolved task definition and implementation as
Markdown before review. New task definitions use `how_to_verify`. Older
`acceptance` inputs retain their historical heading on replay. The
saved document is the source for both the preview and the approved tool result.
Both REPLs show it in a distinct `Plan · awaiting review` frame with the saved
file path. Reasoning stays above the review, and the choices stay below it.
Completed `WritePlan` cards show the review decision and file path rather than
abbreviated plan arguments. Revision feedback and cancellation are normal
review outcomes; failures to save or validate a plan remain errors.
On resume, the document composer uses the recorded implementation and the
reviewed task snapshot, falling back to the original fields for older sessions. A later edit to the current plan file does
not rewrite an earlier proposal in conversation history.
If it changes while review is pending, it must be presented again for approval.
“Clear context & execute” discards exploration messages after the current tool
exchange completes, then continues execution in the same turn without another
user prompt. “Keep context & execute” continues with the existing history.
Clearing preserves the session identity, todos, model, and frozen system/tool
prefix; the previous history is archived through the normal compaction path.
Comments and rejection retain the draft. A noninteractive caller saves a draft
without manufacturing user approval.

Resizing the terminal reflows the live UI in place: status, Todo, and queued
message panels remain transient rather than leaving duplicate frames in the
conversation. The current input draft is retained. For UI that fits within
the viewport, resize clears only the live UI from its retained start position,
without clearing the preceding conversation or purging terminal scrollback.

While a turn is running, Enter steers the current task and Tab queues a message
for the next turn. Pending messages stay visible in the staging area until
consumed, with `queued` and `steering` labels indicating their delivery state.
Each queued preview uses a muted label and normal-intensity message text;
narrow windows shorten the label and clip the preview, not the queued text.
Press ↑ on an empty input to bring all queued human messages back for editing,
joined in their original submit order. Their staging entries disappear;
peer/A2A messages remain queued. The cursor starts at the end of the recalled
text, and further arrow presses use normal cursor navigation. Enter steers with
the edited text; Tab queues it again. On an empty input with no queued human message,
↑ recalls prompt history.

Slash commands typed while a turn runs never reach the model:

- `/help` and `/tasks` run at once.
- `/model` and `/effort` (with or without an argument) choose the setting now.
  `/model` without an argument asks for the model and then its effort, as it
  does between turns. The running turn keeps its model and effort; the choices
  apply when it ends, before any queued message is sent.
- Every other command waits in the staging area as `queued: /compact` and runs
  as a command when the turn ends, in order with queued messages. Esc steers
  queued messages into the turn but leaves queued commands for its end; ↑
  brings a queued command back for editing like a queued message.
- An unknown command is reported at once.

A line starting with `!` runs the rest as a shell command instead of
sending it to the model:

```text
❯ ! git status --short
  ⎿  M docs/usage.md
```

The output is printed and recorded in the transcript (as
`<bash-input>` / `<bash-stdout>` / `<bash-stderr>` user messages, the
same shape Claude Code uses), so the next prompt you send can refer to
it. No model turn runs. The command executes outside the tool sandbox
with the default tool timeout; a bare `!` is sent to the model as text.
ACP clients get the same behaviour: a `session/prompt` whose text starts
with `!` runs in the session's workspace and streams the output back as
agent text.

Foreground PowerShell tools drain stdout and stderr while the command runs,
so large context or query replies do not block on full operating-system pipes.
Their existing timeout and process-tree cancellation still apply.

For the canonical, live command list:

```bash
scode --help
```

### Shaded prompts

The live editor and every submitted prompt sit on a faint shade drawn from the
terminal's own background, so your turns stand apart from the conversation.
The shade replaces the separator lines above and below the editor. It uses the
same inline editor, output writer and native terminal history as everything
else: new output advances the editor with the conversation, and the mouse
wheel, scrollbar and selection work on that one history.

Where the terminal can't draw a shade (`NO_COLOR`, or a palette too small for
one), the editor keeps its separator lines and the terminal's own colors.
Resumed sessions show their prompts with the same shade.

This is always on; a leftover `experimental.promptViewport` setting, which
enabled it while it was experimental, is accepted and ignored.

## Bash tool results

Model-invoked `bash` returns compact JSON: `stdout` and the actual
`exit_code` for a completed process, with nonempty `stderr` when present.
Failures retain `returnCodeInterpretation`; interrupted runs include
`interrupted: true`. Background launches retain `backgroundTaskId` and
`rawOutputPath`, but do not claim a completed exit code. Signal termination
also has no numeric exit code and is described in `returnCodeInterpretation`.

Windows console-control exits are treated as interruptions even if the child
exits before the parent's cancellation notification arrives. Partial output is
preserved; an interrupted tool does not become a successful result.

Empty optional fields and routine sandbox capability flags are omitted. The
public Rust result type accepts omitted stderr and interruption fields as an
empty string and `false`, respectively. On failure, an available sandbox
fallback reason is included as `sandboxWarning`.
The full execution struct remains available internally; the compact text is
persisted before it reaches the provider, so resume sends identical results.
Large results still use the existing persisted-output marker and
`read_tool_output` pagination.

## Contextual footer tips

The row below the input combines permission mode, background task counts and
one contextual tip. General startup guidance also lives here. The highest
priority applicable tip wins: immediate local interaction feedback, then model
tips ordered `urgent` > `important` > `normal`, with local cache advice at
`important` priority. At equal priority an explicit model tip takes precedence
over cache advice. While a turn runs, only urgent tips are shown.

Below the tips, the slot shows the workspace and the keys for the current turn
and queue state. Idle without a queue shows `sudocode ⎇ main · /help`.
With pending input it shows `Esc flush · Enter send · ↑ edit queued` before
the workspace position. During work, controls also lead the
workspace: `Esc/Ctrl+C cancel · Enter steer · Tab queue`, or `Esc flush ·
Ctrl+C cancel · Enter steer · Tab queue` when input is pending, or `Esc
interrupt and send · Ctrl+C cancel · Enter steer · Tab queue` when only a sent
message is waiting for the turn. Typing never changes it,
so keystrokes never redraw the footer; it changes when a turn starts or ends,
as the rest of the screen does. The repository is named by its shared git
directory, so every worktree of one repository shows the same name; a detached
HEAD names the branch tip it sits on, `sudocode ⎇ origin/main@4d3c4ad4`, or
just the commit. The position is state rather than advice, so every tip takes
the slot from it; it is read at startup and refreshed when each turn ends, and
the per-turn status line no longer repeats it.

The model has an always-loaded, read-only `set_tip` tool:

```json
{"priority":"important","message":"Check the migration before deploying."}
```

Both fields are required. Use `urgent` for immediate user action, `important`
for actionable advice, and `normal` for optional guidance. Each priority has
one replaceable model tip; an empty message clears that priority. Messages
must be one plain-text line, at most 160 Unicode characters, without control
characters. Invalid calls return ordinary tool errors. Tips request neither
approval nor user answers and do not change configuration. Model tips clear
when the next turn starts or the context changes. Saved tool traces are not
replayed as active footer advice.

Tips travel through the existing tool-result stream. The interactive REPL
shows successful tips in the footer; the saved tool trace, headless output
and ACP tool results retain their structured data. Question and permission
instructions stay with their controls. The footer remains one row on resize;
it compresses background counts or yields their space for important tips,
and truncates text on Unicode display-column boundaries. Theme colors apply
to individual spans and no-color terminals retain their default foreground.

The footer also carries prompt-cache TTL advice. An unpinned session follows
it automatically, and the tip says what it is about to do or has just done. A
session pinned by `cache_ttl_1h` gets a recommendation when the other TTL is
cheaper. ↓ from an empty prompt reaches the footer (→ past the background-task
label, if there is one) and Enter opens the TTL panel. A new session starts
from the TTL your sessions last learned from evidence, or 5m before any has;
`/cache ttl` shows which. The advice reads the same frozen decision as
`scode cache stats` and uses no extra model call.

## Run statistics

`scode run stats` summarizes how tool calls, goals and collaboration runs ended
on this computer. Add `--json` for a script, or `--limit 500` for the latest 500
events. The report covers:

- Failed tool calls by kind: `invalid_input`, `policy_denied`,
  `execution_failure` and `environment`. A missing command, a timeout, a killed
  process or an unreachable MCP server is an `environment` failure. A program
  that crashes is an `execution_failure`.
- Goals by latest outcome, with the completion rate and how many were completed
  with a passing check. A resumed goal counts once.
- Collaboration runs, with the share verified without rework and the share that an
  environment stopped.

The events are in `cache/run-stats/events.jsonl` under the global config
directory. They hold tool names, session IDs, outcomes and counts, without
commands, paths, file contents or reasons. One older file is kept, and each is
limited to about 512 KiB. Nothing is sent anywhere.

Only `scode run stats` (and bare `scode run` / `scode run --help`) is reserved
as a subcommand, so `scode run the tests` and `scode -p run stats` work
unquoted. Quote a one-line non-`-p` prompt only if it literally starts with
`run stats`: `scode "run stats"`.

## Interview mode (experimental)

Enable `experimental.grillMe` in settings or start the REPL with
`SUDOCODE_EXPERIMENT_GRILL_ME=1 scode`. The experiment defaults to off.

```text
/grill-me Design file sync for two devices
/grill-me Clarify offline edits, then write a plan for review
/grill-me Decide how to handle conflicts, then implement the agreed behavior
```

With an existing task in the conversation, enter `/grill-me` to discuss it.
The agent can read and search the workspace. It asks one decision at a time,
with at least two options and one recommendation with a reason. Choose an
option, select several when offered, or type your own answer. Press **Left**
to skip a decision or **Esc** to cancel the interview. Questions wait for
your answer even with `nonblockingInteractions` enabled.

Each question times out 300 seconds after it appears; time spent waiting behind
another prompt does not count. Set `SUDOCODE_GRILL_ME_TIMEOUT_SECONDS` to a value
from 1 through 86400 to change the limit. Earlier answers stay in the
conversation. The interview stops after three malformed requests without an
answered or skipped question between them. These are malformed questions, a
question together with other calls, and refused handoffs. The agent is told what is
wrong and sees a valid example. The error names the field if its value is missing or
not allowed, but not if it has the wrong type. An option without a `value` gets its
label as the value. Calls to tools that the interview does not offer are refused
and counted apart: three responses with such a call, also with reads between
them, stop the interview too. Refusing a permission
prompt also stops it. A permission rule only blocks the matching call.

The agent summarizes the decisions, constraints, open issues and acceptance
criteria. Ask for a plan in the original command to use the usual plan review,
or explicitly request implementation to continue under the session permissions.
The summary offers the requested next step and defaults to stopping. Select the
next step to confirm. Resolve skipped questions before proceeding. Interview
plan reviews use the same timeout and require a single action response. While
`/teamwork` or `/swarm` runs, confirmed work goes through that team and the
interview offers no plan review. An active goal continues after the interview
ends; use `/goal pause` first to hold it.

ACP clients answer through the [question request](acp.md#question-descriptions-and-plan-approval).
One-shot and print modes require an interactive REPL or an ACP client for this
command.

## Teamwork and Swarm in the REPL (experimental)

Both commands are off by default. Enable either or both in `settings.json`.

```json
{"experimental": {"teamwork": true, "swarm": true}}
```

For a single launch, use `SUDOCODE_EXPERIMENT_TEAMWORK=1 scode` or
`SUDOCODE_EXPERIMENT_SWARM=1 scode`. Leave the process-wide `coordinatorMode`
off. Each session can have one active collaboration run, including an
assignment awaiting approval.

### Teamwork

Enter `/teamwork Fix the inventory count after an order is cancelled`. The agent
first clarifies the task with you. It reads the repository and asks only questions
whose answers change the scope or the acceptance, one at a time. If the task is
already clear, it asks nothing. Press **Left** to skip a question, or type
`skip the rest` as your answer to skip this question and all later ones. The phrase
is the same in every language. The agent then submits the draft and can ask nothing
more. Skipped questions are listed in the draft as left to the team.

The interview ends with a draft of the task and its `Required checks`. It is saved
as the next version of the assignment and also holds your original request. The
draft starts nothing. Review it and enter the displayed command, for example
`/teamwork approve 2`, to dispatch it. The last `Required checks` line, directly
above the choices, is the one that the run enforces. The task is shown exactly as it
is, without rendering Markdown. In the REPL, every row of it is indented by four spaces,
and the choices are not. A long line of checks also continues indented.
The title and the checks are shown exactly as well. Characters that would hide or reorder
text are removed from the draft. In what you or a peer wrote, the view shows them as codes
such as `\u{202e}`, but the members receive the characters themselves. Only Unicode tag
characters outside a flag emoji are removed there too, so they reach no member.
During the interview the agent can only read and search files, ask you and submit the
draft.

To correct the draft in words, enter `/teamwork revise Use CSV instead`. This runs
an interview turn with the same limits, which applies your correction and saves a
new draft as the next version. The draft keeps your original request and all your
corrections. If the correction is cancelled or fails, the earlier draft still waits
for approval. The command works only for a local assignment that awaits approval.
To start a task that begins with this word, use `/teamwork -- revise …`.

An image that you name with `@path` in a `/teamwork` or `/swarm` command is attached
to the turn that the command starts. If the file cannot be read, its path stays text and
one line names it and the reason. Paths in a draft or in a peer's task stay text. If your
request was not interviewed, the REPL attaches the images that the approved task names when
you approve it. Elsewhere such an approval attaches none. Images of an earlier prompt are
lost if no interview ran, both the image blocks of an [ACP client](acp.md) and the images of
a headless run that starts and approves the task in two calls. Name the files again in a
later prompt, or start with `[skip-interview]`.

Press **Esc** to end the interview. If it is cancelled, times out, fails, cannot
begin or ends without a draft, your original request still waits for approval, also
after a restart. A draft that arrives after you stopped or changed the assignment is
refused. The interview needs only `experimental.teamwork`. Its questions follow the
time limit and the limits on malformed requests and refused tools of the
[interview mode](#interview-mode-experimental). A task for a peer (`--peer`) is not
interviewed. If the client cannot ask questions, or `--allowedTools` leaves out
`AskUserQuestion`, you review your request as you typed it. `/teamwork revise` then
changes nothing and names the alternatives.

To edit an idle local assignment, enter a patch such as
``/teamwork spec {"how_to_verify":"`cargo test --locked`"}``. Review the revised
spec and approve the displayed version, for example `/teamwork approve 2`.
Earlier approvals and verification results no longer apply, and members that
have not started are removed. Until you approve an assignment or accept an
offer, other prompts run as ordinary turns. While a local assignment awaits your
approval, these turns remind the agent not to start on it. A leading `[skip-interview]` skips
the interview and the review, and starts at once. If the brackets also contain names that Teamwork does not
know, it ignores them and tells you which. Brackets without a known name, such as
`[WIP]`, stay part of the task. Tool permissions still apply. The coordinator delegates
implementation and requests independent review and verification before
finishing.

A Teamwork run finishes only once one reviewer approved all deliverables together. A
reviewer without a file list does that, and compares the work with every acceptance
condition. One whose list contains every deliverable counts as well. Files that a peer
delivered are deliverables too. The coordinator can also add reviewers of single files
to find problems early, and their findings block `finish`, but several of them do not
replace the review of the whole. When a deliverable changes, `finish` needs a new one.

Commands in backticks in `how_to_verify` are required checks. A verifier must run
each one exactly as written, and the run cannot finish until they pass. As for
[goals](#what-completes-a-goal), a verifier's Bash command does not count if its
exit code can hide a failure, and its result says which command gave no evidence.
The verifier learns that at once. The result of such a command, for example
`pytest | tail` or `pytest; echo $?`, has a `check_note` that says why and how to run the
check by itself. If that passes later in the same check, the first command counts for
nothing. The two are the same check only if they run the same commands in the same order.
If the check is several runs of a test tool that only `&&` joins, as in
`pytest tests/unit && cargo test`, it also counts for nothing once each of them passed by
itself later in the same check, in any order. With any other command in it, as in
`cd app && pytest`, `python3 app.py && pytest` or `npm run build && npm test`, only the
whole check settles it, because that command can prepare what the next one needs.
Commands that only show text, such as `echo`, `cat`, `tail` or `ls` without a file, do
not matter for that. A file that a command writes does, so `pytest > log` and `pytest`
differ.
If the command has to fail, `command; test $? -eq 2` with its exact exit code settles it
as well. Tests cannot be expected to fail. A program from a virtual environment runs by
itself with its path, as in `.venv/bin/python -m pytest`, not after `source`.
A server can run in the background while another command checks it. Write other
conditions in plain words, for example `The title is centred`. The reviewer judges
them. The assignment and `/teamwork status` list the `Required checks`, or `none`. A
passing verifier's evidence in the status is the commands that passed. This proves that
they passed, not that they test the right thing.

A check gives evidence if every required command passed by itself. Without required
checks, tests have to pass by themselves. scode knows `ctest`, `jest`, `mocha`,
`phpunit`, `pytest`, `rspec`, `tox`, `unittest`, `vitest`, and `test` of the usual build
tools, such as `cargo test`, `go test`, `make test`, `npm run test:unit` or
`npx playwright test`. A command that only lists or builds tests, such as `make -n test`
or `pytest --fixtures`, does not count. scode does not see how many tests ran, or who wrote
them: one that the verifier wrote itself outside the project counts too, so name the
commands that matter as required checks, also a script of your own. A check without any of
these gives evidence only if all its commands passed by themselves, none had to fail and
none was refused.

Verifiers also write small probes, and these can be wrong themselves. Beside the evidence,
the coordinator's result and the status list these other commands, up to 8 of each kind:

- `Failed, but the verifier accepts the work`: decide whether the failure matters.
- `Can hide a failure, so not counted`: for example `git log | head`.
- `Expected to fail`: commands in a form that passes only then, which is
  `command; test $? -eq 2` with its exact exit code, or `! command`. Only text can follow,
  for example `&& echo ok`. Before a pipe, only `echo` and the like can come, as in
  `printf 'a' | command; test $? -eq 2`. The verifier alone decides what has to fail.
- `Refused, so not run`: commands that you or a rule refused, and who did.

There is still no evidence if the verifier's reply has `VERIFICATION_FAILED` anywhere in
it or begins with `fail`, `failed` or `verification failed` in any case. The same holds if
a required check in any form fails, or if another command that may run tests fails or
hides its exit code. scode decides that by the words of a command:

- `test` or the name of a test tool in any word, or `spec` as a part of one, means that it
  may run tests, for example in `python3 tests/run_all.py`, but also in `contest`. So do
  `t`, `check` and `verify` behind a build tool, as in `npm t` or `make check`. The path of
  the workspace itself does not matter.
- Tests that run under another name, such as `./run_all.sh`, are only listed when they fail.
  Name them as required checks.
- Commands that only look at files, such as `ls`, `grep`, `jq` or `git log`, run no tests.
  Neither does Python code in the command itself if `test` is only in its strings and it
  starts no programs. scode does not read other code, so `node -e` with `test` in it counts
  as a test.
- A test tool that is not installed tests nothing. If the shell does not find `pytest` or
  Python has `No module named pytest`, that is only listed, unless it is a required check.
  A test run such as `npm test` that misses a program stops the check until its
  environment is repaired. Only listed, too, are
  questions about a tool, such as `pytest --version` or `pip show pytest`.

The `check_note` in the result of a command tells the verifier what a failure means.

Every member receives the approved task beside the coordinator's brief, and
follows the task where the two conflict. Reviewers and verifiers also get the
list of files to check. A reviewer can read files but not run commands, so it also
gets the uncommitted diff of those files, the names of those without one, such as
new files, and the names of other changed files. It also gets the names of new files
that Git does not track, because such a file can change how the checks run. This list
leaves out only the files that this reviewer checks, not those that other members
declared. Both lists give the number of files and name the first 20. Files that Git
ignores and those that Sudo Code itself writes, such as sessions and plans, are not
listed. The home and temporary directory of the sandboxed shell, `.sandbox-home` and
`.sandbox-tmp`, can influence the checks but are not listed in full: only files
directly in the home are, such as `.sandbox-home/.profile`. If Git cannot list the
changes, the reviewer is told so. Swarm members get the original request the same way.

The file tools of a member write only inside the workspace. They refuse three places
in it, and the member is told why:

- The saved sessions in `.scode/sessions`. They hold the state and the evidence of the
  run, which no member may change by itself. A session that you opened by its path is
  protected where it is.
- The agent store, by default `.sudocode-agents`. A member that continues loads its
  history from there.
- Git's own data, which is everything named `.git`, at any depth. Its settings can name
  programs that the next Git command starts. Files such as `.gitignore` stay writable.

Outside Windows, a path of a member must use `/` between folders. One with `\` is
refused, because it would be a second name for the same file.

This does not limit shell commands. They follow the permission mode of the session and
your [permission rules](#permission-rules).

The coordinator can add members before their turn comes. A member stays `queued`
until the members in its `depends_on` list finish and no active member owns the
same files. A finished worker that got new work since has to finish that first. A
check that reports problems has also finished. Reviews and checks also wait for
active work to end. Then several reviewers and one verifier can run at the same
time. A second verifier waits, and no worker starts while a check runs. Work cannot
go back to its worker during that time either. If it has to change anyway, the result
of a running check is worth nothing: the refusal names the running checks, and the
coordinator can stop one with `kill`, return the work, and add that check again under
its name once the work is corrected. Any retired check can be added again under its
name, and then runs as a new attempt. scode stops no check by itself. Once the
result of a member is saved, every member that can run now starts, also while the
coordinator does something else. If the coordinator calls `finish` before all members
are settled, the reply names each of them with what holds it up, such as `verify (verifier) is
still working`, and what to do next. A member gets the lower of two permission modes: that
of the finished member and the session's current mode. A member that another one
started, directly or through a chain of members, also uses the model and effort of
the coordinator turn that began the chain. If the result cannot be saved, the
member has failed and starts nobody. A coordinator turn starts ready members too,
with the session's current permissions and model.

An ACP client that records sub-agent completions and starts every turn itself starts
members only in a coordinator turn. If it uses the input queue of scode instead,
members also start between two turns, unless the last coordinator turn failed or none
has completed yet. A session that is paused or closing starts nobody, and neither does
a finished member if one of the two modes is `prompt` and the other is not. The
members then stay `queued` until a later coordinator turn.

A member whose agent cannot start goes back to its place, and `/teamwork status`
shows the reason. The next start is tried when something else happens, not in a
loop. After three failed starts in a row, the member waits until the coordinator
returns it. A start that the session refuses, for example because it was paused,
does not count. A finished Teamwork worker keeps its session and can get new work.
`/teamwork status` still shows it as `delivered`.

If a required member fails or is retired, its
dependents become `blocked`, and `/teamwork status` names the cause. They wait
again when that member is returned or its check is retried. A worker added with
`required: false` can fail without blocking its dependents.

A worker that fails after it started keeps its files, because they may be
incomplete. This includes workers with `required: false`. Workers with the same
files and all checks wait until the coordinator returns or retires the failed
worker. Workers with other files start as usual. `/teamwork status` shows which
worker holds its files.

A member uses the model of the coordinator turn that starts it. If the result or a call
of another member starts it, that is the turn that began this chain, so a later change of
the session's model applies only once a coordinator turn starts the member. The status
lists the model of every member, or `inherited` for one that only gets its model with its
next start.

To choose another model for a member, say so, for example `let a reviewer with claude-opus
check this`. You can also ask for another model for a worker that has not started yet,
waits after its result, failed or is paused because its model has no quota left. It applies
from its next start or return, and the worker keeps its session.

A model that you chose stays until you choose again, also after a restart, a return, a
new call or a repeated check. `providerFallbacks` never replaces it. If scode cannot use
the model, or an earlier member of the run found its quota used up, the coordinator is
told why, and no member is added or changed. The model counts as used up until it
answers a member again, or until you confirm with `/teamwork resume` or `/swarm resume`
that there is quota.

If a provider reports that the quota of a model is used up, scode does not ask
that model again. The member becomes `paused`. The status names the model and the
used and remaining quota, or `unknown` for an amount that the provider did not
report. For Codex responses, scode tracks quota usage from response headers on
successful turns; once remaining quota drops to 10% or less (used >= 90%),
member start prompts and status display a quota warning. A paused worker keeps its
files and its unread calls. A pause is not a failure and does not count as rework,
but the run cannot finish while a member is paused, whether or not the member is
required. When quota is available again, or after you switch the session to another
model, send `/teamwork resume` or `/swarm resume`. That confirms it to the
coordinator, which then returns the worker or adds the same check again. A switch of
the session does not change a model that you chose for a member. To go on with
another one, name it for this member or use `return(model=...)` on a paused or
failed worker: it switches the worker's model cleanly while preserving its saved
checkpoint and session, or adds the check again with it. The coordinator can also
retire the member. Nothing else starts a member that is paused for its quota.
Members that depend on a paused one, directly or through other queued members, say
in the status that they wait for it. Ordinary rate limiting only delays a member.

#### Worker fork and succession

- **Fork (`add(from=...)`)**: starts a new worker from an existing worker's saved
  checkpoint (`from`). Only worker-to-worker forks are allowed, and the source worker
  must have a saved checkpoint and no restricted-channel knowledge unreadable by the
  new worker. The fork gets a new agent ID, starts its board cursor at the current
  head (`board_head`), preserves its own `brief`, and carries over zero open
  requests.
- **Succession (`add(succeeds=...)`)**: atomically replaces an inactive (`!working`)
  top-level member of the same role (`worker`, `reviewer`, or `verifier`). It
  transfers the predecessor's `files`, recorded writes (`written` and `held`),
  open `handoff` requests (as requester or recipient), and downstream `depends_on`
  edges, checks that no `depends_on` cycle or restricted-channel leak is introduced,
  and retires the predecessor. A local helper (`parent != None`) cannot be target of
  `succeeds`.

#### Local helpers

In both `/teamwork` and `/swarm`, a top-level `worker` can invoke the `helper` tool
(`add`, `status`, `kill`) to delegate a subset of its own `files` to up to 4 active
depth-1 local helpers (helpers count toward the run's 32 active members and cannot
spawn further helpers).

- While a helper is working or holds unconfirmed writes, it owns exclusive write
  access to its delegated paths; write access returns to the parent worker once the
  helper finishes or is killed.
- `helper(action="add")` automatically opens a `parent -> helper` `handoff` request,
  inherits only shareable channels (no restricted channel unseen by the parent or
  helper), and clamps the helper's permission mode to the parent's ceiling (including
  `ReadOnly`) across adds and subsequent wakes.
- Killing or retiring the parent freezes `helper(action="add")`, tags surviving
  helpers as `(orphaned)` in status, and transfers responsibility for `parent -> helper`
  open requests to the coordinator.

#### File attachments

`swarm_post_message(..., files=[...])` and `handoff` (`request`, `reply`, `reject`)
accept optional workspace-relative non-symlink `files` (up to 64 files per call, not
withheld in `.scode/sessions` or `.sudocode-agents`, within a 64 MiB digest and page
budget; invalid paths refuse before saving). On read and across restarts, each
attached path reports its verified digest status (`unchanged`, `changed`, `missing`,
or `unreadable`) while the post or reply text stays readable.

In an editor or another ACP client you can take control of the tools, for example
to change files yourself. This stops every running member and pauses it. The status
says that you took control. Nobody starts until you return the tools. Then the
members continue by themselves, so do not return or add them again. A worker
continues from its last saved session, learns which of its files you changed, and
is told to keep your changes unless its task requires otherwise. A reviewer or
verifier starts its check over. In a client that records sub-agent completions, the
members start in the next coordinator turn if the client starts every turn itself or
the last turn failed. A member that cannot start says in the
status what it waits for. For example, a failed worker may have been returned with
the same file, and only one of them works on it at a time. A worker or check
can start by itself until it has started 64 times, and starts by the coordinator
count too. If you take control after that, it stays paused until the coordinator
returns or adds it again. An ordinary sub-agent is not part of a run. It
is stopped and does not continue.

If scode ends while you have control, a loaded session starts nobody. Send
`/teamwork resume` or `/swarm resume`, and the coordinator decides how the
interrupted members go on. A worker that it returns, then or after a failure, learns
which of its files you changed.

A pause does not answer what a Teamwork check found before it. A reviewer or verifier
that ended without an approval cannot be retired until its findings end, and it does
not matter how often work was assigned since. To go on without the paused check, the
coordinator returns the work to its worker. A check of the same role with a new name
then has to approve the corrected work. A reviewer gets no file list for that, because
the run needs a review of all deliverables anyway. A verifier needs every file that
the paused check covers, also those that were not corrected, or no file list if the
paused check has none. If every file was corrected, several verifiers can share them.
After that the coordinator retires the paused check. A check whose earlier attempt
broke off without a result has no findings. It can be retired once the work was
returned to its worker. `finish` names these steps.

To let another model take over instead, configure `providerFallbacks` in
`settings.json`:

```json
{"providerFallbacks": {"fallbacks": ["claude-opus"]}}
```

A line in the terminal and the status name both models and the reason for every
switch, also when a model is only unavailable for a moment. `scode --print` writes
that line and the notice of a pause to stderr, also without `--verbose`. A
fallback can be the same model on another account. The line then also names the
accounts, for example `claude-sonnet-4-6 (proxy/second)`. This needs one alias for
each account in `sudocode.json`. If `auth_profile` selects a proxy account, that
account pays for every alias, so such a fallback stays on the same account and
cannot take over.
Two aliases that differ only in their `api` format draw on one quota. scode treats
them as one model and shows no switch between them.

A fallback only takes over from the model of the session. A member with a model that
you chose has none, and pauses without quota. `providerFallbacks.primary` replaces the
model of ordinary sub-agents, but not that of a member. No member moves to it unless
`fallbacks` also lists it.

scode reads used up quota only from the status and the error codes of a provider,
never from the text of a message. Some providers give no separate signal, so their
used up quota is treated as ordinary rate limiting:

- The Gemini API for its daily limits.
- Alibaba Cloud DashScope, which sends `insufficient_quota` both for too many
  tokens per minute and for a used up free quota. Behind a gateway, this holds for
  every model whose name starts with `qwen` or `qwq`.
- A new-api gateway that reports its own used up balance on the Anthropic protocol
  only as `new_api_error`.

To correct one result, the coordinator returns it to its worker with a reason
and a list of files. The worker continues its last saved session, so it still
knows its earlier work. It also gets the current task, and it must read a file
again before it replaces it. If its latest attempt failed, the worker is told
that its saved session does not show that attempt. Without a saved session it
starts a new one. The returned worker cannot use file tools outside the list. Reviews
of other files remain valid. When a required check cannot run, for example
because a command is missing, it becomes `environment_blocked`. The coordinator
cannot return work to a worker until you repair the environment and the check
runs again. The coordinator adds it again under the same name. It can leave out
the file list, which then stays the same, but it cannot change it. If the work
itself is at fault, such as a test that never ends, ask
the coordinator to retire the check first. Swarm members follow the same rules.

To repeat a review or a verification, the coordinator adds it again under the same
name. The check keeps its name, role and file list, and always starts a new session.
It gets its own last result, up to 4,096 bytes, as a quote and not as proof, and has to
look at everything again. An approval that it gave before stops counting at once. If a worker is at work,
the check is `queued`, the status shows what it waits for, and it starts by itself
afterwards. It judges the files as they are when it starts. A check that already gave
its verdict on the present work needs a changed brief, so that the same call twice
does not repeat it. A mention or `@all` never starts a check. A run can repeat 64
checks. Beyond that the coordinator adds checks with new names.

A reviewer ends its reply with a line that is only `APPROVED` or only
`CHANGES_REQUESTED`. Markup around the word and a full stop behind it do not matter,
and `Changes requested` counts as well, in upper or lower case. Only the last line of
the reply counts, and only if no other line is the opposite verdict. Other wordings,
such as `Verdict: APPROVED`, are no verdict, and neither is a quoted line or an
approval that is marked as code. If the reply does not
end with a clear verdict, scode asks the reviewer for it once, in the same session,
and the first or last line of the answer decides. The reviewer cannot use tools for
that. A review that reached the step limit or was cut off is not finished, so it is
not asked and has no verdict, whatever it says.

Without a verdict the check is `failed`, and the status says why. That is neither an
approval nor a finding, and it counts against no worker. Its earlier findings stay
open. The run cannot finish until the coordinator has added the same check again, for
which the same brief is enough. It can also retire the check, in Teamwork only after
the work changed and without open findings.

Findings of a reviewer stay open for the content that it judged. An approval of the
same content by another reviewer does not outweigh them, whichever came first.
They end when the same check is repeated and passes. After the work changed, they
also end when one other reviewer approves all files that the findings cover. If every one of these files changed, separate approvals that together
cover them are enough. A reviewer without a file list covers all deliverables, so its
findings need one later approval of all deliverables. scode cannot tell which file
such findings mean. If a worker creates, changes or deletes any other file after them
and delivers, a new approval of all deliverables ends them, although the file that
they mean may be unchanged. scode compares that file with what it was when the worker
started. A worker that failed or changed nothing, a corrected spec or a new commit ends no
findings, and neither does a member that joins or leaves with files of its own.
scode also does not see a correction in a file that no member declared or edited
with a file tool. Then repeat the same check.
Content that was corrected must not come back. In Swarm the coordinator can instead retire
the reviewer. In Teamwork it never retires a reviewer that has findings, because
the run must remember the rejected content. Such a reviewer does not block `finish`
once the work is corrected and approved. If a repeated check waits, hangs or cannot
run, the coordinator can stop it. The check is then `failed`, its earlier findings still
count and it can be repeated. `finish` names each check with open findings and its
files.

The same rules apply to a verifier that failed or gave no evidence, except that only
another verifier can end its findings. A worker that is returned and changes nothing,
or that cannot start, does not end them. A command can also fail for a reason that is
no deliverable, such as an undeclared file or a service. Then no change ends the
findings, and the coordinator adds the same verifier again with a revised brief. They
end when it passes. A verifier that only lacks its environment gives no verdict.
`finish` and the status speak of findings or problems only if the verifier reported a
failure. Otherwise they say that it gave no evidence, and the next step is to add it
again instead of returning the work.

Rework has a limit. A round is a check that failed, changed work, and a check that
failed again. Here a check is a review or a verification, and several failed
checks of the same work are one round. The run stops when the same check failed in
4 rounds in a row, or after 32 rounds in total. Checks with the same role and file
list are the same check. When it passes, its count starts again, unless another
check with that role and file list failed on the same work. A check that could
not run, was interrupted or gave no verdict is not part of a round. But the run also
stops when the same check ends without a verdict twice in a row, with or without
changed work in between. A reviewer whose model has no quota left when scode asks
for the verdict is not counted for that, and its reply is kept. After the stop,
running members finish, but nothing new starts and the run cannot become `Verified`.
File changes stay. The coordinator reports the open findings as unverified, and
`/teamwork status` names the reason and the open checks. Only you can continue, with
`/teamwork resume` or `/swarm resume`, or by approving a revised Teamwork task. This
starts the count again.

A verdict covers the files and the Git commit that the check started with. If one of
these files or the commit is different at the end of the check, the check fails. A
file that was rewritten during the check but has the same content at its end does not
end it, because installers, generators and builds do that. The evidence in the status
and the result that the coordinator gets then name such files. A command of a check
can have rewritten them, or a background command of a worker, which can still run
during a check. If no check explains it, the coordinator can repeat the check. The run
recognizes a rewrite by the change time of the file, or on Windows by its modification
time, so changed permissions or a new hard link count too. It cannot do this on a
virtual file system. It also does not notice a folder that is moved away and back, a
file that exists only in between, or a commit that is left and restored during the
check. After the check only the content counts. A member that
joins meanwhile with other files does not end it. But the verifier and reviewers
without a file list judge all deliverables, so before `finish` they must run again
in full, not only for the new files. If a file or the commit changes
afterwards, `finish` says what changed and the coordinator repeats the check. New or
returned work always needs a new check. A worker that only goes on because of a call or
a request needs none if it only reads, posts and runs tests again, as in
`ls -la && python3 -m unittest test_store 2>&1 | tail -3`. That holds only for a tool that
runs tests itself, such as `pytest`, `python3 -m unittest`, `cargo test`, `go test`,
`jest` or `node --test`, and only with options that choose tests or how they are shown. As
soon as the worker uses anything else, such as a file tool, its to-do list, an agent of its
own or another shell command, the work needs a new check, whether or not anything changed.
That includes tests that run in the background, write their output to a file or update
snapshots (`jest -u`), and everything whose commands the project decides: `npm test`,
`make test`, `tox`, `gradle test`, and scripts such as `python3 tests/run_all.py`,
`npm run test:unit` or a tool in a folder of the project (`tests/bin/pytest`).
Committing only the checked files keeps the verdict. A review of named files
covers only those file digests, but it is still invalidated if Git `HEAD` moves
to a commit that changes files outside the captured deliverables snapshot. In a
Git work tree, full reviews and verifier checks also notice uncommitted or
untracked changes to other workspace files (excluding internal runtime state
directories); scoped reviews do not check those unrelated dirty files. A reviewer
is told of such files as described above. On local workspaces, worker `bash` and
`PowerShell` calls also record files they modify. Outside Git, or if Git refuses
to read the repository, only the captured files count (worker shell diffs fall
back to a bounded directory walk). This also applies to Swarm.

To send an assignment to a configured peer, use `/teamwork --peer author
Check the inventory fix` and approve it. Both sessions need Teamwork enabled.
Quote a name that contains spaces: `/teamwork --peer "my project-1a2b3c" …`.
The recipient chooses `/teamwork accept` or `/teamwork decline`. A session with
another assignment or an active goal, or with Teamwork off, declines
automatically. After accepting, use `/teamwork progress <update>` or
`/teamwork blocked <reason>`. After the work finishes, the recipient can send
a result with `/teamwork deliver <summary>`.
Inspect the result and use `/teamwork confirm` to begin local verification.
If a local check finds a problem, the coordinator can let local workers fix it.
The digests described below then no longer apply to the files that these workers
edited, were assigned or were returned for. All other delivered files must still match.
A returned worker may also delete such a file. A review must then cover the deletion.
If a worker has that file in its own file list, the file must exist, and all checks
fail without it until that worker is retired.
For file deliveries, both peers need access to the same contents at the same
workspace-relative paths. The sender includes SHA-256 digests for recorded
worker files. The receiving session checks them at confirmation, during
review and verification, and before closing the run. File contents are not
transferred. Declare files changed through shell commands in the worker's
`files` list. Declared files must exist when reviewed. Leave out files the
worker deletes, since a delivery only carries files that exist. Use `progress`
for text updates. `deliver` requires at least one recorded file. Both peers must use local workspaces with matching Git
origin, committed HEAD and project subdirectory. Without a usable origin,
use the same Git common directory. Outside Git, use the same local directory.
This comparison includes the commit, so do not commit between `deliver` and the
end of the run, not even the delivered files.
Virtual backends without a local workspace identity cannot verify peer files.
To repeat a failed local review or verification, ask the coordinator to add it again
under its name. Other failed checks remain open.
Use `/teamwork retry` if the session reports pending delivery. A cancellation
request needs the other peer to acknowledge it with `/teamwork stop`. If the
peer cannot answer, use `/teamwork abandon` after stopping to release this
session. The peer may still be working on the files.
Until a run closes, a reply that reaches another session of the same agent
waits there, along with later messages from that peer. Resume the session it
names to continue.
If delivery crosses a cancellation request, the sender sees `Stopped` and
`Delivered`. Inspect the files manually. The stopped run cannot be confirmed
or verified, and the session can start a new assignment.

### Swarm

Enter `/swarm Split the lexer and parser fixes between two workers` to start
immediately. Give workers separate files to limit conflicting edits. The
coordinator can post follow-ups for named members with `@name` on a shared
board. Use `/swarm board` to see up to 50 recent posts in sequence order.
Use `/swarm board 0 10` for the first ten posts, then follow the displayed
next command. `/swarm board #name` shows only one [channel](#channels). A post has at
most 4,096 bytes. The number of posts has no fixed limit, see
[Room in a long run](#room-in-a-long-run). Reading history leaves member cursors unchanged.
Each post starts with
`- #` and its number at the margin. The further lines of a post are indented, and
hidden characters are written out, such as `\u{200b}`.

Members can also call each other with `@name` or `@all`. When a member starts or
continues, it gets a short list of the other members with their roles and files.
It is told to mention only the member that has to act next, and `@coordinator` only
for the final delivery, a blocker, a decision, or if no other member has to act. Such
a post starts a
waiting worker at once, even while the caller goes on working. The started worker
belongs to the session. It keeps running if its caller is stopped, and
`/swarm stop` ends it. It gets the lower of two permission modes: the caller's
mode and the session's current mode. If you switch the session to read-only, a
worker that is called afterwards cannot change files. It uses the caller's model
and effort, even if you selected another one with `/model` after the caller started.

The caller learns what became of its call. `running` means that the worker
started. `queued` names what it waits for, for example its own current work, a
check, or a failed worker that holds its files. It keeps the call and starts with
the next saved result or coordinator turn that finds it ready. `refused` means
that its agent could not start or that it was woken too often, with the reason.
After a failed start it keeps the call as well. A call is also `queued` if one of
the two permission modes is `prompt` and the other is not, and for ACP clients
that start members only in a coordinator turn.

#### Calls of the coordinator

A post of a member with `@coordinator` or `@all` gets the coordinator a turn. If one
is running, the call reaches it before its next model request. Otherwise a new turn
starts. Several calls that wait become one input, and it only names the posts, so the
coordinator reads them on the board. While you control the tools, the call waits for
their return. If you cancel a turn while other inputs wait, a call waits behind them
until you go on. Nobody is called once the run is stopped, finished or at its rework
limit.

Other posts of members start no turn, unless the coordinator waits for any post with
`swarm_wait(mentions_only=false)`. Then every post of a member is such a call, until the
coordinator has read a new post or waits again without this.

A coordinator that waits ends its turn. If you asked it something and it said nothing in
that turn, it is told once to answer you first. It can run no tool in that answer.

If the caller delivers its result before the coordinator has read the post or taken up
the request, and others are still at work, that starts no second turn. The coordinator
is told in its next turn that it has not read this result. An answer still waits for the
coordinator after it has read it, until it confirms the answer or asks again. If nobody
else is at work and no turn has the call yet, for example because a tool of the
coordinator still runs, the same turn gets the call and a note that names this result. If
a member still writes its result, for example a summary of it, the note comes once no
member does. In all other cases the result starts a turn as usual, for example if the
coordinator has dealt with the call, if a turn has it and nobody else is at work, or if
the caller failed.

If the coordinator then reads the last result by itself, for example because its turn
waited for that member, no result follows any more. It gets one more input that names
the results that it has not read.

A result can still wait for a turn when the session ends, for example because you
interrupted the turn that would have got it. After a restart, the coordinator is told in
its next turn that it has not read this result. The same applies if you resume the same
session in place, which only a shared session history allows, or change to another
session, for example with `/clear`: that one gets no results or calls of the run, and the
coordinator is told once you resume the session of the run. If members still worked
there meanwhile, it can be told only once the last of them has ended.

In terminals and in ACP clients that use the session's input queue, the turn starts by
itself. In other clients the coordinator sees the call in its next turn, and the caller
is told so. `/swarm status` shows how far the coordinator has read the board and which
calls it has not read, for example `coordinator read #2 · unread calls #5, #7`. It names
the first three and counts the others. This
stays until it has read those posts, also after a restart.

The coordinator and the members follow the same rules for posts:

- Mention only who has to act next, and say what to do and what you expect.
- Mention `@coordinator` only for the final delivery, a blocker, a decision, or if no
  worker has to act next.
- Write a name without `@` if nobody has to act, and use `@all` only for rules,
  decisions or interface changes that concern everyone.
- Refer to a post with `#seq` instead of repeating it, and do not answer thanks.
- End the final post with `[done]` and one sentence.
- A mention never starts a reviewer or verifier.

The coordinator can also add a worker with `swarm(action="add", ..., from=...)` or
`succeeds=...`, or assign a member to a `channel` (defaults to the main channel).
Adding a Swarm member atomically posts its public assignment `brief` (up to 16,384
bytes and `PAGE_BYTES`-bounded; deduplicated on retry) to that channel so all eligible
readers share context; never place credentials or private data in a `brief`. A member's
starting read cursor skips its own brief post, and if launch fails, both the channel
grant and tail brief are rolled back cleanly.

#### Numbered groups and mention rules

- **Numbered groups**: `swarm(action="add", name="mod", count=N, ...)` creates
  homogeneous workers `mod-1..mod-N` (omit `files` on `count > 1` or use `shards`),
  and `add(name="mod", shards=[...])` creates heterogeneous shards registered under
  `Run.groups`, with a shared or per-shard brief post. Partial launch failures roll
  back cleanly, and re-running fills only missing shards. `wake` and `kill` also
  accept a group name, and intra-group `depends_on` handles killed/failed upstream
  shards cleanly.
- **Mention resolution**: `@mentions` resolve in strict order: exact member name >
  `@all` / `@coordinator` > case-insensitive unique member > registered group name
  (ambiguous names are refused; retired members are not shadowed by a same-named
  group; fenced code and emails are ignored; each recipient wakes at most once per
  post). Mentioning an already-delivered verifier does not wake it or trigger
  `unmatched`; to re-run a verifier, add a fresh check with
  `swarm(action="add", role="verifier", name=..., ...)`.

The coordinator requests a verifier to run a shell check before finishing.
A reviewer is optional. If there is one, its findings block the finish until the
corrected work is approved or the coordinator retires that reviewer. Every
deliverable then needs a valid review, also if the reviewer checked only some
files. Unlike in Teamwork, several reviewers can share the files. `finish` names the
files without a review. Unfollowed non-mention posts in side channels do not block
`finish`; a successful `finish` still lists unread mentions.

`/swarm status` (and `/teamwork status`) separates `Requests`, `Progress posts`,
`Completion posts ([done])`, and `Verification`, shows unread post/call counts plus
`/swarm board #name` hints and any active `Scheduled wait`, and pinpoints per-channel
stalls without masking other working channels.

#### Channels

Every member gets the posts of the main channel. For a side discussion, the coordinator or
a member can create a channel with a name and a topic, using the tool `swarm_channel`. The
posts in it go only to its subscribers and to the workers that they mention. The one who
creates a channel is subscribed to it.

- **Open channel**: omit `members` (or pass `null`). Everybody in the run can subscribe
  to it and read its earlier posts. Passing explicit `members: []` is refused.
- **Restricted channel**: created with a non-empty list of members. Only they, its creator
  and the coordinator can see it, and the listed members are subscribed. Its creator and the
  coordinator can add members later. The list of channels shows it to nobody else, and
  whoever else asks for one of its posts by number is only told that the post is restricted.

A subscription brings the posts from then on. Earlier ones are only shown to a member that
asks for the history of the channel (`swarm_read_board` with `channel`, `since`, or `seq`),
which returns `lookback: true` and leaves its reading position (`read`) unchanged (`since=next`
pages through channel or history results). To advance your read cursor so `swarm_wait` (which
refuses `since > read`) can park cleanly, call `swarm_read_board()` without `since`, `seq`, or
`channel`. On `unsubscribe`, no further posts arrive, while any unread posts and `@#channel`
calls from the subscribed `(from, until]` span remain visible across restarts and
re-subscriptions. Calling `swarm_channel(action="list")` does not count as non-reply work.
The coordinator can read every channel, gets new posts only for subscribed channels, and can
wait on a specific channel across restarts with `swarm_wait(channel="#name")`. Subscriptions
and reading positions are saved with the run, so they survive restarts.

A mention in a channel works as on the main channel, with these differences:

- `@#name` calls all subscribers of that channel, from any channel.
- `@all` only works in the main channel. In another one, and for `@#main`, the post is
  refused and its sender is told what to use instead.
- A worker without a subscription still gets a post that mentions it, if it may see the
  channel. If it may not, the post is refused, and its sender is told who cannot see it.
- A name of no channel or of an archived one calls nobody. The receipt lists it as
  `unmatched`.

Its creator or the coordinator can archive a channel. It then takes no more posts, and those
who could read it still can. A run has at most 64 channels, archived ones included.

`/swarm status` lists the channels with topic, creator and number of subscribers, and after
each member the channels that it gets, for example `in #parser`. You see all channels, also
the restricted ones: `/swarm board` shows the posts of all of them, stamps each post with its
UTC timestamp (`Time: YYYY-MM-DD HH:MM:SS UTC`), and names the channel of each post that is
not in the main one. `/swarm board #parser 0 10` shows the first ten posts in `#parser`.

A restricted channel decides what Sudo Code sends to a member. It is no protection against
a member that looks for the text itself. The posts are saved in plain text with the session,
usually in the workspace. `read_file`, `grep_search`, and `glob_search` withhold the saved
sessions and agent histories for every member (even when no restricted channel exists,
canonicalizing symlinks, `..`, backslashes, and case), and `handoff` history/pending redacts
earlier rounds written by members who know more restricted channels after reassignment, but a
command in a member's shell can still read workspace files unless sandboxed. A member that
may see a post can also repeat it elsewhere, and channel names can be probed (attempting to
create, join, post to, or read an existing restricted channel refuses with an error that
reveals the name exists). So do not put credentials into any channel.

#### Rate limits and long catch-up

Configure sliding-window Swarm rate limits in `settings.json` under `collaboration.rateLimits`
(all positive integers; `windowSecs` max `86400`, defaults tuned safely above observed baseline):

```json
{
  "collaboration": {
    "rateLimits": {
      "windowSecs": 60,
      "memberPosts": 30,
      "runPosts": 60,
      "broadcastRecipients": 48,
      "wakes": 30
    }
  }
}
```

- When a post exceeds `memberPosts`, `runPosts`, or `broadcastRecipients`, `swarm_post_message`
  returns a structured error (`{"throttled": true, "scope", "reason", "retry_at", ...}`)
  without saving the post. `handoff` actions, `kill`, and idempotent duplicate `event_id`
  submissions remain exempt.
- When `wakes` is exhausted, idle workers are queued until `retry_at`, displayed in
  `Scheduled wait` status, and automatically started once the cooldown expires (or on
  `/swarm resume` after a restart). Sliding-window counters persist across restarts.
- Workers reading long board backlogs (>64 read-only catch-up pages) track `catchup_wakes`
  and preserve their `work_generations()` budget across wakes, `handoff` requests/members,
  missed-reply reminders, and user takeover continuations.

### Questions between members

In both modes, the workers and the coordinator can ask each other something that
has to be answered. They use the tool `handoff` for this. A post on the Swarm board
only informs or calls somebody, but a request holds the run open: `finish` refuses
while one is not settled, and names its number, who waits and who has to act.

In Teamwork, which has no board, both are told to ask only who has to act, to ask the
coordinator only about a blocker or a decision, and to send no request for progress or
thanks.

A request goes to one worker or to the coordinator. A worker that has delivered
continues its own session with the question, as described for `@name` above. A busy
worker gets what came in after its current work. A run starts with at most one page
of requests, and the worker runs again for the rest. The answer continues the worker
that asked in the same way. That worker then confirms the answer, or asks again in the
same request. If it was retired, is paused for its quota or does nothing more by
itself, the coordinator takes its place. A confirmation starts nobody.

A worker can end its run without an answer and report its result only to the
coordinator. What happens then is saved together with the end of that run:

- If it was started again only for this request and did nothing else that its final text
  could be about, that text is passed on as its answer. It is marked with `passed_on`,
  also in the history. The one that asked still has to confirm it or ask again.
  This does not happen if it can read a restricted channel that the other one may not see.
- Otherwise it is reminded once in each round. It runs again and is told that only
  `reply` or `reject` reaches the one that asked. The same happens if the text is empty
  or has more than 4096 bytes.
- If it ends again without an answer, the coordinator decides about the request at once,
  also while the one that asked still works. A final text after a reminder is never
  passed on.

Its first run, a return, a post, a wait or a call on the board, another use of `handoff`,
also if it was refused, a command in the background, even if it ended first, a message
from another session and control by you all count as something else. So does a question of
its own that was still open when the run began, and a text that was cut off or that the
worker wrote because it reached its step limit. Looking with the actions `members`,
`pending` or `history` of `handoff` does not count. Only commands that were started with
`run_in_background` are recognised, not what the shell puts in the background with `&`.

A worker that waits for the answer to a question that it asked after this request came is
not reminded. Asking the same recipient once more before it answered makes neither of the
two newer. The note at the worker's result tells the coordinator what was done.

The worker that asked can also give its request to another worker or to the
coordinator. This begins a new round, and only the new recipient can answer it; earlier
secret entries authored by a member who knows more restricted channels are hidden/redacted
in `history` and `pending` from unprivileged recipients. What
the earlier one still sends is kept in the history as late. The run keeps one late
answer of a member for each round and refuses more. The coordinator can do
this with every open request at any time, also after it was answered. That answer
then no longer counts, and the result of the tool names it. The coordinator can take
the request itself, answer it and, if the worker that asked cannot go on, confirm
that. So a request never keeps a run from going on for good.

A worker with an open request of its own is not done. Members that depend on it and
checks of its files wait until the request is settled, and the status names it. Only
the worker that it asked can start before that, because it has to answer. A request
is refused if the worker that it asks could start only after the one that asks is done,
because then nobody could go on. The error names who waits for whom. This can also
happen later, for example when a worker changes other files. The status, `finish` and
the notice of a run that stands still then name who waits for whom and what the
coordinator can do.

Workers that have started can also end while each of them waits for the answer of the
next one. Nobody starts any more then. The same places name all these requests and who
waits for whom, for example `R1, R2, R3 wait for each other: a waits for b, b waits for
c, c waits for a.` The coordinator takes one of the requests and answers it, or gives it
to a worker outside of the circle.

Members find each other by name, role or file. A request to an unknown or retired
name, or to a reviewer or verifier, is refused with its own reason. Checks also send
no requests. If a worker fails or is retired with an open question, the question
goes back to the one that asked, or to the coordinator. The same happens to open
questions and answers if you change the task. If the coordinator retires a
worker, the result of the tool names the requests that wait for the coordinator then.

A request has at most 8 rounds, and a run has at most 64 unsettled requests. Beyond
that, new questions are refused with the reason. The existing ones can still be
answered and confirmed. After the last round, only the coordinator can go on with a
request. It gives it to somebody else as a new request, and the old one counts as
replaced. In a [run that has almost no room left](#room-in-a-long-run), the coordinator
can still take each request and settle it.

A request that is not needed any more, for example after you changed the task, can also
be dropped. Only the coordinator can propose this, and only you decide. You are asked in
every permission mode, also with full access. The question shows:

- who asked whom, and the state of the request
- the latest question of the one that asked, and the one of the coordinator if it asked
  something else since
- the latest answer or refusal of a member, also one that no longer counts, and the one
  of the coordinator if it answered later
- how many other answers there are
- the reason of the coordinator, and the members that can start once the request is gone

A long text is cut, with the number of characters that are left out. The request is
dropped only if you choose "Drop it". It stays open if you keep it, skip or cancel the
question, or if the client cannot ask you. It also stays open if somebody answered it,
gave it away or asked again while you were deciding. A headless run cannot continue the
run of a session, so it drops nothing. The history of the request keeps the question
that you saw and your answer. A dropped request no longer holds up `finish`, but every
review and check is still required. The member that asked is not told, and the result
of the tool says so to the coordinator.

`/teamwork status` and `/swarm status` count the requests and list the open ones. The
open ones of a stopped run count as cancelled. A
question or an answer to the coordinator gets it a turn, like a
[call on the board](#calls-of-the-coordinator).

### Room in a long run

A run saves its members with their briefs and the state of each post and request in one
file, and takes new text until this has about 1.5 MiB. The texts of posts and requests are saved
beside it and do not count. So 300 posts and 64 requests with 8 rounds each take less than
a fifth of the room. Long briefs of members take more.

The status shows what is left, for example `Room left for new posts, requests and
members: 82%`. What the open requests still need is already taken off. Once a post, a
request, a member or a changed task does not fit any more, it is refused and nothing of
it is saved. The error and the status say what goes on: open requests can still be
answered and confirmed, members can still deliver their results, and the run can finish
or stop. A check that is missing for `finish` is a new member, so add the checks while
there is room for them. Otherwise stop the run and start a new one.

### Status and recovery

Use `/teamwork status` or `/swarm status` to inspect the phase and members.
If a coordinator turn ends, nobody is at work and the run is not finished, one line
names the reason and the next step. It appears again only after the state of the run
changed. It does not appear
while the run has no members, after a cancelled or failed turn, or once the rework
limit stopped the run. Use
`/teamwork resume` or `/swarm resume` to continue. `/teamwork stop` and
`/swarm stop` end the run and request cancellation of working members. Their end starts
no turn, but a client that records completions still gets them. The next turn tells the
coordinator that you stopped the run and whether its work was verified, unless you
start a new run first.

If there are several reasons, the line names the first of these:

1. Members that the next turn starts.
2. A check that could not run, or a member that failed or is blocked, unless an open
   request has to be settled first.
3. Results that the coordinator has not read.
4. Calls on the board that the coordinator has not read.
5. An open request, with who has to act on it. This includes one that was read and not
   answered, and members that wait for each other.
6. A worker that is paused because its model has no quota left. Only you can change that.
7. A check that found problems, or if there is none, one that gave no evidence.
8. A check that is paused because its model has no quota left.
9. What else is missing until the run can finish, for example a worker, a review or a
   check.

The run accepts the next step as it is now, with one exception. The line does not look at
the files. If they or the commit changed after a check, `finish` refuses and names the
check that has to run again. If the run has no place left for
the work that it still needs, only a new run leads on.

The status shows the same line as `Nobody is at work`, unless a result still waits for
its turn. The coordinator gets it at the start of its next turn, except for members
that this turn starts. The line starts no turn by itself.

If `scode` was killed while members were working, reopen the session. In the
terminal, one line tells you that the run was interrupted. The members that were at
work ended with the process. Until you resume the run, `/teamwork status` shows each of
them as `ended with its process` and not as `working`, and the coordinator is told the
same with every turn and with every call that is refused, so that it does not wait for
them. A member whose tools you had taken over still shows as `paused`. Use the same `resume`
command. Those members become `failed` with the reason
`interrupted`, and nothing runs again by itself. The coordinator inspects their
files first, since an edit may be incomplete and a command that they started may
still be running. It then returns an interrupted worker, and adds an interrupted check
again under its name. `resume` is refused while the earlier process may still be alive.
Until the run is resumed, new messages are refused and the saved ones stay.

Start a new assignment after stopping. Existing file edits remain in place.

After disabling an experiment, reopen the session with `scode --resume latest`.
You can still use `status`, `stop`, `/teamwork abandon` and `/swarm board`
without a model request.
For a one-time report, run `scode --resume latest '/teamwork status'`.
Use the interactive REPL to send a cancellation request to a peer.
Use `/skills teamwork` or `/skills swarm` to invoke a skill with the same name.

## Background tasks in the REPL

Background Bash/PowerShell terminals and this session's background sub-agents
share a compact entry on the existing footer row. Explicit background launches
and agents automatically moved to the background use the same view. It shows
running terminal/agent counts and unread completion results. When neither
exists, the entry is hidden; no additional permanent row is reserved.

After the foreground turn finishes, the status row shows outstanding work, for
example `1 task still running · turn 549 finished`. Running or stopping tasks
use the amber activity accent and the same logo at a slower 400 ms cadence;
the completed-turn suffix uses the muted theme color and stays fixed. Unconfirmed
or failed tasks take priority with static warning/error text. Foreground work
and input questions retain priority. Animation stops when the row is hidden or
no work remains. The status and footer consume the same task-event projection;
the animation does not indicate new task output or advance elapsed counters.

The task summary normally shows just the counts. With an empty prompt, press
**↓** to focus it; **Enter to view** then appears. Press **Enter** to open the task list.
**↑/↓** selects a task, **Enter** opens its details, and **k** stops the selected
running task. In details, **↑/↓** or **PageUp/PageDown** scrolls the output tail;
**Esc** returns to the list, then **Esc** returns to your preserved prompt.
`/tasks` (or `/ps`) also opens the browser, including completed history after
the footer entry disappears. Existing `/tasks list|get|stop` commands remain
available for persisted agent manifests.

Shell details update while the parent is idle and include stdout/stderr,
labelled runtime, status, and the actual exit code. Long commands wrap across
up to three preview rows. Output sits in a theme-colored frame that shrinks
with the terminal; its row range refers to the wrapped, retained output tail.
Internal blank lines and output colors are preserved, and the stop hint only
appears for active tasks. The preview retains at most
24 KiB per task; complete shell output is stored in the private temporary log
shown by **Full output** and `rawOutputPath`. Logs remain in the OS temporary
directory after completion. The session retains at most 50 completed tasks
in memory, plus active work. The list shows its current entry count. Finishing a
task or opening its details makes it recently used; when the history exceeds
50 entries, the least recently used result leaves automatically, without a
restart. Selecting a list row, repainting, status queries and output updates do
not extend retention. A long-running task enters history when it finishes.
There is no age-based expiration within this limit. This does not delete their
complete logs. Agent details use the same layout,
showing current activity and recent output, then their
final result. These are tasks owned by this session, not a view of other agents
on the machine.

Reading a completed task acknowledges its result and removes its unread
indicator. Inspecting a running task does not acknowledge a future result;
completion while its details are open is already visible. Closing the browser
does not cancel work. Questions and permission prompts retain keyboard
priority. Stopping a task cancels its process group and owned child tasks;
exiting the session stops and reaps background processes. Background work
survives cancellation of an unrelated parent turn. Sub-agent completion keeps
using the existing automatic notification/queued follow-up path.

## Scheduled jobs

A scheduled job delivers a message on a schedule: a 5-field cron expression
(`--schedule`), a fixed interval in seconds (`--every`) or one Unix time
(`--at`). The agent creates one with `CronCreate`; by default the message comes
back to that same agent. You can also use `/cron add` or `scode cron add`:

```bash
scode cron add --schedule "0 9 * * 1-5" --prompt "Summarize yesterday's commits" --name standup
scode cron add --every 3600 --prompt "Check the build" --agent build-bot --delivery steer
```

A job addressed to an agent (`--agent`) arrives as a peer message marked
**scheduled**, through that agent's inbox and message queue. By default it
waits until a running turn ends; `--delivery steer` inserts it into the
running turn at its next safe point, like a message sent with **Enter**. An
agent that is not running receives it when it next starts. A job without
`--agent` starts a fresh read-only headless session in its `--cwd`.

Five-field schedules use Unix weekdays. Sunday is 0 or 7 and Monday is 1.
Names such as `MON-FRI` work too. Existing jobs keep their original firing
days. An explicit seconds field selects the native six-field syntax with
Sunday numbered 1.

CLI jobs live in the config home's `crons.json`, shared by every scode process.
The interactive REPL, the ACP server and `scode cron daemon` each run the
scheduler, and a lock ensures one of them fires each run. A run more than ten
minutes late, for example after sleep, is recorded as missed instead of
firing late. `scode cron tick` fires due jobs once, unless another process is
already scheduling.

The task browser has a **Scheduled** tab: open it from the footer as above,
then use **←/→** to select Scheduled. **↑/↓** selects a job, **Enter** shows its details, **e**
enables or disables it, **r** runs it now, and **d** deletes it after you
confirm with **y**. **←/→** switches browser tabs. The footer shows how
many jobs are enabled. Desktop hosts manage the same jobs through the ACP
`_sudocode/cron/*` methods. Registered hosts can negotiate
[session scheduling](acp.md#registered-session-scheduling-v1) for jobs that
belong to a specific conversation.

## One-shot prompt

```bash
scode "explain this codebase"
```

A one-shot prompt streams to stdout and exits when the turn completes.

## JSON output

```bash
scode --output-format json prompt "summarize src/main.rs"
```

`--output-format json` switches the streaming surface to a
machine-readable event stream. Pair with `scode acp` for an editor or
service integration; see [`acp.md`](./acp.md).

## Resuming a session

```bash
scode --resume latest
scode --resume <session-id>
scode --resume path/to/session.jsonl
```

`--resume` replays the named session into the REPL with full context.
The restored session ID scopes the runtime, default plan file, and session trace.

`latest` prefers your most recently used interactive session with saved history. A newer
`--print`/`-p` run keeps its own transcript without displacing that session.
One-shot transcripts remain resumable by ID or path, and are the fallback
when no interactive history exists. Empty startup sessions stay behind saved
conversations. Resuming a one-shot transcript in the REPL makes it an
interactive session for subsequent `latest` selection. Older transcripts
without a session-mode field remain interactive for compatibility.

If the Git branch or commit changed since the last successful turn, the next turn
tells the model the old and new branch and commit and up to 20 files that differ.
This also works while a session stays open. The cached system prompt stays the
same. Commits made during a turn that used tools are not reported, whoever made
them. A commit from a background command or agent after the turn is reported.
Uncommitted changes are not.

The shared engine reconciles interrupted tool exchanges before continuing. It
accepts results stored in either `tool` or `user` messages and leaves complete
exchanges unchanged. A call that never returned receives a cancellation result.
An unmatched, late or duplicate result is sent to the model as marked historical
text, including its tool name, ID, output and error state. Its structured source
record remains intact for session replay and `/undo`; recovery never reruns a
tool. The same rule applies to ACP, model changes and subsequent tool round trips,
without retrying a malformed request or discarding the transcript.

## Health check

```bash
scode doctor
```

`scode doctor` reports auth mode resolution, provider reachability, MCP
server status, config resolution, the permission policy, the sandbox
mode, and the tool / skill inventory.

## Prompt cache stability

A session saves its assembled system prompt alongside its transcript. Normal
turns, compaction, process restart, and session forks reuse that snapshot. Editing
`AGENTS.md`, memory files, CLI package installations, skills, or agent definitions on disk does not silently
change an existing session's system prompt. A new session reads the current files.
Plugin/feature reloads explicitly rebuild the snapshot. An explicit new static
prompt override, memory-mode change, workspace/agent change, or changed deferred
tool catalog also builds a replacement. Resuming without repeating a custom
prompt flag keeps the saved prompt.

Snapshots are optional: older transcripts acquire one on their next normal turn
or successful compaction. A failed compaction does not modify the transcript.
The snapshot freezes advertised context, not runtime permission enforcement.
Tool schemas and the deferred catalog use name order. Upgrading from an older
version with a different order can cause one prefix rebuild; subsequent requests
keep that order, with the existing one-time reveal on first tool discovery.

Main-agent turns, subagent turns, and summary requests use the same request
builder. Mock PTY tests capture the HTTP payload after provider conversion and
check system blocks, tool definitions, reasoning settings, routing identity, and
message prefixes. These tests protect the requests scode controls; they do not
simulate actual provider cache hits. Cache usage reported by the real provider
remains the evidence for actual reuse.

## Custom system prompt

```bash
# Replace the built-in identity + behaviour blocks
scode --system-prompt "You are a terse release bot." "cut a release"

# Keep the defaults, add house rules as the final *static* block
# (cached with the built-ins; dynamic workspace context still follows it)
scode --append-system-prompt "Never push to main." "cut a release"

# Both at once — they compose
scode --system-prompt "..." --append-system-prompt "..." "cut a release"

# Preview what the model will receive
scode system-prompt --append-system-prompt "Never push to main."
```

`--system-prompt` swaps out the static blocks (`You are Sudo Code…`,
`# System`, `# Working`, …); `--append-system-prompt` adds a trailing
block after the workspace context (environment, `AGENTS.md`, auto-memory).
Neither is truncated or escaped, and the workspace context is always kept.
Both are global flags, so they also apply to `scode acp` as the process
default that ACP sessions can further adjust per session via
`_meta.sudocode.systemPrompt` / `appendSystemPrompt` — see
[`acp.md`](./acp.md#per-session-system-prompt-_metasudocode).

## Models

Select a model with `--model`. See [`models.md`](./models.md) for aliases
and provider-specific behavior.

```bash
scode --model opus
scode --model sonnet --auth subscription
```

## Authentication

See [`authentication.md`](./authentication.md).

## Permissions and sandbox

See [`permissions-and-sandbox.md`](./permissions-and-sandbox.md).

### Permission rules

`permissions` in the settings can name calls that need special treatment, in every
permission mode:

```json
{
  "permissions": {
    "deny": ["Bash(git push:*)", "write_file(notes.txt)"],
    "ask": ["WebFetch"],
    "allow": ["Bash(cargo test:*)"]
  }
}
```

A rule names a tool, under its own name or as `Bash`, `Read`, `Write`, `Edit`, `Glob`,
`Grep`, `Agent` or `SendMessage`. Text in parentheses limits it to one command, path, URL
or message, and `:*` at the end to everything that begins with that text. `deny` refuses
the call, `ask` asks you each time, and `allow` runs it although the permission mode would
not. `allow` for a path covers a search there only if its pattern does not lead out of it.

The text has to match as it is written in the call, so a rule for `git push` does not catch
`cd app && git push`, and one for `notes.txt` does not catch `./notes.txt`. `Monitor` and
`PowerShell` run commands too and need rules of their own.

In `workspace-write`, a `bash` command that only looks at files inside the workspace runs
without a question; see
[Shell commands in `workspace-write`](./permissions-and-sandbox.md#shell-commands-in-workspace-write).
A `deny` or `ask` rule for such a command still holds. A rule for a file tool, such as
`Read(secret.txt)`, does not cover `cat secret.txt`.

The `deny` and `ask` lists of all settings files hold together: the settings of a project
and `settings.local.json` add rules to those of the user and cannot lift one. For `allow`,
the list of the project replaces the one of the user, and `settings.local.json` replaces
both.

The `deny` and `ask` rules of the session also bind every agent it starts: sub-agents and
those they start, forks, and the members of a team, also when another member wakes them
or when they continue an earlier session. The question names the agent, and your approval
holds for that one call. If nobody can answer, as with `-p` or an ACP client without
permission requests, the call is refused and the agent learns why. A call that the role
of a member rules out is refused without a question.

A session reads the rules when it starts and again when it is rebuilt, for example by
`/model`. Agents that start after that follow the new rules. One that already runs keeps
the rules it started with.

`allow` rules hold only for the session itself. An agent needs your approval, or gets a
refusal, wherever its own permission mode does not cover a call.

## Inspecting context usage

`/context` in the REPL draws the context window as a grid of squares, one
color per category (system prompt, system tools, MCP tools, agent types,
memory files, skills, messages), with free space in `⛶` and the buffer
auto-compaction keeps in reserve in `⛝`. The legend lists each category's
estimated tokens and share of the window. The headline total uses a valid
provider-reported occupancy anchor from the latest task response. Without one,
it shows a full next-request estimate, including the actual system and tool
overhead, marked `≈`. Successful compaction clears the old anchor; manual,
automatic, and resumed sessions refresh the meter without resetting cumulative
tokens or cost. Summary-request usage counts toward the cumulative bill but
does not become a task-response anchor or add a conversation turn.
The footer summarises each source with a count and a token total;
`/context all` expands it to one line per tool,
agent type, memory file, and skill. Tool definitions are counted exactly as
the next request would carry them: a deferred tool the model has not yet
discovered through ToolSearch is listed but costs no tokens.
The window and auto-compaction reserve use the current session's endpoint
catalog, including discovered limits that override the built-in model table.

## Managing saved sessions

In the iocraft REPL, `/session`, `/session list` or `/resume` opens the same input
component used by `/model`. Type to filter, use arrow keys to select, press
Enter to switch, or Esc to return to the prompt. The current session is marked
in the list. The one-shot `/session list` command still prints a text report.

`/session delete <id>` asks for confirmation in that input component, with
Cancel selected by default. Esc also cancels. `/session delete <id> --force`
skips confirmation; both paths reject deleting the active session. Session
selection and confirmation are available after the current model turn finishes
or is cancelled.

## Compacting a long conversation

`/compact` in the REPL, ACP, or `scode --resume <id> /compact` uses the same
model-backed checkpoint pipeline, even below the automatic pressure threshold.
Older history and any previous checkpoint are summarized together. The whole
replacement history, including the checkpoint, recent messages, continuation
framing, and Todo state, must shrink to at most **50% of the original history**
and fit the next request's safe budget. **30% is the ideal target**, rather than
a minimum or a separate success condition. These figures use local content
estimates; reaching them does not guarantee lossless summarization.

The retention ratio uses the original history before any tool-output trimming.
The run retains at least four recent messages and complete tool exchanges by
token budget. Automatic compaction first stages large-tool-output trimming; it
can commit that alone only when the same 50% and request-budget checks pass.
Otherwise, both summary attempts reuse that same frozen, trimmed copy; manual
compaction summarizes its frozen original source. If protected content prevents
the target, the operation fails without installing a weaker replacement.

The visible summary allowance is dynamic: at most 12,000 tokens, reduced by the
space left after retained history and framing, the next-request target, and
the model's output limit (including `maxOutputTokens` overrides). The prompt
keeps 8,000 tokens as soft guidance and asks for a shorter summary when needed.
Budgeted thinking can require additional output reservation. Adaptive thinking
does not add a manual thinking budget to the summary's output ceiling. Both the
summary request and the following task request are checked against their own
actual system, tool schemas, output reservation, and safety buffer; pending
user input also reduces the next request's history budget.

One run allows at most two completed summary responses, four actual model HTTP
requests, and two transient retries, shared across cache-safe generation,
standard-path fallback, and shorter-summary attempts. Local preflight rejection
does not count as an HTTP request. Authentication and permanent protocol errors
stop immediately; unchanged oversized requests are not resent.

Reports distinguish `target_met`, `skipped`, `failed`, and `cancelled`, with
the method, estimated before/after history, retention ratio, target, and reason.
An unchanged, previously committed achievement with the same request state and
budget can skip without another model call; history with no summarizable source
can also skip when the original request is safe. A skipped report describes the
current unchanged history and does not claim a new reduction. The configured
provider must be available when a summary request is needed.

Empty, truncated, tool-calling, non-shrinking, or over-target summaries are never
installed. Failure or cancellation before commit preserves source messages;
pre-request failure stops that request, while post-turn maintenance failure
keeps the already streamed response in history but still fails the prompt/run.
Streamed output alone does not make that run successful. Cancellation after a
durable commit reports the committed result. Resumed one-shot `/compact` handles
Ctrl-C by waiting for its final report and usage receipts before exiting.

Known usage from every summary attempt, including rejected summaries and
cancelled requests, is saved separately as maintenance usage and counted once
toward cumulative billing. Unknown usage stays unknown in its receipt, leaving
the complete cumulative paid amount unknown while retaining known token
subtotals. The status line can still show an estimated cost marked `~`.
Maintenance metadata does not change active history or its occupancy anchor;
a persistence failure is reported explicitly. Durable maintenance receipts are
merged when capturing the source revision, including receipts added externally
while message history stays unchanged.

Before archiving or replacing history, the source's durable revision is checked.
A detected external change rejects the candidate and reloads the newer source
without writing the stale snapshot; unsaved maintenance metadata is reported.
If the source cannot be parsed or reloaded, ordinary persistence and exit do
not write back the stale history. A successful reload restores normal writes.
The check detects changes observed during commit preparation and is not a
cross-process lock or compare-and-swap. Successful replacements archive the
original JSONL at `<transcript>.before-compact-<timestamp>` before committing the new
history. Keep these files to inspect or recover older context; they are not
subject to automatic cleanup. See [ACP compaction](acp.md#slash-commands) for
budgets and persistence details.

### Limit execution steps per turn

Set `maxSteps` in `.nexus/sudocode/settings.json` (or user settings):

```json
{"maxSteps": 5}
```

Use a positive integer, for example 5 or 10. Omit the setting for unlimited
execution. One step is one completed model/tool round; several tool calls in
one model response count as one step. After the last round's results arrive,
scode sends a final request with no tools and instructs the model to answer
using existing results, describe unfinished work, and discuss concrete next
steps with the user. This final answer is an additional model request, outside
the execution budget. Each new user turn gets a fresh budget. Already-started
background work is not cancelled by this limit.

Subagents (`Agent`, `agent_spawn`) get the same budget for each of their turns
and wind down the same way, returning what they found as a completed result.
Without `maxSteps`, a subagent turn is limited to 100 steps.

## Editing files

`edit_file` requires a nonempty `old_string`. By default it must match exactly
once, including after LF-to-CRLF normalization. Ambiguous edits return an error
without modifying the file. Include more surrounding context to select one
occurrence, or set `replace_all: true` to replace every non-overlapping match.
Use `write_file` to create a file or replace its full contents.

`write_file` refuses to replace a file that the agent has not read, or that
changed since the agent last read or wrote it, for example because you edited it
or switched branches. The agent then reads the file and writes again. Each agent
has its own record: a subagent or a returned team member must read the current
file first, and so must a session that you resume. Reading any part of the file
counts as reading it. `edit_file` is not refused, because `old_string` must match
the current content. Empty files and files that `read_file` cannot show, such as
binary files, are not protected.

## Images and browser screenshots

The CLI accepts PNG, JPEG, GIF, and WebP references in a user prompt:

```sh
scode --model <vision-model> 'Describe @/absolute/path/screenshot.png'
scode --model <vision-model> 'Describe @"screenshots/home page.png"'
```

In the REPL, paste a clipboard image with **Alt+V**, with **Ctrl+V** where the
terminal passes it through, or with the terminal's own paste (Cmd+V on macOS)
when the clipboard holds only an image. On Windows Terminal, Ctrl+V is the
terminal's text paste, so use Alt+V there. The image shows as `[Image #N]`, and
it is attached on submit exactly like a typed reference: a copied image file
is referenced where it is, and pasted image data is stored in the image cache
first. For scripts and tests, `SUDOCODE_CLIPBOARD_IMAGE=<file>` stands in for
the system clipboard, which is then never read: the clipboard holds only the
image in that file, or no image when the file is not one.

Image bytes are validated and preflighted before being sent; a missing or
invalid referenced image produces an error rather than a text-only request.
Repeated references to the same spelling of a path attach it once per prompt.

Agents can inspect images using `Read` (`read_file`). For example, after the
browser skill uses the installed `ai-dev-browser` package to save a screenshot:

```sh
python3 -m ai_dev_browser.tools.page_screenshot --session-id <browser-session-id> --path screenshot.png
```

ask scode to **Read `screenshot.png` and inspect the screenshot**. The screenshot
command's path/size response alone does not give the model the image. Read
returns a short textual receipt plus an image attachment, and the next model
request includes the pixels. The image is stored in the transcript so resume
does not depend on the screenshot file still existing. All outstanding tool
replies are sent before image attachments, including parallel Read calls.

Files are read through the filesystem backend and normal tool permissions.
Image source files are limited to 20 MiB; accepted files use the existing
5 MiB / 8000 px image preflight, which downsamples when necessary. Images do
not use text pagination or tool-output truncation.

Vision-capable models receive image attachments directly. If the model
capabilities table explicitly marks the active model as text-only, image Read
returns a tool error asking the agent to switch to a vision-capable model;
a CLI image prompt fails before making a model request. These paths do not
call a second model or use another account. Unknown model capabilities retain
the existing optimistic policy, so the provider may reject image input.

Regression coverage lives in `pty_image_handling` (CLI references, image Read,
parallel results, errors, text-only model rejection, and resume) and the API transport tests.
With `ai-dev-browser` and Chrome installed, run the browser-to-model-payload test.
Set `SCODE_BROWSER_PYTHON` to the interpreter containing the package if it is
installed in a virtual environment:

```sh
cd rust
cargo test -p rusty-sudocode-cli --test pty_image_handling -- --include-ignored
```

This last test scripts only model replies: scode executes Bash, ai-dev-browser captures
real Chrome pixels, and the test verifies those exact bytes in the next model
request. A live model's visual accuracy is a separate check.

## Non-interactive agent tasks (`-p`, `--print`)

Print mode executes one complete agent turn using the normal project context,
model configuration, skills, MCP servers and permission policy, then exits.
Flags may follow the task; use `--` before task text that begins with `-`.

```sh
scode -p "Inspect this project" --model sonnet
cat task.txt | scode -p --output-format json
cat input.csv | scode -p "Summarize these quotes"
scode -p "Continue the review" --resume SESSION_ID
scode -p "Read the configuration" --output-format stream-json --verbose
scode -p -- "--this is task text"
```

Stdin must contain finite UTF-8 input and reach EOF: the first-byte deadline is
3 seconds, the total input deadline is 30 seconds, and the limit is 16 MiB.
A task argument and stdin are combined with an explicit `<stdin>` section.
With no task and no stdin, print mode reports an error; it never starts a REPL.
For inherited pipes with no producer, redirect stdin from `/dev/null` (Windows:
`NUL`). TTY stdin is never read, including for permission or broad-directory
confirmation. Use `--allow-broad-cwd` explicitly when appropriate.

Output contracts (schema version 1):

- `text`: only the last complete assistant answer on stdout; errors on stderr
  retain the CLI's `[error-kind: ...]` classification.
- `json`: one final `type: result` object, including `subtype`, `is_error`,
  `result`, `session_id`, `duration_ms`, `num_turns`, `model_round_trips`,
  `permission_denials`, and observed current-run `usage`. `num_turns` counts
  user turns (one for a started invocation), whereas `model_round_trips` counts
  provider calls, including those following tool results. Unknown usage/cost
  is omitted; usage never includes earlier resumed turns. Usage includes
  `total_tokens` and `token_breakdown_complete`; `reported_total_tokens` is
  included when the provider supplies an aggregate. When allocation is
  incomplete, the total survives and the breakdown is marked incomplete.
  Missing cost fields stay omitted rather than becoming a zero bill.
  Execution errors include the CLI's machine-readable `kind` alongside `error`.
- `stream-json`: flushed JSON lines: `system` initialization, complete
  `assistant.message.content` (text and tool_use blocks), `user` tool_result
  messages, and one final `result`. Tool inputs are objects; tool results
  reference their call IDs. Assistant IDs are unique across resumed runs.
  This is a documented subset, not the full Claude Agent SDK protocol.

`--verbose` permits diagnostics on stderr. `--include-partial-messages` is
reserved and currently rejected: full tool arguments are not represented as
provider input deltas. Stream output requires `-p`; subcommands and `--compact`
cannot be combined with print mode. Legacy prompt and REPL output is unchanged.

Print mode never grants extra permissions. Requests requiring human approval
are denied immediately and recorded, allowing the agent to recover with an
allowed tool. Questions end the task with `needs_input`, without inventing an
answer. Detached Bash/PowerShell jobs and background agents are refused; agents
must use `run_in_background: false` so their work finishes within the invocation.
Synchronous agents stay synchronous even past the ordinary auto-background
threshold.
On failure or cancellation the engine is closed, with a 10-second cleanup
budget. A stalled stdout consumer has a 30-second write deadline; a broken pipe
cancels the engine. An unwritable pipe cannot receive a final result.

Exit codes: success `0`, execution/startup/output failure `1`, invalid arguments
or input `2`, SIGINT `130`, SIGTERM `143` (Unix). Structured errors use the same
result envelope as success, with `is_error: true` and an error subtype.

## Runtime memory

Performance reports measure peak resident set size (RSS), RSS after the workload,
and growth across turns for the release `scode` process. Relevant PRs use paired
baseline and candidate runs; the daily stress profile adds 30 turns. The
[performance CI](https://github.com/sudoprivacy/sudocode/actions/workflows/render-performance.yml)
retains the raw reports, and the
[measurement guide](../e2e/terminal-resize/README.md#release-performance-gate)
defines the workloads and regression checks.

The [2026-10-09 UTC stress run](https://github.com/sudoprivacy/sudocode/actions/runs/37995377154)
measured **28.27–32.71 MiB peak RSS** across its scenarios, using the median of
seven candidate runs per scenario. Its 30-turn scenario peaked at **29.42 MiB**,
with **1.77 MiB** growth from the first to the last turn. The run used Linux and
a deterministic provider. Scope is one `scode` process; child tools, browsers,
Nexus, and the model server are measured separately when assessing a complete
deployment. Apple/Spark measurements require workloads on that hardware.
RSS includes shared pages; unique memory across several processes requires a
measure such as proportional set size (PSS).

