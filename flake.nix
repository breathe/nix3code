{
  description = "nix-code: a coding-agent environment with native clients";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";

  outputs =
    { nixpkgs, ... }:
    let
      systems = [
        "aarch64-darwin"
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
    in
    {
      devShells = forAllSystems (
        pkgs:
        let
          inherit (pkgs.stdenv.hostPlatform) isDarwin isLinux;
        in
        {
          # On macOS, Xcode supplies the C toolchain, linker and SDK (also needed for Swift and
          # UniFFI XCFrameworks); Nix's compiler wrapper would hide them.
          default = (if isDarwin then pkgs.mkShellNoCC else pkgs.mkShell) {
            packages = [
              pkgs.cargo
              pkgs.rustc
              pkgs.clippy
              pkgs.rustfmt
              pkgs.rust-analyzer
              pkgs.cargo-nextest
              pkgs.sqlite
              pkgs.nixfmt
            ]
            ++ pkgs.lib.optionals isLinux [
              pkgs.mold
              pkgs.clang
              pkgs.pkg-config
            ];

            RUST_SRC_PATH = "${pkgs.rustPlatform.rustLibSrc}";
          };
        }
      );

      formatter = forAllSystems (pkgs: pkgs.nixfmt);
    };
}
