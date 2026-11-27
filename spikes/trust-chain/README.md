# Spike: device-bound Biscuit trust chain

## Question

Does a device-bound, attenuable Biscuit token chain work as nix-code's single trust model, with
the device key held in the Secure Enclave?

## Answer

Yes. On this Mac (M5 Max, macOS 27.2):

- A real Secure Enclave P-256 key signed requests.
- The Biscuit token was bound to that key.
- A narrowed child token was derived offline.
- One Datalog policy allowed and refused the right requests.

The whole chain works from an ad-hoc-signed command-line binary. You need neither a developer
identity nor entitlements, as long as the key is stored as CryptoKit's `dataRepresentation` blob
and not as a keychain item.

Each link only narrows what the previous one allowed:

| Link       | Source                                                                  | Datalog                    |
| ---------- | ----------------------------------------------------------------------- | -------------------------- |
| Identity   | Server, after federated login, in the authority block                   | `user("alice@example")`    |
| Peer       | Verifier, from Tailscale WhoIs on the connection (never the token)      | `peer_user`, `peer_tag`, `peer_node` |
| Possession | Device signs each request. The verifier checks the signature, then asserts the key | `request_key(hex:..)` must equal the token's `device(..)` |
| Capability | Authority block `right(..)`, narrowed by appended `check`s              | `right("turn.start")`, `check if tool("read_file")` |

## Run it

```sh
cd /path/to/nix-code
nix develop -c cargo test --manifest-path spikes/trust-chain/Cargo.toml -- --nocapture
nix develop -c cargo run --release --bin measure --manifest-path spikes/trust-chain/Cargo.toml

# Secure Enclave (macOS). Put the binary and key blob outside the repo.
xcrun swiftc -O spikes/trust-chain/swift/se-sign.swift -o "$TMPDIR/se-sign"
SE_ACCESSIBLE=after-first-unlock "$TMPDIR/se-sign" create "$TMPDIR/device.blob" "hello"
SE_SIGN="$TMPDIR/se-sign" SE_BLOB="$TMPDIR/device.blob" \
  nix develop -c cargo test --release --manifest-path spikes/trust-chain/Cargo.toml --test secure_enclave -- --nocapture
```

Files:

- `src/lib.rs`: `issue`, `attenuate`, `sign_request`, `verify`, and the policy.
- `tests/chains.rs`: the table of allowed and refused chains.
- `tests/secure_enclave.rs`: the same `verify`, with requests signed inside the SE.
- `src/bin/measure.rs`: token sizes and timings.
- `src/bin/verify_se.rs`: checks one SE signature with `p256`.
- `swift/se-sign.swift`: the SE probe.

## Recommended token, fact and policy shape

The server issues this authority block, signed by the root key:

```datalog
user("alice@example");
device(hex:03bdc97c...);            // SEC1 compressed P-256 key, 33 bytes
right("thread.read");
right("turn.start");
right("tool.call");
// The binding lives in the token, so a lax verifier policy cannot drop it.
check if device($k), request_key($k);
```

Attenuation blocks are appended offline by whoever holds the token. They only ever add `check`s:

```datalog
check if thread("t1");                              // an agent run
check if time($t), $t <= 2026-11-27T23:40:00Z;      // short expiry
check if tool("read_file");                         // a single tool
check if operation($op), {"thread.read"}.contains($op);
check if peer_tag("tag:agent-box");                 // only from this kind of node
```

The verifier adds ambient facts per request. The route table maps method and path to an
operation, and Tailscale supplies the peer facts:

```datalog
time(2026-11-27T23:35:05Z);
request_key(hex:03bdc97c...);   // only asserted after the signature over the request verified
operation("tool.call"); thread("t1"); tool("read_file");
method("POST"); path("/threads/t1/tools/read_file");
peer_node("alice-mac"); peer_user("alice@example");   // or peer_tag(..) for tagged nodes
```

The one policy:

```datalog
peer_ok($u) <- user($u), peer_user($u);
peer_ok($u) <- user($u), peer_tag("tag:nix-code");
allow if user($u), peer_ok($u), device($k), request_key($k), operation($op), right($op);
deny if true;
```

Why appended blocks cannot widen anything: the authorizer's default scope trusts only the
authority block and the authorizer's own facts. If a block asserts `right("server.shutdown")`,
`user("root@example")`, `device(<attacker key>)`, or a rule such as `right($op) <- operation($op)`,
the policy never sees it. And every block's `check`s must pass. The table tests both cases.

### The signed request

The device signs ECDSA-P256-SHA256 over this:

```
nix-code-request-v1\n{method}\n{path}\n{hex body sha256}\n{unix seconds}\n{hex 16-byte nonce}\n{hex token binding}
```

The token binding is the last block's revocation id, which is that block's signature. It means a
signature made under a narrow child token cannot be sent with the wider parent.

The request carries the device public key, so the server checks the signature before running any
Datalog. The token's own `check if device($k), request_key($k)` then ties that key back to the
token.

`verify` runs in this order:

1. Parse the token and check its signature chain against the root key.
2. Reject it if any block's revocation id is revoked.
3. Recompute the body hash and compare it with the signed one.
4. Check the ECDSA signature.
5. Check the timestamp is within ±30 s.
6. Check the nonce is unseen for this device key within the window.
7. Map the route.
8. Run the authorizer.

One deviation from the brief: `sign_request` also takes the token, so it can include the binding.

## Test results

`tests/chains.rs` has 29 rows, and all pass:

| Case                                                                 | Result                          |
| -------------------------------------------------------------------- | ------------------------------- |
| valid request                                                        | allowed                         |
| right not in the authority block (`/admin/shutdown`)                 | refused, policy                 |
| token used from another device key                                   | refused, authority check fails  |
| block asserts extra right, user, device and a widening rule          | refused, policy                 |
| block injects attacker device, request signed by attacker            | refused, authority check fails  |
| later block tries to undo an earlier `operation` narrowing           | refused, block 1 check          |
| operation restriction allows what it names                           | allowed                         |
| expired block / unexpired block                                      | refused / allowed               |
| tool restriction: named tool / other tool / non-tool operation       | allowed / refused / refused     |
| thread restriction: other thread                                     | refused                         |
| agent-run token → delegated child (tool + shorter expiry): allowed   | allowed                         |
| delegated child reaching the parent's other thread                   | refused                         |
| Tailscale peer is another user                                       | refused                         |
| tagged peer with wrong tag (`tag:ci`) / with `tag:nix-code`          | refused / allowed               |
| token narrowed to a peer tag the peer lacks                          | refused                         |
| replayed nonce                                                       | refused, replay                 |
| body changed after signing                                           | refused, body mismatch          |
| body hash field changed in the signed request                        | refused, bad signature          |
| path changed after signing                                           | refused, bad signature          |
| timestamp 120 s old                                                  | refused, stale                  |
| signature made for narrow child, sent with wide parent               | refused, bad signature          |
| revoked token / parent revoked → child refused / child revoked → parent still works | revoked / revoked / allowed |
| token from another root key                                          | refused, token error            |

`tests/secure_enclave.rs` passes against the real SE key:

- base token, `GET /threads/t1`: allowed;
- child, `read_file`: allowed;
- child, `bash`: refused by `check if tool("read_file")`.

## Key types and why

- **Root key: Ed25519.** The server holds it as a file key. Verifying the token chain costs 30 µs
  with an Ed25519 root, against 150 µs with P-256. Tokens are about 3% smaller. Nothing requires
  P-256 here.
- **Block keys: Ed25519.** These are what `Biscuit::append` uses. The ephemeral key is discarded
  right after signing. With P-256 block keys, a 3-block token's chain takes 535 µs to check,
  against 95 µs.
- **Device key: P-256.** It is the only curve the Secure Enclave (and most TPMs and Android
  StrongBox) support. It never enters Biscuit's own crypto: it signs requests, and the token
  carries the key as `device(hex:..)` bytes.
- `biscuit-auth` 6.0.0 is the latest stable release; 7.0.0 is at alpha.4 as of Nov 2026. 6.0.0
  supports both `Ed25519` and `Secp256r1` for root and block keys, through
  `KeyPair::new_with_algorithm` and `append_with_keypair`.
- 6.0.0 does not compile with `default-features = false`: the `datalog-macro` feature is
  required. That feature pulls in `proc-macro-error2`, which triggers a future-incompat warning.
- The spike reuses the `p256` 0.13 and `sha2` 0.10 that biscuit already depends on, so there is
  no second crypto stack.

## Measurements

Release build on an M5 Max. The base64url form is what goes in a header.

Token sizes in bytes:

| Root / block keys | Authority only | +1 block | +2 blocks | +3 blocks |
| ----------------- | -------------- | -------- | --------- | --------- |
| Ed25519 / Ed25519 | 339 (b64 452)  | 525 (700) | 671 (896) | 824 (1100) |
| P-256 / P-256     | 349 (468)      | 538 (720) | 693 (924) | 856 (1144) |

Full `verify` per request:

| Root / block keys | Authority only | +3 blocks |
| ----------------- | -------------- | --------- |
| Ed25519 / Ed25519 | 248 µs         | 306 µs    |
| P-256 / P-256     | 347 µs         | 760 µs    |

Where the Ed25519 base-token time goes:

- P-256 request-signature verify: about 150 µs, the largest share (pure-Rust `p256`);
- Datalog: about 60 µs;
- parsing the token and checking its chain: about 35 µs.

Other costs:

- `attenuate`, one block: 27 µs.
- SE signing, from Swift: 4.7 ms per signature.

## Secure Enclave findings

All of these were verified by running them on this machine:

- `SecureEnclave.isAvailable` is true for a plain `xcrun swiftc` binary. That binary is only
  linker-signed (`adhoc,linker-signed`), with no entitlements and no Team ID.
- **`dataRepresentation` works unsigned.**
  - `SecureEnclave.P256.Signing.PrivateKey(accessControl:)` creates a key.
  - Its 324-byte `dataRepresentation` can be written to a file.
  - A later process can reload the blob and sign. The public key is the same and the signatures
    verify with `p256`.
  - The blob is a handle wrapped by this Mac's SE. The private key never leaves the SE, and the
    blob is useless on another machine.
- **The blob is not bound to the app.** A second binary with a different CDHash, built from the
  same source with `-Onone`, loaded the same blob and signed with it. Any process running as the
  same user that can read the file can use the key. Protect the blob with file permissions. For
  high-risk keys, add `.userPresence` or `.biometryCurrentSet` to the access control (not tested
  here, since it needs someone at the machine).
- **Keychain persistence needs a signed app.**
  - `SecKeyCreateRandomKey` with `kSecAttrTokenIDSecureEnclave` and `kSecAttrIsPermanent` fails
    with `-34018` (`errSecMissingEntitlement`) in the linker-signed binary.
  - I re-signed it ad-hoc with a `keychain-access-groups` entitlement. The binary was then killed
    at launch with SIGKILL (exit 137). That is consistent with AMFI refusing a restricted
    entitlement that no provisioning profile authorises; I didn't find the log line.
  - So the keychain route needs a real Team ID and a provisioning profile that grants
    `keychain-access-groups` (or `application-identifier`), as in an Xcode-signed app. I did not
    sign with the user's developer identity.
- **Locked screen.**
  - With `kSecAttrAccessibleWhenUnlockedThisDeviceOnly`, key creation failed with `-25308`
    (`errSecInteractionNotAllowed`, AKS `0xE00002E2`). The console was locked during the spike
    (`IOConsoleLocked = true`).
  - `kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly` works while the screen is locked.
  - Choose it deliberately: anything that must sign while the Mac is locked (a background
    client, remote control) needs after-first-unlock.
- **High-S signatures.** Both SE signatures checked had a high S value, and `p256` 0.13
  `verify` accepts them. Never require low-S on the verifier, or SE requests will fail at random
  about half the time.
- Formats line up with no conversion:
  - `publicKey.compressedRepresentation` gives a 33-byte SEC1 key, which is
    `VerifyingKey::from_sec1_bytes`;
  - `signature.derRepresentation` gives DER, which is `Signature::from_der`;
  - CryptoKit's `signature(for:)` is ECDSA-SHA256 over the message, the same as `p256`'s
    `Signer`.

What this means for the app:

- The SwiftUI app should keep the `dataRepresentation` blob in its own data directory, and needs
  no keychain entitlement.
- In development this works with Xcode's "Sign to Run Locally", or none.
- Shipped builds are team-signed anyway, so storing the blob in the keychain stays an option
  there. It is not a requirement.

## Linux equivalent

This is research only; nothing here was tested.

- **TPM 2.0.**
  - Create an ECC NIST P-256 signing key under the storage root key. The TPM returns a wrapped
    private blob (`TPM2B_PRIVATE` and `TPM2B_PUBLIC`), which the client stores like
    `dataRepresentation` and loads to sign.
  - The usual Rust binding is `tss-esapi`, which wraps the tpm2-tss C library (available in
    nixpkgs as `tpm2-tss`).
  - Access goes through `/dev/tpmrm0`, which usually needs the `tss` group.
  - TPM signatures are raw `r||s`; convert them to DER or use `Signature::from_slice`.
  - Expect 20–100 ms per signature on discrete TPMs, so sign a connection or a session, not
    every frame.
- **Fallback: a file key.**
  - A P-256 key in nix-code's own state directory, mode 0600. It could optionally be sealed with
    `systemd-creds` or TPM-sealed where available.
  - It gives possession, not non-exportability. Record this in the token as a fact the server
    asserts, `device_class("file")` against `device_class("secure_enclave")`, so policy can treat
    the two differently.
- **Android, later:** Keystore or StrongBox P-256 keys fit the same verifier.

## Open issues and decisions

1. **Delegating to a different key.**
   - Attenuation keeps the device binding, so every derived token still needs the device key to
     sign. That suits agent-run and tool tokens used through the same client.
   - Handing a token to another device or process with its own key is not possible offline here.
     A block cannot rebind `device`, which is by design.
   - Options:
     - the server re-issues the token;
     - a Biscuit third-party block signed by the device key, which the policy trusts with
       `trusting {device}`.
   - `ThirdPartyRequest::create_block` takes an in-memory `PrivateKey`, so an SE key cannot sign
     one without an upstream API for external signing.
2. **Agents run on the server.** An agent's MCP calls come from a local process, not a tailnet
   device. Decide whether the server mints agent tokens bound to an ephemeral server-held P-256
   key (same verifier), or whether local agent calls get a different possession proof.
3. **WebSocket.** Each signed request costs about 250 µs to verify and 4.7 ms to sign in the SE.
   That is fine per HTTP request or per WebSocket upgrade or RPC command, but too much per
   streamed frame. Recommendation: sign the upgrade and each client→server command; server
   pushes need nothing.
4. **The `tag:nix-code` rule.** It lets any node with that tag present any user's token. The
   device key is still required. Decide whether tagged nodes should get their own tokens instead
   (`user` asserted as a service identity).
5. **Node binding.** The issuer could also add `check if peer_node("<tailscale node id>")` at
   enrolment. That narrows further, but breaks when a node re-registers.
6. **The route table is trust-critical.** The mapping from method and path to `operation`,
   `thread` and `tool` is Rust code outside Datalog, so it needs its own tests.
7. **Body hashing** needs the whole body. For large uploads, sign a digest header and hash while
   streaming.
8. **Revocation storage.**
   - Revocation ids are per block. Revoking the authority id kills a device and every token
     derived from it.
   - The revoked set and the replay window must be durable, or bounded and rebuilt on restart.
     They live in one process (the single server binary), so there is no distributed state.
9. **Root key rotation:** use Biscuit's `root_key_id`, which this spike did not exercise.
10. **biscuit-auth 7.** It is alpha. Revisit when it is stable, and pin the Datalog version.
