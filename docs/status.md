# nix3code: status

[design.md](design.md) is the target design. This page lists only the gaps between it and the
code, grouped by section. Remove an item once the code catches up; this file is meant to
shrink to nothing.

## System topology & crate boundaries

- **Additional providers.** `claude` (`nc-claude`), `antigravity` (`nc-acp`), and `codex`
  (`nc-codex`) are wired; a future local `barz` adapter is not built yet.

## Trust, domains & agent isolation

- **Linux TPM device key.** `nc-linux` persists a `0600` software P-256 device key under
  `~/.nix3code/linux-client/device.key` today; TPM-backed hardware signing on Linux is not
  wired yet.

## Daily-driver capabilities

- **Composer extras.** "Always allow" rule suggestions and composer file/image attachments
  are not built yet (`@`-mention file search and `/` slash commands are live).
- **Agent orchestration & MCP.** `thread_search`, raw `thread_read`, `thread_set_title`,
  unlinked `delegate_task`, and in-memory `request_secret` are live on `POST /v1/mcp`. Still
  missing: `thread_send` (with `auto`/`queue`/`steer` and `client_request_id`), `parent_thread_id`
  + cross-provider delegation + reactive completion wakeup, `task_status` / `task_cancel`,
  compact `thread_read` (`messages` vs. `activity`) / `thread_list`, explicit `User | Agent`
  sender provenance in protocol/store/UI, and HTML/browser previews, scheduled tasks, and usage
  meters.
- **Declarative fleets & evidence panels.** Fleet reconciliation (`~/.nix3code/fleets/*.json`
  with `nc-trust` peer-edge scoping), the `nc-client` Fleet Overview UI, and declarative
  Evidence Panels (`PanelView` fed by `provable show --json`) are not built yet.

## Packaging & delivery

- **Upstream CLI update automation.** `nix/agents/{claude,antigravity,codex}/update` are run
  manually today; automated upstream takes await scripted-take support in `provable`.
