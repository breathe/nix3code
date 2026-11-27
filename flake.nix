{
  description = "nix-code: a coding-agent environment with native clients";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
  # nixpkgs' rustc ships std for the host only; fenix adds the iOS std libraries.
  inputs.fenix = {
    url = "git+https://github.com/nix-community/fenix?shallow=1";
    inputs.nixpkgs.follows = "nixpkgs";
  };

  outputs =
    { nixpkgs, fenix, ... }:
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
          inherit (pkgs.stdenv.hostPlatform) isDarwin isLinux system;
          toolchain = fenix.packages.${system};
          rust = toolchain.combine (
            [
              toolchain.stable.cargo
              toolchain.stable.rustc
              toolchain.stable.clippy
              toolchain.stable.rustfmt
              toolchain.stable.rust-src
            ]
            ++ pkgs.lib.optionals isDarwin [
              toolchain.targets.aarch64-apple-ios.stable.rust-std
              toolchain.targets.aarch64-apple-ios-sim.stable.rust-std
            ]
          );
        in
        {
          # On macOS, Xcode supplies the C toolchain, linker and SDK (also needed for Swift and
          # UniFFI XCFrameworks); Nix's compiler wrapper would hide them.
          default = (if isDarwin then pkgs.mkShellNoCC else pkgs.mkShell) {
            packages = [
              rust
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

            RUST_SRC_PATH = "${rust}/lib/rustlib/src/rust/library";
          };
        }
      );

      formatter = forAllSystems (pkgs: pkgs.nixfmt);
    };
}
