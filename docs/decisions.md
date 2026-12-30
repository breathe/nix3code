# Decisions

Settled choices and their reasons. The direction and phasing plan are in the T3 Code fork:
`../t3code/docs/fork/rewrite-direction.md` and `phasing.md`. Phase 0 evidence is in each
`spikes/*/README.md`.

## Toolchain

- Rust follows Provable’s shared toolchain. Darwin adds the device and simulator iOS targets. The
  Rust build runs outside Xcode (`nix develop -c <build script>`); Xcode only links a prebuilt
  XCFramework, so a Swift edit never rebuilds Rust. Generated Swift bindings are not committed.
- The XCFramework is recreated only when headers change; otherwise only the `.a` files are
  replaced, so Swift doesn't recompile everything.
- No Swift hot-reload tool for now: a Swift-only rebuild takes about 1.5 s.

## FFI

- Event streams cross the FFI as pull objects with `async next()`. Foreign (Swift-implemented)
  traits are only for platform services Rust calls, such as the Secure Enclave signer.
- The core owns its own tokio runtime.
- One `Core` object, a `DeviceSigner` trait (Swift, over the Secure Enclave key), and a
  `Changes` pull stream. The app re-reads a view (shell, thread, connection) when told it
  changed; changes are coalesced to at most one per view per 33 ms. Views carry presentation
  decided in Rust (tool summaries, result text, turn notes), so Swift only draws.
- `scripts/build-apple` builds only the macOS slice unless asked (see iPhone); the iOS targets are in the
  flake for phase 3. The client's state (server, token) lives in the app's data directory next
  to the Secure Enclave key blob.

## Trust

- Root and block keys are Ed25519; device keys are P-256 (the only curve the Secure Enclave
  supports). Verifiers accept high-S signatures, which the Secure Enclave produces.
- The server-issued block names the user, the device key and the rights. Narrower tokens only add
  checks. Each request signature covers the last block's revocation id, so a signature made
  under a narrow token can't be replayed with a wider one.
- Tailscale peer identity comes from the system daemon's LocalAPI `whois`; on macOS the server
  runs as the user, outside the App Sandbox, as a launchd user agent. Authorize tagged nodes by
  node stable ID and tags, user-owned nodes by login.
- Tagged nodes get their own service tokens; they can't present a user's token.
- Tokens are not bound to a Tailscale node (it breaks on re-registration); the device key is
  the binding.
- Agents running on the server get tokens bound to a key the server holds, narrowed to their
  run and tools.
- On Apple, the Secure Enclave key is stored as its `dataRepresentation` blob in the app's data
  directory (after-first-unlock) until the app is team-signed and can use the keychain.
- Over WebSocket, the upgrade and each client→server command are signed, not streamed frames.

## Claude Code

- The adapter speaks the `claude` CLI's stream-json control protocol directly: one process per
  session, tolerant parsing, `is_error` checked on every `result`.
- nix3code's tools reach Claude as an SDK-type MCP server over the control channel; no extra
  process.
- The `claude` version is pinned in Nix; a version mismatch warns. Fixtures are re-recorded with
  cheap Haiku scenarios on every bump. The spike transcripts are the first fixtures.
- The CLI starts turns by itself: when a command the model left running finishes after the
  turn ended, it sends `task_notification` and runs a turn to tell the model. The server gives
  any provider work that arrives with no turn running a turn of its own, recorded with what
  prompted it (`origin`), so it is shown and the thread counts as running.

## Agent CLIs

- nix3code packages every agent CLI it runs (`claude` now; `codex` and Antigravity with their
  adapters). Each lives in `nix/agents/<name>/`: a pinned release manifest, a `package.nix`, and
  an `update` script that pins the latest (or a given) release. They are flake packages, so
  they install with `nix profile install` or home-manager, and they are in the dev shell.
- The server runs the agent binary by the absolute store path it was built with, never a
  `PATH` lookup, so a user's own install is never picked up by accident.
- Kept current by `scripts/bump-claude [version]`: it bumps the pin, re-records the fixtures
  with the `recorder` account, runs `nix flake check`, and commits only when it passes;
  otherwise the drift is left in the working tree to read and fix.

## Provider accounts

- nix3code owns every provider login and never uses the global one (`~/.claude`, `~/.codex`,
  …). A **provider account** is a record (id, provider, label) with its own config directory
  under nix3code's home, passed to the child (`CLAUDE_CONFIG_DIR`, `CODEX_HOME`, or the ACP
  agent's equivalent). Credentials, sessions and settings for that login live only there.
- A thread is bound to one account when it starts. Resuming a provider session needs the same
  account (sessions are stored in its config directory), so moving a thread to another account
  is a provider switch with context handoff, not a resume.
- Sign-in runs the provider's own login inside that account's directory, with the URL or device
  code shown in whichever client started it.
  For Claude the server runs `claude auth login` in the directory (it needs no terminal),
  hands the page it prints to the app, and writes the code that page ends with to its stdin.
  `open` and `xdg-open` resolve to no-ops on that process's PATH, so no browser opens on the
  server: the page opens on the device in the user's hand. Whether a login is signed in comes
  from `claude auth status --json`, asked when a login is added, after a sign-in and at
  start, and recorded as an event when it changes, so every client shows it.
- The account directory starts empty: none of the user's global agents, skills, plugins or hooks
  load. Anything shared is opted into per account.
- Accounts are a resource in the trust model: tokens carry the accounts they may use, and an
  agent run's token is narrowed to its thread's account.
- Claude Code on macOS (verified with 2.1.331, including a real sign-in): with `CLAUDE_CONFIG_DIR` set, credentials are a
  login-keychain item per directory, service `Claude Code-credentials-<first 8 hex of
  sha256(dir)>`, account `$USER`; a `.credentials.json` in the directory is the plaintext
  fallback leg. The hash is over the exact string: `/tmp/x`, `/private/tmp/x` and `/private/tmp/x/`
  are three different logins. So nix3code passes one canonical absolute path per account, always
  the same, and removing an account runs `claude auth logout` in it before deleting the
  directory. Sessions live in `<dir>/projects`. A fresh directory reports `loggedIn: false` even
  when the global login exists. On Linux the file is read (verified on `max-framework`).
- Still to verify: each ACP agent's override (phase 2).


## Authorization domains

- A **domain** ties together what belongs to one party (the user's own work, an employer):
  its provider logins, the directories its work lives in, and the credentials its agents
  run with. It is a record on a server (name, directory roots, ambient or not); a login
  belongs to at most one domain.
- A thread's domain is its directory's: the domain with the deepest root that holds it. A
  login runs only in directories of its own domain, and a login in no domain only in
  directories in none. Every directory of a thread must agree. This is checked when a
  thread is made and again at every turn, so moving a login or a root takes effect at once.
- A domain selects named authorities from the same machine catalogue that Provable uses.
  `PROVABLE_AUTHORITIES` takes precedence over `authorities` in Provable's machine.json.
  The server uses `provable-trust` for routes, chain checks, acquisition and environment
  filtering. Biscuit attenuation remains in nix3code. Sharing the catalogue requires no
  change to token formats or the location of either implementation.
- Check the tool family and owning domain against the loaded catalogue before inspecting
  a credential source. Git, SSH, AWS and Kubernetes take files. GitHub, gcloud and Docker
  take directories. Sealed and vault routes produce a file. Hardware signers stay on the
  host. The settings check and session launch apply the same eligibility rules.
- Agents and terminals start with Provable's known credential families removed or pointed
  away from personal configuration. An unassigned project receives no authorities. A named
  domain adds only the credentials it requested and the machine can supply. For example,
  a project that needs a Git identity can configure it locally or through its domain.
- These rules govern the initial environment. Shell startup scripts can load other
  configuration, and tools running as the same user may read credentials outside the
  protected server home. A bare `ssh` can still consult `~/.ssh`.
- Which authorities a session was given is logged by name and chain; it is not yet an
  event in the thread's record.
- `nix3code domains` lists each domain with whether the machine has its authorities;
  `nix3code domain run <name> -- <command>` runs a command as its agents would.
- Tokens do not carry a domain yet: a device that may start threads may start them in any
  domain. `account.assign`, `domain.set` and `domain.check` are operations like any other.
- A tailnet is not part of a domain. A server is in one tailnet; another party's work on
  another party's network is another server, which the apps already show beside this one.

## Phase 1

- Crates: `protocol`, `trust`, `store`, `claude`, `server` (the `nix3code` binary, with
  orchestration as a module until Codex arrives), `client` + `ffi`. Home is `~/.nix3code`.
- On macOS the server is a launchd user agent (`dev.nix3code.server`), running as the user
  outside the App Sandbox; in development it runs in the foreground with the agent stopped.
- Install: the flake's `nix3code` package is the server binary with the pinned `claude`'s store
  path compiled in (no wrapper, so the binary launchd runs is the one that knows its agent).
  `nix3code service install` writes the launchd plist pointing at that binary, starts it, and
  is run again after an upgrade; `service uninstall` removes it and keeps the state. Logs go to
  `~/.nix3code/logs/server.log`. Linux gets a systemd unit when a Linux server is set up for
  real.
- Wire: one WebSocket on the tailnet, JSON frames. The upgrade and every client→server command
  are signed; commands carry their body as a string so the signature covers the exact bytes.
  Clients subscribe to `shell` and `thread <id> after <seq>` and get a snapshot then ordered
  events; text deltas are ephemeral frames, persisted in batches.
- Projections are the source of truth for recovery; no effect outbox yet.
- Restart mid-turn: the turn is marked interrupted, the Claude session is resumed and sent a
  continuation prompt, capped at 3 continuations in 5 minutes. A pending approval expires and
  the model asks again. If the resume fails (the CLI never saved the session: "No conversation
  found", exit without answering `initialize`), a new session starts under the same id.
  Streamed text reaches the log in 100 ms batches, so a crash loses at most the last batch;
  the CLI doesn't keep a cut-short reply either, so the continuation redoes that part. Keeping `claude` alive across server restarts (a per-session holder
  process) is deferred.
- An owner's enrolled device holds `right("*")`: every operation the server has, including
  ones added after it enrolled, so a new operation never forces a device to enroll again.
  Narrowing is still by appended checks, and operations the server doesn't know are refused
  before the policy runs.
- Enrollment: a device whose Tailscale login matches the server node's owner shows a short code;
  it is enrolled once `nix3code devices approve <code>` runs on the server host (a local write
  to the store, not a network auth path). Tagged nodes can't enroll as users. Enrollment runs on
  the same WebSocket: without a token, the upgrade checks only the device's proof and that the
  peer is the owner, and the connection may send only `enroll.start` and `enroll.poll`.
- The owner is the login of the server node's own Tailscale user (LocalAPI `status`), and the
  server binds only that node's tailnet IPv4 (port 7341). Request signatures made before the
  server started are refused, since the replay memory doesn't survive a restart.
- Subscribers get logged events and streamed deltas on one ordered channel, so a client never
  sees a turn end before the text that preceded it.
- Identity in this tailnet: the user's devices sign in as the user (an Apple private-relay
  login); servers like `max-framework` join as `tag:server` through the Google
  workload-identity installer in `nixos-home/infra/tailscale`. The policy there lets members
  reach everything and lets tagged servers reach nothing, which is all nix3code needs: clients
  connect in, the server only answers, and whois goes to the local daemon. A later
  server-to-server feature would add one narrow grant.
- A tagged server has no Tailscale user of its own (LocalAPI says `tagged-devices`), so it is
  given its owner once with `nix3code serve --owner <login>`, kept in `<home>/owner`; a
  different `--owner` later is refused. Verified with the server on `max-framework` and the
  Mac enrolling over the tailnet.
- A thread's own agent archiving or settling its thread takes effect when its turn ends. T3 Code
  defers settle this way but not archive, which kills the agent mid-call.

## Messages during a turn

- A message sent while a turn runs is queued on the server (`MessageQueued`), shown as waiting,
  and can be withdrawn. When the thread goes idle, however the turn ended, the oldest queued
  message starts the next turn. So stopping a turn moves on to what was queued: to stop
  everything, withdraw the queued messages first.
- A turn cut short by a restart is continued first; the queue follows. Reordering, editing in
  place and steering into the running turn are not built.

## Starting a thread

- A thread starts from three choices and a message: **where** (a host, a directory on it, and
  optionally more directories passed as `--add-dir`), **who** (a login) and **which model**.
  One operation, `thread.start`, does it: the directory becomes a project if it isn't one, and
  the title is the message's first line.
- A **login** is a provider and a name of the user's choosing, shown as `Claude (work)`. Names
  are unique per provider; there can be any number.
- The server tells clients what it can run (`catalog`): each provider and the models its
  pinned CLI listed when the fixtures were recorded, so the list follows the pin.
- Directories are chosen by browsing the server (`fs.list`), since they live there, not on the
  device. Recent projects are offered first.
- A host is one server: every machine that runs agents runs its own, with its own log, logins
  and agent processes. A device enrolls with each host separately; the client core keeps one
  connection per host and shows them as one set of views, each thread, login and project
  carrying its host. Servers never talk to each other, and there is no coordinator. A server
  names itself with `NIX3CODE_HOST_NAME`, or the machine's host name.
- Forgetting a host is local: the device drops its connection and token. The server keeps
  listing the device until `nix3code devices revoke`.

## Worktrees and turn diffs

- A thread can run in a **worktree** of its own (`thread.start` with `worktree`): `git worktree
  add -b nix3code/<title-slug>-<6 hex>` from what the directory's repository has checked out,
  under `<home>/worktrees/<repository>/`. The agent works at the chosen directory's place in
  it; the project, its domain and its main checkout stay as they were. Worktrees are not yet
  removed: that comes with archiving.
- Every turn is **snapshotted** before it starts and after it ends, as commits on hidden refs
  (`refs/nix3code/checkpoints/<thread>/<turn>/{before,after}`), never a branch. A snapshot is
  built in a copy of the checkout's index (`git add --all`, `write-tree`, `commit-tree`), so
  the user's index, branch and stash are never touched, and only files changed since the
  index was written are read again. Untracked files are in it; ignored ones are not.
- What a turn changed is `before` to `after`, so a change made between turns is no turn's.
  The files, with lines added and removed, are recorded when the turn ends
  (`TurnCheckpointed`); the patch is read when asked (`turn.diff`), from the project's
  checkout, which holds every snapshot, a worktree's too. A turn whose start was not
  snapshotted (a restart since, or one the agent started itself) is measured from the turn
  before's `after`.
- The next queued message starts only once the ended turn is snapshotted, so its changes
  are not counted twice.
- A directory in no git repository has no snapshots and no diffs. Only the thread's working
  directory is snapshotted, not its extra directories.
- `git` is pinned (`gitMinimal`) and compiled into the server like `claude`, never found on
  `PATH`; `NIX3CODE_GIT` names another in the dev shell.
- Rollback restores the whole checkout. Before each attempt the server saves tracked and
  non-ignored untracked work under `refs/nix3code/checkpoints/<thread>/<turn>/pre-rollback/<uuid>`.
  If saving fails, rollback stops. Find recovery refs with
  `git for-each-ref --sort=-committerdate refs/nix3code/checkpoints | grep /pre-rollback/`
  and recover a file with `git restore --source=<ref> --worktree -- <path>`.
  Old snapshots are retained.

## Looking at the app

- `scripts/render-app` draws every screen to `apple/build/renders/` against
  `examples/fixture`: a server with the fake `claude` and canned threads in each state. The app
  draws its own window into the file (`NIX3CODE_SNAPSHOT`), so it needs no permissions and
  works with the screen locked. The sidebar's rows go to a second file, because the sidebar's
  glass doesn't draw into a bitmap; popovers and menus aren't captured.

## provable

- The server package copies the server unchanged and pins the Provable CLI
  with an absolute link at `libexec/provable`. The service installer and MCP bridge
  reuse the executable path, so the server must resolve to the final package.
  An explicit absolute `NIX3CODE_PROVABLE` still wins. A missing packaged pin
  is an error. Development binaries can run without Provable. A CLI-only update
  changes the package while retaining `packages.<system>.nix3code.unwrapped`.
  Linking the agent from that output keeps it in the deployed closure across
  garbage collection. Changes to the Rust toolchain or the `provable-trust`
  crate still require compilation.
- The flake declares its checks for provable (`../provable`): `fmt`, `clippy`, `compile`, one
  `tests.<binary>` per test binary, and on the Mac `core` (the Rust client core and its Swift
  bindings) and `app` (Xcode builds the Mac app around `core`; a host check, since Xcode is
  outside Nix). `nix develop -c provable prove` runs what changed; `provable admit --only-judge main`
  judges a commit from those passes. `nix flake check` stays, and is what Linux runs.
- The `main` target's channel offers `app` on the Mac: the built `Nix3Code.app`, published to
  `refs/provable/channel/main` when the gate admits a commit, for a home configuration to
  follow.
- It also offers `ios`, the iPhone app, built by the checks `core-ios` and `ios` (both host
  checks: Xcode compiles the C for iOS and signs). It is signed for development by the team
  named in `~/.nix3code/team`, which stays out of the repository; the check fails if the
  build was signed by any other team. Its profile holds every phone registered with that
  team. Its build number is derived from what it is built of, so the home configuration
  that puts it on the phones can tell which build each has.
- The server is offered on the Mac as a build (`server`): `provable prove --builds` builds the
  `nix3code` package, pushes it with its closure (the pinned `claude`, its wrapper's tools)
  to a binary cache and signs it, and the gate admits a commit only when the cache holds it.
  The cache and the signing key belong to the machine, so each machine's
  `~/.config/provable/machine.json` names the binary cache and authority routes; the flake
  declares only the public keys of the machines that build. Linux is not offered yet: provable
  admits an offer only for the gating machine's system.
- Built servers live in the tailnet's private binary cache (an S3 store on max-framework).
  provable reaches it only as the authorities the flake names (`readAuthority`,
  `writeAuthority`); each machine holds its own credentials file for them, named by the dev
  shell. The Mac and max-framework each build the server for their own system
  (`nix develop -c provable prove --builds`) and sign it with their own key; the gate, on the Mac,
  asks the cache for both.
- max-framework follows the channel too: its own configuration installs each admitted
  Linux server from the cache and restarts the service once no turn is running
  (`modules/services/nix3code-server.nix` in the home repository).
- The channel is signed. The `main` target lists the keys allowed to move it
  (`channelKeys`), the gate signs each channel commit as the authority `this-machine`,
  and a follower pins the same key, so it follows only what this gate admitted. On the Mac
  that gates, the authority is a key its Secure Enclave holds: it signs and is never read,
  and what is on disk is a handle no other machine can use.
  `nix develop -c provable admit main` checks, builds and gates HEAD in one step.
- The gate pushes the channel to `origin` (`channelRemote`), a private repository on
  GitHub, so a machine other than the one that gated can follow it. Followers fetch it with
  the SSH key they already hold.
- `nix3code turns` says how many turns are running and exits 75 when any is, reading the
  database without migrating it. What installs a new server asks the new build first, so a
  restart never ends a turn.
- provable is a private repository, so the input is `git+ssh`: the Mac and max-framework each
  fetch it with the SSH key they already hold for GitHub, and both dev shells have the
  command. No deploy key or token was added for it.
- Tests find their recorded sessions through `CARGO_MANIFEST_DIR` read when they run, since a
  check runs a test binary somewhere other than where it was built.

## iPhone

- One Xcode target builds for the Mac, the iPhone and the simulator; the same views run on
  all three. What differs sits in `Platform.swift`, and the layout follows the width: a split
  view where there is room, a list that pushes the open thread on a phone.
- `scripts/build-apple debug ios` adds the iPhone and simulator slices of the core; once
  present they are kept up to date, so a Mac-only checkout never builds them.
- The simulator has no Secure Enclave. A software key stands in, compiled only for the
  simulator, so no build that can run on a device contains it.
- `scripts/render-ios` screenshots the app in a headless simulator of its own
  (`nix3code-render`) against the fixture servers, like `scripts/render-app` for the Mac.
- `scripts/test-ios` runs a UI test (`apple/Nix3CodeUITests`) in that simulator: it taps
  through the list, an approval, the new-thread screen with its menus, folder browser and
  sheets, sends a message and forgets a host, saving a screenshot at each step. This is how
  interaction is checked without a person, and without the Mac's screen being unlocked.
- `scripts/run-ios` builds for a connected iPhone, installs and launches. The team id comes
  from the untracked `apple/.team`; Xcode manages the profile. Signing reads Xcode's account
  token from the keychain, which only works while the Mac is unlocked.

## Checked against T3 Code's tests (phase 1)

T3 Code's tests for the Claude adapter, run lifecycle, approvals and restart recovery were swept
for required behaviour (`apps/server/src/orchestration-v2/`, mainly `ClaudeAdapterV2.test.ts`,
`RestartContinuation.test.ts`, `ProviderRuntimeRecoveryService.test.ts`).

- **Matched:** an `is_error` result fails the turn whatever its subtype; a process exit mid-turn
  fails it; a withdrawn approval is closed before the turn ends; a resume the CLI can't find
  falls back to a new session; the continuation prompt and the 3-in-5-minutes chain cap; an
  interrupt Claude never answers is ended after a grace period (10 s) by killing the session;
  empty thinking blocks are never shown; a graceful shutdown doesn't count toward the cap.
- **Different on purpose:** T3 Code blocks a continuation when an approval was pending on the
  cut turn; nix3code continues and lets the model ask again (chosen at the start of phase 1).
- **Deferred:** error classification (auth expiry with a `claude auth login` hint, usage limits,
  API overload codes), rate-limit notices that keep the turn open, steering and queued messages,
  subagent threads, AskUserQuestion and MCP elicitation, "always allow" suggestions, plan mode,
  retrying a continuation the provider never took, restart notes for unawaited background work.

## Multi-provider seam, ACP / Antigravity, and pinned CLIs

- **Shared agent contract (`crates/agent`, `nc-agent`).** `Provider` and `AgentSession` define
  the normalized events, permission decisions, model catalog, and interactive browser-code
  sign-in contract shared by every backend. `nc-server`'s `Engine` orchestrates solely through
  `Arc<dyn Provider>` and `Arc<dyn AgentSession>`, with no provider-specific branching in the
  turn pump, store, or wire protocol.
- **Canonical session binding (`Event::SessionBound`).** Claude accepts a caller-chosen UUID
  via `--session-id`, whereas ACP agents assign their own canonical session id in `session/new`.
  When `Init` reports a session id that differs from the thread's placeholder, the engine appends
  `Event::SessionBound` so restarts and subsequent turns resume the provider's real session id.
- **ACP adapter (`crates/acp`, `nc-acp`) and Antigravity (`agy acp`).** `AcpSession` implements
  ACP v1 JSON-RPC 2.0 over stdio (`initialize`, `authenticate`, `session/new`, `session/resume`,
  `session/set_mode`, `session/set_config_option`, `session/prompt`, `session/cancel`, `session/update`,
  `session/request_permission`). `AntigravityProvider` drives the pinned `agy` CLI (`1.6.1`)
  and pins both `--gemini-dir` and `--app-data-dir` for login, authentication checks and sessions.
  An empty profile still authenticated on a signed-in host with those flags alone. Each login
  now has its own `HOME` and `GEMINI_HOME` with the host's XDG user directories unset,
  `AGY_ACP_FORCE_FILE_STORAGE=1`, `AGY_CLI_DISABLE_AUTO_UPDATE=true`, `TMPDIR=<account_dir>/tmp`,
  and `SSH_CONNECTION` (required by `agy` 1.5+ so it writes to `GEMINI_HOME` rather than sharing
  one OS keychain entry across logins). Sign-in uses `agy acp --login`, matching Claude's
  browser-URL + code flow.
- **Single source of truth for pinned agent CLIs (`clis` channel offer).** `nix/agents/` pins
  `claude` (`2.1.353`), `antigravity` (`1.6.1`), and `codex` (`0.179.0`). `nix3code` compiles
  the pinned `claude` and `agy` store paths into the server binary, and also builds and offers
  a combined `clis` package (`pkgs.symlinkJoin` of all pinned CLIs) on `refs/provable/channel/main`
  for `aarch64-darwin` and `x86_64-linux`. Machines deploy `clis` directly via `provable.deploy`,
  so interactive shells run the exact protocol-tested binaries and never transition when only
  the app or server changes.

## Linux client (Iced 0.14)

- **Chosen over GPUI after `spikes/iced/`.** Iced 0.14 maps 1:1 to `nc-client` (`HubChange` →
  `Subscription`, immutable `nc_client::view` structs → `view()`, async commands → `Task`),
  builds from crates.io with zero extra Nix C compile-time headers (27–29 s cold Linux release,
  0.74 s incremental test rebuild with `mold`), and ships `iced_test::Simulator` so headless UI
  interaction tests run inside `provable` with no display server or GPU (falling back to
  `tiny-skia`).
- **Small, property-tested custom primitives.** Iced lacks a built-in variable-height virtualized
  list and cross-message text selection, so `nc-linux` owns small, self-contained, `proptest`-verified
  modules for both: a prefix-sum variable-height virtual list with measured-height layout feedback
  and scroll-anchor stability, and a cross-message selection/copy model.
- **NixOS runtime wrapping.** Because Iced `dlopen`s Wayland, xkbcommon, and Vulkan at runtime,
  the Linux Nix package wraps the binary with `LD_LIBRARY_PATH` covering `wayland`, `libxkbcommon`,
  `vulkan-loader`, `libGL`, and `/run/opengl-driver/lib`.

## Apple release signing

Provable builds both device apps using Xcode automatic signing and the same locally
configured Apple Development team in `~/.nix3code/team`. Both copied bundles must pass
strict signature verification with that team. The iOS provisioning profile must match too.
The device's Secure Enclave key and the server's Biscuit root are separate from app signing.

## Process confinement & future consolidation with Provable

- **Server state is private by default.** Confined provider sessions can read the CLI bundle,
  shims, their own bridge credentials and thread attachments. Only their provider account,
  project build directory and managed worktree are writable inside the server home. Git
  metadata and Provable protections still take precedence inside that worktree.
- **Keep reusable secrets outside tool output.** Prefer a scoped host operation or an
  expiring grant when a project needs authenticated work. The provider and its subprocesses
  share access to the selected login directory. An MCP `request_secret` reply is visible
  to the agent, even though the server keeps the exchange in memory. Do not use it for
  long-lived keys. Domain environment filtering alone cannot prevent reads of unrelated
  files elsewhere in the user's home.

- **Fail-closed production confinement.** `nix3code serve` defaults to `ConfinementMode::Required`
  and never silently downgrades to unconfined execution at probe time or command construction.
  macOS uses `/usr/bin/sandbox-exec` (Seatbelt); Linux uses server-pinned `bwrap` (`bubblewrap`,
  `NIX3CODE_PINNED_BWRAP`). Unconfined execution requires explicit human opt-in
  (`--allow-unconfined`, surfaced persistently in the UI host status) or explicit test-only
  `ConfinementMode::Disabled` for fake in-memory providers.
- **Nested sandbox compatibility.** macOS Seatbelt does not nest (`sandbox_apply` fails with
  exit 71). When `nix3code` confines `codex app-server` externally on macOS, `nc-codex` passes
  `sandboxPolicy: { type: "externalSandbox", ... }` on `turn/start` while keeping Codex's
  `approvalPolicy` and `approvalsReviewer` (`user` / `auto_review` guardian) intact.
- **Keep product policies separate; consolidate low-level mechanics later.** Provable's check
  sandbox is built for short-lived, offline, deny-by-default builds and tests, whereas
  nix3code's agent confinement must permit interactive provider HTTPS, local MCP loopback,
  ordinary Unix dev tools, and writable git worktrees while blocking `.provable/`, Provable
  cache/config, `.git/config`, `.git/hooks`, `.git` renames, and server state. Once both
  implementations have more real-world use across macOS and Linux, extract shared low-level
  primitives (Seatbelt SBPL escaping and `/private` canonicalization, `bwrap` arg builders,
  availability probes and diagnostics, enforcement tests, and `provable.machine.v1` path
  discovery in `provable-trust`) without merging the two products' confinement policies.

## Declarative read-only configuration (`server.v1` / `client.v1`)

- **Configuration lives in Nix, runtime state lives in `~/.nix3code`.**
  `nix3code serve` loads `~/.config/nix3code/server.json` (or `--config` / `NIX3CODE_CONFIG`,
  schema `nix3code.server.v1`) on startup and reconciles declared domains, isolated provider
  account slots, and projects idempotently. When loaded, `CatalogReply.managed` is `true` and
  `domain.set`, `account.add`, and `account.assign` are refused at the server; Settings in
  SwiftUI and Iced render read-only while keeping runtime actions (**Sign in** OAuth / device
  code and **Check**).
- **Declared client hosts.** Clients read `~/.config/nix3code/client.json` (or
  `NIX3CODE_CLIENT_CONFIG`, schema `nix3code.client.v1`) listing the host names and tailnet
  addresses. When present (`DeclaredHostsView.managed == true`), desktop clients hide manual
  host entry and offer one-click **Enroll** for unpaired declared hosts; iOS keeps manual
  enrollment when no `client.json` is present.
- **Tamper-resistant.** `~/.config/nix3code` (or `$XDG_CONFIG_HOME/nix3code`) is added to
  agent confinement `deny_write_dirs`, alongside `~/.config/provable`, so agents cannot alter
  declared domains, accounts, or host lists.
