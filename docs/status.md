# nix3code: status

[design.md](design.md) is the target design. This page lists only the gaps between it and the
code, grouped by section. Remove an item once the code catches up; this file is meant to
shrink to nothing.

## System topology & crate boundaries

- **Additional providers.** `claude` (`nc-claude`) and `antigravity` (`nc-acp`) are wired;
  `codex` is pinned in `nix/agents/codex/` for the `clis` offer, while its adapter (and a
  future local `barz` adapter) are not built yet.

## Trust, domains & agent isolation

- **Linux TPM device key.** `nc-linux` persists a `0600` software P-256 device key under
  `~/.nix3code/linux-client/device.key` today; TPM-backed hardware signing on Linux is not
  wired yet.
- **Agent CLI auto-wiring for local MCP.** Per-run attenuated Biscuit tokens (`Server::mint_agent_run`)
  and the local authenticated `POST /v1/mcp` JSON-RPC endpoint exist and are verified, while
  automatically handing each spawned agent CLI its run bridge config (`--mcp-config`) is not
  wired yet.

## Daily-driver capabilities

- **Composer extras.** "Always allow" rule suggestions and composer file/image attachments
  are not built yet (`@`-mention file search and `/` slash commands are live).
- **Agent-facing features.** HTML/browser previews, scheduled tasks, and usage meters are not
  built yet (the core MCP tools — `thread_search`, `thread_read`, `thread_set_title`,
  `delegate_task`, and in-memory `request_secret` — are live on `POST /v1/mcp`).

## Packaging & delivery

- **Upstream CLI update automation.** `nix/agents/{claude,antigravity,codex}/update` are run
  manually today; automated upstream takes await scripted-take support in `provable`.
