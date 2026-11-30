{
  description = "nix-code: a coding-agent environment with native clients";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
  # nixpkgs' rustc ships std for the host only; fenix adds the iOS std libraries.
  inputs.fenix = {
    url = "git+https://github.com/nix-community/fenix?shallow=1";
    inputs.nixpkgs.follows = "nixpkgs";
  };

  # Checks with evidence, and the gate main must pass: see docs/decisions.md, "provable". The
  # repository is private, so it is fetched with Git's own credentials.
  inputs.provable = {
    url = "git+https://github.com/breathe/provable";
    inputs.nixpkgs.follows = "nixpkgs";
  };

  outputs =
    {
      self,
      nixpkgs,
      fenix,
      provable,
      ...
    }:
    let
      systems = [
        "aarch64-darwin"
        "x86_64-linux"
        "aarch64-linux"
      ];
      # The agent CLIs are unfree; allow exactly those.
      unfree = [ "claude-code" ];
      forAllSystems =
        f:
        nixpkgs.lib.genAttrs systems (
          system:
          f (
            import nixpkgs {
              inherit system;
              config.allowUnfreePredicate = pkg: builtins.elem (nixpkgs.lib.getName pkg) unfree;
            }
          )
        );

      # Agent CLIs pinned by nix-code, each in nix/agents/<name> with an `update` script.
      agents = pkgs: {
        claude = pkgs.callPackage ./nix/agents/claude/package.nix { };
      };

      toolchainFor =
        pkgs:
        let
          inherit (pkgs.stdenv.hostPlatform) isDarwin system;
          toolchain = fenix.packages.${system};
        in
        toolchain.combine (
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

      linuxLinker = pkgs: [
        pkgs.mold
        pkgs.clang
      ];

      # What the Rust workspace reads: nothing else changes a build or a check's key.
      source = nixpkgs.lib.fileset.toSource {
        root = ./.;
        fileset = nixpkgs.lib.fileset.unions [
          ./Cargo.toml
          ./Cargo.lock
          ./.cargo
          ./crates
          ./nix/agents/claude/manifest.json
        ];
      };
      # What the tests read when they run: the recorded Claude sessions they replay.
      testData = nixpkgs.lib.fileset.toSource {
        root = ./.;
        fileset = nixpkgs.lib.fileset.unions [
          ./Cargo.toml
          ./crates/claude/fixtures
        ];
      };

      # What provable's checks run with: the pinned Rust and a linker from Nix, and nothing of
      # the machine's. provable is not in it, so a new provable does not run every check again.
      checkShell =
        pkgs:
        pkgs.mkShell {
          packages = [
            (toolchainFor pkgs)
            pkgs.cargo-nextest
          ]
          ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux (linuxLinker pkgs);
        };

      # What every Nix build of the workspace shares.
      workspaceFor =
        pkgs:
        let
          rust = toolchainFor pkgs;
          platform = pkgs.makeRustPlatform {
            cargo = rust;
            rustc = rust;
          };
        in
        args:
        platform.buildRustPackage (
          {
            version = "0.1.0";
            src = source;
            cargoLock.lockFile = ./Cargo.lock;
            nativeBuildInputs = pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux (linuxLinker pkgs);
            # nixpkgs' cargo hook forces the system SQLite; use the bundled one, as dev builds do,
            # so the server binary carries its own.
            preBuild = "export LIBSQLITE3_SYS_USE_PKG_CONFIG=0";
          }
          // args
        );

      # The `nix-code` binary, with the pinned agent's store path compiled in: installing it
      # brings its own `claude`, and nothing on the host's PATH is ever used.
      server =
        pkgs:
        workspaceFor pkgs {
          pname = "nix-code";
          cargoBuildFlags = [
            "-p"
            "nc-server"
            "--bin"
            "nix-code"
          ];
          NIX_CODE_PINNED_CLAUDE = "${(agents pkgs).claude}/bin/claude";
          # `nix flake check` runs the tests.
          doCheck = false;
          meta.mainProgram = "nix-code";
        };
    in
    {
      packages = forAllSystems (
        pkgs:
        agents pkgs
        // rec {
          nix-code = server pkgs;
          default = nix-code;
        }
      );

      checks = forAllSystems (
        pkgs:
        {
          # The whole workspace: build, test, clippy (warnings are errors) and rustfmt.
          workspace = workspaceFor pkgs {
            pname = "nix-code-workspace";
            # The listener's tests bind 127.0.0.1.
            __darwinAllowLocalNetworking = true;
            postCheck = ''
              cargo clippy --workspace --all-targets --offline -- -D warnings
              cargo fmt --all --check
            '';
            installPhase = "touch $out";
          };
          nix-code = server pkgs;
        }
        // agents pkgs
      );

      # provable's checks: `fmt`, `clippy`, `compile`, and one `tests.<binary>` for each test
      # binary, which runs again only when that binary or the recorded sessions change.
      #   nix develop -c provable check
      provable.checks = forAllSystems (
        pkgs:
        provable.lib.cargo {
          inherit pkgs;
          src = source;
          data = testData;
          shell = checkShell pkgs;
          cargoLock = ./Cargo.lock;
        }
      );

      # What a commit must meet before it counts as main: its checks passed on the Mac. Linux
      # joins once a pass made on max-framework can be read here.
      #   nix develop -c provable gate main
      provable.targets.main.checks.aarch64-darwin = [
        "fmt"
        "clippy"
        "compile"
        "tests"
      ];

      devShells = forAllSystems (
        pkgs:
        let
          inherit (pkgs.stdenv.hostPlatform) isDarwin isLinux;
          rust = toolchainFor pkgs;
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
            ++ builtins.attrValues (agents pkgs)
            # provable is private and only the Mac can fetch it, so only its shell has it.
            ++ pkgs.lib.optionals isDarwin [ provable.packages.${pkgs.stdenv.hostPlatform.system}.provable ]
            ++ pkgs.lib.optionals isLinux (linuxLinker pkgs ++ [ pkgs.pkg-config ]);

            RUST_SRC_PATH = "${rust}/lib/rustlib/src/rust/library";
            # Scripts check this to refuse running outside the dev shell (and its pinned Rust).
            NIX_CODE_DEV_SHELL = "1";
            # The pinned agent the dev server runs, by store path (never a PATH lookup).
            NIX_CODE_CLAUDE = "${(agents pkgs).claude}/bin/claude";
          };
        }
      );

      formatter = forAllSystems (pkgs: pkgs.nixfmt);
    };
}
