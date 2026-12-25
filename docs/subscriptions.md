# Provider subscriptions

Each machine declares the subscriptions that may work in its domains. A named
account belongs to one domain at a time. Several accounts of the same provider
can belong to that domain. Choose an account when starting a thread. A thread
keeps its account ID. Delegation accepts an explicit `account_id`. If a provider
has multiple eligible signed-in accounts, the caller gets their labels and IDs
and must select one. There is no automatic failover on a quota error.

For durable subscriptions, create separate labels and sign in once per label
through nix3code. The provider stores and renews credentials in the slot's own
profile. Keep the same provider and label to preserve that slot across restarts.
For example, the following is an accounts fragment in a managed server config
where the domain `oss` already exists.

```json
{
  "accounts": [
    {"provider":"codex", "label":"personal", "domain":"oss"},
    {"provider":"codex", "label":"second", "domain":"oss"},
    {"provider":"antigravity", "label":"personal", "domain":"oss"}
  ]
}
```

The server reads configuration at startup. Removing a slot from this list leaves
its history in storage and excludes it from new launches and agent interactions.
The server checks project and added directories against the account's domain,
including when agents read or message peers. Each server enforces its own list.
This does not grant access to other hosts, restrict arbitrary network connections,
or terminate processes already running on another machine.

## Optional machine login

For temporary work, add a separate entry with `machine_login` in the host's
`nix3code.server.v1` configuration. Use at most one such slot per provider,
with an explicit domain and required OS confinement. Keep permanent slots
separate. Never put a token in the declaration.

```json
[
  {"provider":"codex", "label":"machine", "domain":"oss", "machine_login":"YOUR_CHATGPT_WORKSPACE_ID"},
  {"provider":"antigravity", "label":"machine", "domain":"oss", "machine_login":"system"}
]
```

- Codex checks the workspace ID against the native ChatGPT login. To print
  only the ID, use `jq -r '.tokens.account_id' ~/.codex/auth.json` on the host.
  The server stages access and identity tokens in a private temporary profile
  for startup and removes the file before sending a turn. The refresh token
  stays with the native CLI. The access token can remain valid for days. When
  it expires, renew the native login and start a fresh session.
- Antigravity on macOS uses the current system login with a fresh ACP data
  directory. A system account change can change the identity behind this slot.
  Use a separately signed-in profile when a domain requires a fixed identity.
- Disposable profiles are removed on session exit and swept on server recovery.
  Provider-side resume across restarts may be unavailable. Thread history stays
  in nix3code. Machine login is opt-in per host and cannot sign in interactively
  through the isolated slot's login flow.
