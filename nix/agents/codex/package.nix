# OpenAI Codex standalone CLI at the version in ./manifest.json. `./update` bumps it.
{
  lib,
  runCommand,
  fetchurl,
  gnutar,
  gzip,
  stdenvNoCC,
}:
let
  release = lib.importJSON ./manifest.json;
  inherit (release) version;
  archive = fetchurl release.${stdenvNoCC.hostPlatform.system};
in
runCommand "codex-${version}"
  {
    inherit version;
    nativeBuildInputs = [
      gnutar
      gzip
    ];
    passthru = {
      inherit version;
    };
    meta = {
      description = "OpenAI Codex standalone CLI";
      homepage = "https://learn.chatgpt.com/docs/codex/cli";
      license = lib.licenses.asl20;
      mainProgram = "codex";
      platforms = [
        "aarch64-darwin"
        "x86_64-linux"
        "aarch64-linux"
      ];
    };
  }
  ''
    mkdir -p "$out"
    tar -xzf ${archive} -C "$out"
    ln -s bin/codex "$out/codex"
  ''
