# Antigravity CLI (`agy`) at the version in ./manifest.json. `./update` bumps it.
{
  lib,
  stdenvNoCC,
  fetchurl,
  makeWrapper,
  jq,
  autoPatchelfHook,
  glibc,
}:
let
  release = lib.importJSON ./manifest.json;
  system = stdenvNoCC.hostPlatform.system;
in
stdenvNoCC.mkDerivation {
  pname = "agy";
  inherit (release) version;
  src = fetchurl release.${system};
  sourceRoot = ".";

  # The Linux build is linked against glibc alone; point it at Nix's.
  nativeBuildInputs = [
    makeWrapper
  ]
  ++ lib.optionals stdenvNoCC.hostPlatform.isLinux [ autoPatchelfHook ];
  buildInputs = lib.optionals stdenvNoCC.hostPlatform.isLinux [ glibc ];

  # Keep Google's binary, and on macOS its code signature, exactly as shipped.
  dontStrip = true;
  dontPatchShebangs = true;

  # The store copy is read-only, so its background self-update can only fail;
  # updates come from this repo instead.
  installPhase = ''
    runHook preInstall
    install -Dm755 antigravity "$out/libexec/agy/agy"
    # Workspace hooks run before the project shell, including under ACP.
    makeWrapper "$out/libexec/agy/agy" "$out/bin/agy" \
      --set NIX3CODE_HOOK_JQ ${lib.getExe jq} \
      --set AGY_CLI_DISABLE_AUTO_UPDATE true
    runHook postInstall
  '';

  meta = {
    description = "Antigravity CLI, Google's terminal agent and ACP server (agy acp)";
    homepage = "https://antigravity.google/docs/cli/";
    license = lib.licenses.unfree;
    mainProgram = "agy";
    platforms = [
      "aarch64-darwin"
      "x86_64-linux"
      "aarch64-linux"
    ];
  };
}
