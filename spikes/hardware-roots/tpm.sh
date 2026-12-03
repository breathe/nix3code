#!/bin/sh
# As the user (in group tss) on a NixOS machine with a TPM 2.0: a P-256 key that signs, a
# sealed secret, and whether the chip makes an Ed25519 key. Everything is transient: nothing
# is persisted in the TPM, and the working files are removed.
set -u
T=$(nix build --no-link --print-out-paths nixpkgs#tpm2-tools)/bin
D=$(mktemp -d); cd "$D" || exit 1
export TPM2TOOLS_TCTI=device:/dev/tpmrm0
"$T/tpm2_createprimary" -C o -g sha256 -G ecc -c primary.ctx >/dev/null
"$T/tpm2_create" -C primary.ctx -G ecc256:ecdsa -u sign.pub -r sign.priv >/dev/null
"$T/tpm2_load" -C primary.ctx -u sign.pub -r sign.priv -c sign.ctx >/dev/null
echo hello > m
"$T/tpm2_sign" -c sign.ctx -g sha256 -o sig m
"$T/tpm2_verifysignature" -c sign.ctx -g sha256 -m m -s sig && echo "signs and verifies"
printf secret | "$T/tpm2_create" -C primary.ctx -i - -u seal.pub -r seal.priv >/dev/null
"$T/tpm2_load" -C primary.ctx -u seal.pub -r seal.priv -c seal.ctx >/dev/null
echo "unsealed: $("$T/tpm2_unseal" -c seal.ctx)"
"$T/tpm2_create" -C primary.ctx -G ecc:eddsa -u ed.pub -r ed.priv >/dev/null 2>&1 \
  && echo "makes an Ed25519 key" || echo "no Ed25519 key"
rm -rf "$D"
