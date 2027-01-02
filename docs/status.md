# nix3code gaps

These are the remaining gaps in the [design](design.md). Remove each item when it closes.

## Trust and isolation

- **Provider credentials.** Tool subprocesses can still read credentials available
  to the same OS user outside the server home. Isolate provider logins and use
  scoped server operations wherever an agent would otherwise receive a long-lived secret.
- **Linux device keys.** The Linux client stores its signing key in a file. Add
  TPM-backed signing.
- **Persistent approvals.** Define how a persistent grant interacts with OS
  confinement before offering “Always allow” suggestions.

## Working with agents

- **Shell refresh.** Direct execution and shells that skip startup files can
  bypass [mid-turn refresh](daily-driver-review.md#external-review-and-shell-recovery).
- **Admissions.** Progress summaries omit remote workers. After a restart, the
  server can observe an existing attempt but cannot cancel its original child.
  Older Provable attempts expose run IDs only at completion.
- **Cross-host replies.** Reviewer notices work within one server. Once hosts
  can verify a shared domain mapping, test one reply over a connection opened
  by the requester, including reconnects and revocation before delivery.
- **Providers and previews.** The local Barz adapter and HTML/browser previews
  are still missing.

## Fleet management and delivery

- **Fleet approvals.** Evidence covers one host at a time. Define fleet inventory
  in nixos-home and topology in nix3code. Accept peer relationships only from
  user-signed configuration or files agents cannot modify. Let users approve
  changes individually across the fleet.
- **CLI updates.** Maintainers still run the Claude, Antigravity and Codex
  update scripts manually. Automate these updates when Provable supports
  scripted takes.
