# nix3code: status

[design.md](design.md) is the target design. This page lists only the gaps between it and the
code, grouped by section. Remove an item once the code catches up; this file is meant to
shrink to nothing.

## System topology & crate boundaries

- **Linux GPUI client does not exist yet.** Only macOS and iOS (SwiftUI) exist today.
- **Additional providers.** `claude` (`nc-claude`) and `antigravity` (`nc-acp`) are wired;
  `codex` is pinned in `nix/agents/codex/` for the `clis` offer, while its adapter (and a
  future local `barz` adapter) are not built yet.

## Trust, domains & agent isolation

- **Attenuated per-run agent tokens & local MCP server are not built.** Device tokens work
  end-to-end, and domain authorities isolate child environments via `provable-trust`, but
  per-run attenuated Biscuit tokens for agent-to-server calls (`delegate_task`,
  `request_secret`, thread reads) do not exist yet.

## Daily-driver capabilities

- **Composer extras.** "Always allow" rule suggestions, composer file/image attachments, and
  `/` slash commands are not built yet.
- **Interactive PTY terminals.** Per-thread/project PTY terminals are not built yet.
- **Agent-facing features.** Local MCP server, child threads (`delegate_task`),
  `request_secret`, thread search, automatic titles, HTML/browser previews, scheduled tasks,
  and usage meters are not built.

## Packaging & delivery

- **Upstream CLI update automation.** `nix/agents/{claude,antigravity,codex}/update` are run
  manually today; automated upstream takes await scripted-take support in `provable`.
