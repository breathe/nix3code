# nix3code: status

[design.md](design.md) is the target design. This page lists only the gaps between it and the
code, grouped by section. Remove an item once the code catches up; this file is meant to
shrink to nothing.

## System topology & crate boundaries

- **Multi-host aggregation & view models still live in `nc-ffi`.** `Host`, multi-host
  `ShellView`/`ThreadView` assembly, tool summaries, and catalog lookups sit in
  `crates/ffi/src/lib.rs` instead of `crates/client`. Moving them into `nc-client` will make
  `nc-ffi` a thin UniFFI wrapper and let the Linux GPUI client share them directly.
- **Linux GPUI client does not exist yet.** Only macOS and iOS (SwiftUI) exist today.
- **Additional providers.** `claude` (`nc-claude`) and `antigravity` (`nc-acp`) are wired;
  `codex` is pinned in `nix/agents/codex/` for the `clis` offer, while its adapter (and a
  future local `barz` adapter) are not built yet.

## Trust, domains & agent isolation

- **Attenuated per-run agent tokens & local MCP server are not built.** Device tokens work
  end-to-end, and domain authorities isolate child environments via `provable-trust`, but
  per-run attenuated Biscuit tokens for agent-to-server calls (`delegate_task`,
  `request_secret`, thread reads) do not exist yet.

## Durability, worktrees & turn checkpoints

- **Checkpoint rollback is not built.** Per-turn `before`/`after` snapshots and `turn.diff`
  work, but restoring a working tree to a prior turn's checkpoint (and truncating/recording
  the rollback cleanly) is not implemented.
- **Worktree & checkpoint cleanup is not built.** Deleting/archiving a thread does not yet
  remove its git worktree or prune `refs/nix3code/checkpoints/<thread>/*`.

## Daily-driver capabilities

- **Thread lifecycle.** Archiving, pinning, renaming, and deleting threads are not built.
- **Richer turn interaction.** Permission/interaction modes (e.g. auto-accept edits, plan
  mode), `AskUserQuestion` / structured choice cards, "always allow" rule suggestions, live
  steering of a running turn, editing/reordering queued messages, and composer attachments /
  `@`-mentions / `/` commands are not built.
- **Error classification & notices.** Auth expiry hints, rate-limit notices, and overload
  classification are not modeled yet.
- **Workspace tools.** Interactive PTY terminals and workspace file search/read endpoints are
  not built.
- **Agent-facing features.** Local MCP server, child threads (`delegate_task`),
  `request_secret`, thread search, automatic titles, HTML/browser previews, scheduled tasks,
  and usage meters are not built.

## Native UI & testing

- **SwiftUI views are coupled to `AppModel` and lack `#Preview` storyboards.** Views read
  `@Environment(AppModel.self)` directly instead of taking plain view values + action closures,
  making pure offline previews harder.
- **Forced scroll-to-bottom on streaming.** `ThreadView` currently scrolls to bottom on updates
  even when the user has scrolled up to read earlier output.
- **Property-based testing is not yet used.** Core state machines (`nc-protocol` fold vs
  `nc-store` SQLite parity, `nc-trust` Biscuit attenuation/policy invariants, `nc-client`
  markdown/diff parsers, and `nc-claude`/`nc-acp` wire normalizers) currently rely on
  hand-written example tests rather than `proptest` suites.

## Packaging & delivery

- **Upstream CLI update automation.** `nix/agents/{claude,antigravity,codex}/update` are run
  manually today; automated upstream takes await scripted-take support in `provable`.
