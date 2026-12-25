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

## One-time Codex import

For temporary use, declare a separate Codex slot in a named domain. In Home
Manager use `nix3codeConfig.domains.oss.subscriptions` with the field
`importWorkspace`. The corresponding server entry looks like this.

```json
{"provider":"codex","label":"trial","domain":"oss","import_workspace":"YOUR_CHATGPT_WORKSPACE_ID"}
```

On the host, `jq -r '.tokens.account_id' ~/.codex/auth.json` prints the
workspace ID. This identifies a workspace, which can contain multiple users.
Keep tokens out of Nix and the server configuration. Start the confined server
and run `nix3code import-codex oss trial` as its owner.

Only the explicit import command opens the native login. It passes the access
and identity tokens with workspace and refresh-time metadata through a private
named pipe. The server checks the domain and workspace, holds the result in
memory, and never receives a refresh token. A single import can start multiple
sessions until the token expires or the server restarts. Repeat the command to
renew. A change to the host login cannot silently change the imported session.

Codex needs a temporary private auth file during startup. The server removes it
before sending a turn and sweeps abandoned profiles on recovery. Access tokens
can remain valid for days. Protect the host account and server state accordingly.
Confinement hides native login directories from agent commands. The host owner
and server still run under the same OS user.

The old `machine_login` setting is rejected. Replace it with the above entry
or a separately signed-in subscription. Antigravity uses its own profile per
subscription. Shared system Keychain login is no longer offered.
