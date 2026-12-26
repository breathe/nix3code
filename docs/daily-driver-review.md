# Moving the primary development thread to nix3code

Review of `a7042fc`, 23 December 2026. The trial is one real nix3code change,
from a Mac request through review and Provable admission, with the user able
to leave the Mac and return on a phone.

**Start with one host and one project.** Use the native client and a linked
reviewer. Keep T3 available for persistent advisers across projects, long jobs
and handoffs until the following scenarios pass. A new frontend cannot supply
the missing server guarantees.

## What happens to a review request

| Scenario | Current behavior | Consequence |
| --- | --- | --- |
| Ask a new child to review a diff | `delegate_task` creates a linked thread. Its final idle turn triggers a parent message. | Usable today. Give a separate worktree the exact commit or patch to review. |
| Ask an existing Plan reviewer from an Auto thread | A same-project request can go out. A normal message back to Auto exceeds the reviewer's mode. | The primary can read the answer manually. There is no durable subscription for that specific answer. |
| Ask the Provable maintainer from nix-code | Same-domain reading is allowed. Sending requires the recipient's roots to be contained in the caller's. Sibling checkouts normally fail this check. | Adding both directories to the primary can enable the outbound request but leaves the reverse direction blocked. Do not broaden both agents' filesystem access just to enable replies. |
| Come back the next day | Each live session keeps its MCP credentials in `<home>/mcp-runs/<run-id>/creds.json` (mounted as a per-run read-only directory), rotates its 24-hour grant before expiry and synchronously on reused turns (e.g. after sleep), re-reads credentials on each bridge call, revokes superseded tokens after a brief grace window, and refuses renewal if the thread is archived or its domain authority changes. | Covered by `mcp_bridge_renews_expiring_credentials_revokes_old_tokens_and_refuses_revoked_authority` (`crates/server/tests/mcp.rs`). |
| Check from a phone | The shared core reconnects. SwiftUI groups waiting threads and renders request cards. | A foreground user can act. There is no background alert path to summon an absent user. |

See [messaging policy and delegation](../crates/server/src/engine/agent_tools.rs),
[bridge lifetime](../crates/server/src/listener.rs),
[client hub](../crates/client/src/hub.rs) and [sidebar](../apple/Nix3Code/RootView.swift).

## First milestone — deliver each requested answer once

1. **Make queued delivery durable.** The [engine](../crates/server/src/engine/agent_tools.rs)
   sends first and [writes a receipt](../crates/store/src/lib.rs) afterward. A crash
   between those steps can duplicate work on retry. Persist the message and receipt
   together before notifying the queue. Keep the distinction between a durably queued
   message and a provider accepting a live steer.
2. **Make completion recoverable.** The [turn-end worker](../crates/server/src/engine/mod.rs)
   notifies the parent after checkpointing. Recovery continues interrupted turns
   and drains queues, but does not reconstruct a missed notice for a finished child.
   Persist pending delivery with the terminal event. Identify it by the original
   request, recipient and completed turn. Reconcile on startup, including cancellation
   and a busy parent. A blocked delivery must remain visible.
3. **Reuse the return path with a persistent reviewer.** For an already permitted
   request, let the caller ask for the corresponding result once. A server-stamped
   response conveys the reviewer's text, never user approval. It must not permit an
   arbitrary follow-up command, bypass the caller's reviewer, or start a new
   conversation. Preserve normal send bounds and loop limits. Treat initiating
   conversations across disjoint roots or machines as a separate policy decision.
4. **Expose the relationship in the shared client.** Show the reviewer, which turn
   it is reviewing, pending requests, and a link back to the primary. A parent with
   a pending review should be distinguishable from a finished task. Keep SwiftUI and
   Iced projections of the same state.

T3 comparison points in the sibling checkout are
`apps/server/src/orchestration-v2/Orchestrator.receipt-race.test.ts`,
`ProviderContinuationService.test.ts` and `apps/server/src/mcp/OrchestratorMcpService.ts`.
The useful behaviors are retry coalescing, tracked completion delivery and waiting
until delegated work settles. Keep nix3code's existing event store and trust model.

## Leave a build running

The [MCP bridge](../crates/server/src/mcp/bridge.rs) dispatches requests
concurrently (bounded, preserving JSON-RPC request IDs on errors) so a blocking
approval or `request_secret` does not stall status checks or reads on the same
bridge. [Admissions](../crates/server/src/admissions.rs) return a task receipt
after launch. In a live trial, request status on that bridge while the build
runs, then restart the server and compare the result with the named Provable
attempt. Check that a cancellation racing publication reports what actually
landed. Proving remains synchronous.

## Trial and exit criteria

- On the Mac, start a primary and request a review. Retry the request concurrently,
  interrupt the server between queue commit and acknowledgement, then restart.
  Expect one queued item and the original receipt.
- Stop the server after the child finishes but before notification. Restart with
  the parent busy. Expect one attributable result for the requested turn, no
  interruption, and no stale summary from a later turn.
- Repeat with an existing, more restricted reviewer. Check that an unsolicited
  message in the reverse direction is still refused. Exercise denial, revocation,
  cancellation and loop limits.
- Open the same thread on iPhone, background the app during a pending approval,
  return and answer once. Verify that a second client sees it resolved. Separately
  test notification delivery while suspended before relying on unattended alerts.
- Run the approved change through admission. Disconnect and restart during the
  wait. Confirm the exact revision and one terminal outcome. Repeat an authenticated
  multi-turn review with each provider and record the native approval behavior.

## T3 frontend decision

Revisit a time-boxed adapter only if the server trial passes and the main source of
friction is still native UI ergonomics. Test the sidebar, one transcript, streaming,
an approval and reconnect through `nc-client::Hub`. Keep the adapter in the T3 fork.
Its web connection runtime wires separate shell snapshots, history and RPC commands,
so changing a WebSocket URL alone will not work. Stop if the spike needs a second
event store, provider runner, approval system or authentication path.

## Verification boundary

The local review ran 63 passing tests across `nc-client` and the server's
`engine`, `mcp`, `wire`, `terminals` and `provable_ops` suites. They include
concurrent sends, retry after a completed receipt, client reconnection and linked
child completion. The crash windows above are code-review findings. The end-to-end
trial, phone suspension, authenticated three-provider pass and T3 adapter were
not executed in this review.

## Follow-up to the review

The first two findings now have regression coverage in the
[store](../crates/store/tests/store.rs) and [engine](../crates/server/tests/engine.rs).
A receipt commits with its message or turn. Promotion checks the pending head and
removes it in the turn transaction. The child’s last turn and eligible parent
notification commit together, including an interruption at the restart limit.
Startup drains the existing queue. No historical turns are replayed as new notices.

A receipt confirms that the server recorded the request. Provider execution can
still fail or be interrupted. Recovery can itself stop between recording an
interruption and starting its continuation. Cancellation suppression, hop counts
and rate limits remain in memory. A notice blocked by a limit is logged and the
result remains available through `task_status`. The [authenticated MCP test](../crates/server/tests/mcp.rs)
now covers a requested Plan reply to an Auto caller, denial of unsolicited reverse
messages and refusal of read-only and send-only tokens. The engine test checks
that a restarted reviewer returns only the resumed result. The [two-client test](../crates/client/tests/client.rs)
checks the same sidebar links on a live connection and a fresh subscription.
The [Iced simulator](../crates/linux/tests/headless.rs) exercises navigation
in both directions. The live end-to-end trial remains open.

## First live review, 24 December 2026

A temporary nc-client device enrolled on the Mac over the ordinary owner approval
path. It started a Plan review with the signed-in Claude account under Seatbelt,
received the answer through the thread subscription and was revoked. The reviewer
found that inline Provable calls could block interrupts and that failed polls
could leave stale rows. Refreshes now run outside the connection loop and failed
reads clear the rows. A signed-client fixture checks reconnection, request
deduplication and separation of watched and unrelated threads.

The device received full owner rights. A recurring external reviewer needs a
narrower grant for sending and reading one designated thread, with explicit
provenance for the external agent. Keep the approval path independent of it.
A real phone handoff, production restart and multi-provider trial remain open.

## External review and shell recovery

The [external connector](external-agent.md) now provides a scoped alternative to
enrolling a temporary owner device. Exercise the next live review through it.

The first Claude review used the server-resolved environment. No Claude hook
configuration or hook events were evident. This does not establish how another
account or checkout behaves. The server reobserves the shell at turn boundaries.

For flake sessions with a bridge, the server also installs a read-only startup
file for new noninteractive Bash and Zsh commands. It asks the host for the
thread checkout's shell over the signed bridge. Provable checks tracked inputs
on every request. Stage new declaration files so Git includes them. The command
can inspect `PROVABLE_SHELL` to identify the selected shell.

A failed refresh prints a bounded diagnostic and skips the command with status
125. Retry normally, even if no file changed. To use the last successful shell
for one command, put the marker on its own first line, for example

```sh
# nc-last
git diff -- flake.nix
```

Repeat the marker for each repair attempt, as often as needed.
Provable remembers shells for Git checkouts. With no remembered shell, use the provider's
file editor. Nested processes inherit their parent's selection. Open terminals
and running processes never switch shells.

The [bridge test](../crates/server/tests/mcp.rs) exercises real Bash and Zsh with
a simulated evaluator. A local trial with real Nix added jq, broke the declaration,
repaired it in the previous shell and verified the next command used the repair.
A live Claude trial exposed its shell snapshot wrapper hiding the marker.
With the wrapper recognized, Claude used the same remembered shell twice in
one turn, with an intentionally broken edit between attempts. The next ordinary
command saw the repaired declaration. Codex restored its old shell snapshot
after startup, so managed shells disable that feature. Live macOS trials with
Claude, Codex and Antigravity all observed the new declaration, blocked both
broken versions, used the previous shell twice and saw the repaired version.
These trials used disposable Git repositories with the real pinned CLIs and
approved only the expected probe commands.

Direct exec, shells that skip startup files,
and harnesses that strip startup variables or restore a snapshot can miss this
boundary. A wrapper that prepends text can also hide the repair marker.

### Checking a provider upgrade

Run `provable shell -- scripts/test-shell-refresh local` to exercise the
authenticated bridge with Bash, the pinned Nix inputs and real Provable in
a disposable checkout. Only the agent is simulated. Two deliberately broken
declarations should produce diagnostics and exit 125. The test checks the
order of successful commands and failed evaluations independently of model
output, including a first repair that leaves the declaration broken.

Replace `local` with `claude`, `codex` or `antigravity` in an interactive
terminal to test a pinned CLI under required confinement. Each run needs a
fresh sign-in and uses one model turn. The script removes its temporary home
on exit. It does not revoke the provider session. A model that skips a step
or requests an unexpected approval can fail the trial.

Set `NIX3CODE_TEST_REFRESH=1` when running a provider's `nix/agents/*/update`
to run its live trial after the manifest changes. A failure leaves the updated
manifest available for inspection. The default update path stays noninteractive.
