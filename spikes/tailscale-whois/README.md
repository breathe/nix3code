# Spike: Tailscale whois from Rust

## Question

Can a Rust server ask the local Tailscale daemon who the peer on an incoming connection is (user
login, node name, node tags) on macOS (App Store Tailscale) and on NixOS/Linux?

## Answer

**Yes on both.** The call is `GET /localapi/v0/whois?addr=<ip:port>` on Tailscale's LocalAPI.
Only the way you reach LocalAPI differs by platform.

- **macOS, App Store Tailscale 1.104.7: verified.** `cargo run -- self-test` binds a listener on
  this Mac's tailnet IPv4, dials it from the same Mac, and whoises the accepted remote address.
  It prints the signed-in user's login, the node's MagicDNS FQDN, and `tags=[]`. A whois of your
  own tailnet address returns your own node.
- **Linux/NixOS: written, not tested.** This Mac has no Linux machine to test on. The code
  follows Tailscale's source.
- **macOS standalone (notarized System Extension) variant: written, not tested.** The variant is
  not installed here.

Run it with `cargo run -- self-test`, `cargo run -- listen [port]` (whoises every incoming
connection, for testing from another device), or `cargo run -- whois <ip:port>`.

## How discovery works

This mirrors Tailscale's own CLI: `safesocket/safesocket_darwin.go`, `paths/paths.go`, and
`client/local/local.go`.

| Platform | Transport | Discovery | Auth |
| --- | --- | --- | --- |
| macOS App Store | TCP `127.0.0.1:<random port>` | `lsof -n -a -u<uid> -c IPNExtension -F n`, then find the open file `…/<team>.group.io.tailscale.ipn.macos/sameuserproof-<port>-<token>`. The port and token are in the file name. | HTTP Basic, empty user, password = token |
| macOS standalone | TCP `127.0.0.1:<port>` | `/Library/Tailscale/ipnport` is a symlink whose target is the port. `/Library/Tailscale/sameuserproof-<port>` contains the token and is readable by group `admin`. Dial the port first, because the files can be stale. | Same as App Store |
| macOS open-source `tailscaled` | unix socket `/var/run/tailscaled.socket` | fixed path | peer credentials |
| Linux / NixOS | unix socket `/var/run/tailscale/tailscaled.sock` (`/run/...` is the same on NixOS) | fixed path | peer credentials |

Every request needs `Host: local-tailscaled.sock`.

## Gotchas

- **The App Store group container is TCC-protected.** On this macOS, listing
  `~/Library/Group Containers/W5364U7YZB.group.io.tailscale.ipn.macos` fails with
  "Operation not permitted", even outside any sandbox. You cannot find the sameuserproof file by
  listing the directory, so `lsof` on the extension's open files is the only way in. This is
  what Tailscale's own CLI does.
- **The token check is enforced.** Verified: no `Authorization` header returns 401, and a wrong
  token returns 403.
- **This is a same-user proof.** Any process running as the same user can run `lsof` and read the
  token. That is the trust model of LocalAPI on macOS, not a hole we add. The server must run as
  the user who runs the Tailscale app. A launchd user agent is fine; a root daemon or another
  user's process will not find the extension.
- **Discovery needs process visibility.** Inside a Seatbelt sandbox that hides other processes,
  `lsof` returns nothing and discovery fails. A plain user process is not affected, and the App
  Store Tailscale's own sandbox is not involved at all. If nix-code's server ever ships inside the
  App Sandbox, this breaks.
- **The port and token change when the network extension restarts.** Cache the endpoint, and run
  discovery again after a connect error, 401, or 403. Discovery is cheap: about 70 ms for `lsof`.
- **Permissions on Linux.** On a unix socket, LocalAPI grants read access to every local user
  (`ipnserver.actor.Permissions` returns read=true for any unix-socket connection), and whois only
  needs read. Write access is limited to root, the operator, or the daemon's own user, but nix-code
  does not need write. The socket is mode 0666, so the nix-code server can run as an unprivileged
  system user on NixOS.
- **Unknown address.** A whois of an address that is not a tailnet peer returns
  `404 no match for IP:port`. Treat that as "not a tailnet peer" and deny.
- **Tagged nodes.** For a tagged node, `UserProfile.LoginName` is `tagged-devices`, and the tags
  identify the node. Authorize on `Node.StableID` or the tags, not on the login, for those nodes.
- **LocalAPI is not a stable public API.** Tailscale says it may change between releases. In
  practice, `whois` has been stable for years, and Tailscale's own tools (`tailscale serve`
  identity headers, `tsidp`, `golink`) rely on it.
- **CapMap.** The response also carries `CapMap`, the application capabilities granted by tailnet
  ACL grants. That is a natural place for coarse, ACL-driven authorization later. This spike
  ignores it.

## Fallback: embedding Tailscale in the process

- **`tailscale-rs`** (official, crates.io `tailscale`, latest 0.5.0 from 2026-08): a Rust
  reimplementation of the client core, announced as a preview in April 2026.
  - It is labelled "unstable and insecure", its cryptography is unaudited, and it will not run
    unless `TS_RS_EXPERIMENT=this_is_unstable_software` is set.
  - All traffic goes through DERP relays; there is no direct NAT traversal yet. It has no DNS.
  - Its documentation says nothing about whois or peer identity.
  - It is being actively developed but is not usable for a trust boundary today.
- **`libtailscale`** (official C library over Go `tsnet`): still maintained, with recent iOS-related
  changes.
  - It embeds a whole Go runtime in the process.
  - It has no direct whois call; you would use `tailscale_loopback`, which exposes LocalAPI on
    loopback with a credential, and then make the same HTTP call as this spike.
  - Its bindings are for Swift, Python, and Ruby. Rust would need our own bindings, or passcod's
    unreleased community `tsnet` crate.
  - It also needs Go in the Nix build.
- **`geiserx_tailscale`**: an unofficial fork of `tailscale-rs` with a tsnet-style facade. Not a
  dependency we should trust for identity.

Embedding gives a separate node per server (its own identity and tags, and it works without a
system Tailscale). It costs a Go toolchain or an experimental crate, and the node's identity is
separate from the host's.

## Recommendation for nix-code

Use the system daemon's LocalAPI whois, as this spike does. It is about 150 lines, needs no Go,
and works with what users already run.

- On NixOS, use `services.tailscale` and the unix socket.
- On macOS, discover in this order: App Store via `lsof`, then standalone via `/Library/Tailscale`,
  then the open-source `tailscaled` socket.
- Cache the endpoint and rediscover on failure.
- Deny when whois returns 404.
- Key authorization on the node's stable ID and tags, plus the user login for user-owned nodes.

Revisit embedding (`tailscale-rs`) only if it reaches 1.0 with direct connections and whois, or if
we need the server to be its own tailnet node.

One thing still to check on a real Linux box: dial the server from a second tailnet device with
`listen`, and confirm the whois from an unprivileged system user.

## Linux, verified

On a NixOS x86_64 machine on the same tailnet: built and tested with the repo's dev shell, then
`listen 47123` ran as the normal login user (not root) and a connection from a Mac on the
tailnet was identified correctly (login, node FQDN, no tags) over
`/var/run/tailscale/tailscaled.sock` (mode `0666`). On Linux, clippy warns that `Endpoint`'s
macOS-only fields are unused; harmless for a spike.
