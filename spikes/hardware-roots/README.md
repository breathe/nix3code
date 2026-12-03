# Hardware roots

**Question.** Credentials are to be chains from a few roots, with no key kept as a plain
file: a root is a key the machine's hardware holds, and a secret that must exist as bytes is
sealed to that hardware. Can the processes that need them (a launchd agent on the Mac, a
user's systemd service on the NixOS machine) sign and unseal that way, with no app, no
entitlement and no root?

**Answer.** Yes on both, for P-256 signing and for sealing. Not for Ed25519 keys.

| | Mac (Secure Enclave) | NixOS machine (TPM 2.0) |
|---|---|---|
| Who | any process of the user; an ad-hoc signed command-line binary is enough | the user, in group `tss` (`/dev/tpmrm0`) |
| A signing key | P-256, made by CryptoKit; the process keeps an opaque blob (284 bytes) that only this machine's enclave can use | P-256 under a primary key; the process keeps the wrapped public and private parts |
| Use from a second process | yes, from the blob | yes, from the wrapped parts |
| From a background service | yes: a `launchctl submit` job signed and unsealed | not run under systemd here; nothing in it needs a session |
| Sealing a secret | a P-256 key-agreement key in the enclave derives an AES-GCM key | `tpm2_create -i` seals, `tpm2_unseal` gives it back |
| Ed25519 | not offered (the enclave is P-256 only) | refused by this chip |

So:

- A root can be a hardware key on both machines, usable unattended.
- Nix's signing keys are Ed25519 and are read by Nix as bytes, so a build key can only be a
  sealed secret, unsealed for the one `nix` that signs.
- An SSH signature (what signs a channel) can come from the hardware key only as
  `ecdsa-sha2-nistp256`; the channel keys in use today are Ed25519 files and would be made
  again.
- The enclave blob and the TPM's wrapped parts are files, but useless on any other machine:
  they are handles, not keys.

Handing a secret to the tool that reads it (asked by provable's trust work):

- Nix reads a signing key through a file descriptor (`nix store sign --key-file /dev/fd/3`)
  on both machines, so an unsealed build key need never be a file.
- Nix's S3 code does not read credentials that way: with `AWS_SHARED_CREDENTIALS_FILE` naming
  `/dev/fd/3` or a pipe the store answers as it does with no credentials, and with the same
  content in a real file it answers. That delivery needs a real private file while the
  child runs.
- On the NixOS machine systemd already does sealing and delivery: `systemd-creds --user
  encrypt` seals for the user with the default key (the host's, with the TPM where systemd
  has it; which of the two was used was not checked), a hand-run process unseals with
  `systemd-creds --user decrypt`, a credential sealed under one name is refused under
  another, and `LoadCredentialEncrypted=` hands the secret to one transient user unit as a
  mode-0400 file in a private folder. Naming the TPM key outright (`--with-key=tpm2`) is
  refused in the per-user mode.
- An enclave operation costs about 35 ms for a whole process that signs, seals and unseals.

Not tried: access control on use (Touch ID, a TPM policy or PIN), what a reinstall or a
firmware update does to sealed secrets, and the TPM under a systemd user unit.

`enclave.swift` (`xcrun swiftc enclave.swift -o enclave; ./enclave make k; ./enclave sign k`)
and `tpm.sh` are what was run.
