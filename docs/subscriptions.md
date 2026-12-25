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

## Signing in

On Mac or iPhone, open **Set up logins** in the sidebar or Settings. Choose
the suggested sign-in or pick another device and subscription. Check the
device name and domain before approving. On Linux, open **Logins** and
choose **Sign in** next to the subscription.
Complete the provider’s browser or device-code flow for that subscription.
Repeat for each label, even when you are already signed in to the host CLI.
The provider renews the session in its private nix3code profile.

Each profile lives under the server’s own accounts directory. Clients cannot
choose a filesystem path. An old externally linked account keeps its history,
and label. Sign in again to its fresh profile. The old credentials stay in place. Remove any `machine_login`
or `import_workspace` settings before upgrading. Use a fresh label when
replacing an import. Never put provider tokens in Nix or server configuration.

## Testing the guide

Run `provable shell -- scripts/test-ios logins` on a Mac with Xcode and an iOS
simulator runtime. The script creates a temporary simulator and two local
fixture servers. Each server has a separate profile and accepts a fake Claude
code. XCTest checks that the next device changes and the reminder clears.
The test does not contact a provider or exercise a real device approval.
