{
  description = "nix3code: a coding-agent environment with native clients";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
  # nixpkgs' rustc ships std for the host only; fenix adds the iOS std libraries.
  inputs.fenix = {
    url = "git+https://github.com/nix-community/fenix?shallow=1";
    inputs.nixpkgs.follows = "nixpkgs";
  };

  # Checks with evidence, and the gate main must pass: see docs/decisions.md, "provable".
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
      unfree = [
        "claude-code"
        "agy"
      ];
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

      # Agent CLIs pinned by nix3code, each in nix/agents/<name> with an `update` script.
      agents = pkgs: {
        claude = pkgs.callPackage ./nix/agents/claude/package.nix { };
        antigravity = pkgs.callPackage ./nix/agents/antigravity/package.nix { };
        codex = pkgs.callPackage ./nix/agents/codex/package.nix { };
      };

      # Every pinned agent CLI together, offered on the channel so machines can put the exact
      # protocol-tested binaries on PATH without moving when only the app or server changes.
      clisFor =
        pkgs:
        pkgs.symlinkJoin {
          name = "nix3code-clis";
          paths = builtins.attrValues (agents pkgs);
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
          ./nix/agents/antigravity/manifest.json
          ./nix/agents/codex/manifest.json
        ];
      };
      # What the tests read when they run: the recorded Claude sessions they replay.
      testData = nixpkgs.lib.fileset.toSource {
        root = ./.;
        fileset = nixpkgs.lib.fileset.unions [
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
            pkgs.bash
            pkgs.zsh
            # The tests make git repositories: worktrees and turn snapshots.
            pkgs.gitMinimal
          ]
          ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux (linuxLinker pkgs);
        };

      # The Mac app and the iPhone app, each as two checks, because each needs two toolchains
      # that must not mix. `core`
      # builds the Rust client core and its Swift bindings with the pinned Rust; `app`, a host
      # check, has Xcode wrap that in an XCFramework and build the app around it.
      appChecks =
        pkgs:
        let
          # nixpkgs' vendor directory: a link to each crate in the store.
          vendor = pkgs.rustPlatform.importCargoLock {
            lockFile = ./Cargo.lock;
            allowBuiltinFetchGit = true;
          };
          offline = ''--config "$CARGO_HOME/config.toml" --offline'';
          # Cargo is given the crates at a path of the kept target folder's own, which no change
          # of the lock moves. The vendor directory is a new store path for any change of the
          # lock, and Cargo, seeing every crate's source somewhere new, built all 316 again,
          # even for a lock that changed by one blank line.
          # The crates are copied, not linked: uniffi's templates find their configuration by
          # a path that breaks across a link. A crate is copied again only when its store path
          # changed (`.from/<crate>` names it), and one the lock no longer names is removed.
          # uniffi's generator asks Cargo about the workspace itself, with no flags of ours, so
          # the sources are Cargo's own configuration for the check.
          everyCargo = ''
            export CARGO_HOME="$TMPDIR/cargo" CARGO_NET_OFFLINE=true
            mkdir -p "$CARGO_HOME"
            stable="$CARGO_TARGET_DIR/nix3code-vendor"
            mkdir -p "$stable/.from"
            for crate in ${vendor}/*; do
              [ -d "$crate" ] || continue
              name=''${crate##*/}
              from=$(readlink "$crate" || echo "$crate")
              if [ "$(cat "$stable/.from/$name" 2>/dev/null || true)" != "$from" ]; then
                [ -e "$stable/$name" ] && chmod -R u+w "$stable/$name"
                rm -rf "$stable/$name"
                cp -RL "$from/." "$stable/$name"
                chmod -R u+w "$stable/$name"
                echo "$from" > "$stable/.from/$name"
              fi
            done
            for kept in "$stable"/*; do
              [ -e "$kept" ] || continue
              if [ ! -e "${vendor}/''${kept##*/}" ]; then
                chmod -R u+w "$kept"
                rm -rf "$kept" "$stable/.from/''${kept##*/}"
              fi
            done
            # What build scripts copied out of a crate kept its read-only mode; one that runs
            # again must be able to write over it.
            find "$CARGO_TARGET_DIR" -path '*/build/*/out/*' ! -perm -u+w -exec chmod u+w {} +
            sed "s|directory = \"cargo-vendor-dir\"|directory = \"$stable\"|" \
              ${vendor}/.cargo/config.toml > "$CARGO_HOME/config.toml"
          '';
          core = pkgs.writeShellScript "nix3code-core" ''
            set -euo pipefail
            ${everyCargo}
            target=aarch64-apple-darwin
            cargo build -p nc-ffi --lib --release --target $target ${offline}
            lib="$CARGO_TARGET_DIR/$target/release/libnc_ffi.a"
            cargo run -p nc-ffi --release --features bindgen --bin uniffi-bindgen ${offline} -- \
              generate --library "$lib" --language swift --out-dir "$TMPDIR/gen" >/dev/null
            mkdir -p "$OUT/headers/nc_ffiFFI"
            cp "$lib" "$OUT/libnc_ffi.a"
            cp "$TMPDIR/gen/nc_ffi.swift" "$OUT/nc_ffi.swift"
            cp "$TMPDIR/gen/nc_ffiFFI.h" "$OUT/headers/nc_ffiFFI/nc_ffiFFI.h"
            cp "$TMPDIR/gen/nc_ffiFFI.modulemap" "$OUT/headers/nc_ffiFFI/module.modulemap"
          '';
          # What Xcode builds either app from, beside the core.
          appSource = nixpkgs.lib.fileset.toSource {
            root = ./apple;
            fileset = nixpkgs.lib.fileset.unions [
              ./apple/Nix3Code
              ./apple/Nix3CodeUITests
              ./apple/Nix3Code.xcodeproj/project.xcproj
            ];
          };
          # Both host builds use the same local development team. Never publish an
          # ad-hoc build or accept another team selected by Xcode.
          appleSigning = ''
            export USER="''${USER:-$(/usr/bin/id -un)}" LOGNAME="''${LOGNAME:-$(/usr/bin/id -un)}"
            team=$(cat "$HOME/.nix3code/team" 2>/dev/null || cat "$HOME/.nix-code/team" 2>/dev/null || true)
            [ -n "$team" ] || { echo "put your development team id in ~/.nix3code/team" >&2; exit 1; }
            signing=(-allowProvisioningUpdates CODE_SIGN_STYLE=Automatic
              CODE_SIGN_IDENTITY="Apple Development" DEVELOPMENT_TEAM="$team")
            verify_signature() {
              /usr/bin/codesign --verify --strict "$1"
              local details
              details=$(/usr/bin/codesign -dv --verbose=4 "$1" 2>&1)
              if ! /usr/bin/grep -Fxq "TeamIdentifier=$team" <<< "$details" ||
                 ! /usr/bin/grep -q '^Authority=Apple Development:' <<< "$details"; then
                echo "Expected an Apple Development signature from the configured team on $1" >&2
                exit 1
              fi
            }
          '';
          app = pkgs.writeShellScript "nix3code-app" ''
            set -euo pipefail
            ${appleSigning}
            mkdir -p build Nix3Code/Generated
            cp "$CORE/nc_ffi.swift" Nix3Code/Generated/nc_ffi.swift
            /usr/bin/xcodebuild -create-xcframework -library "$CORE/libnc_ffi.a" \
              -headers "$CORE/headers" -output build/Nix3CodeCore.xcframework >/dev/null
            /usr/bin/xcodebuild build -project Nix3Code.xcodeproj -scheme Nix3Code \
              -configuration Release -destination 'platform=macOS,arch=arm64' \
              -derivedDataPath "$TMPDIR/derived" "''${signing[@]}" -quiet
            /usr/bin/ditto "$TMPDIR/derived/Build/Products/Release/Nix3Code.app" "$OUT/Nix3Code.app"
            verify_signature "$OUT/Nix3Code.app"
          '';
          # The same core for an iPhone. A host check: the C in its dependencies is compiled
          # for iOS by Xcode's compiler, which only the machine has; cargo is still the pinned one.
          coreIos = pkgs.writeShellScript "nix3code-core-ios" ''
            set -euo pipefail
            export PATH="${toolchainFor pkgs}/bin:$PATH"
            ${everyCargo}
            target=aarch64-apple-ios
            cargo build -p nc-ffi --lib --release --target $target ${offline}
            lib="$CARGO_TARGET_DIR/$target/release/libnc_ffi.a"
            cargo run -p nc-ffi --release --features bindgen --bin uniffi-bindgen ${offline} -- \
              generate --library "$lib" --language swift --out-dir "$TMPDIR/gen" >/dev/null
            mkdir -p "$OUT/headers/nc_ffiFFI"
            cp "$lib" "$OUT/libnc_ffi.a"
            cp "$TMPDIR/gen/nc_ffi.swift" "$OUT/nc_ffi.swift"
            cp "$TMPDIR/gen/nc_ffiFFI.h" "$OUT/headers/nc_ffiFFI/nc_ffiFFI.h"
            cp "$TMPDIR/gen/nc_ffiFFI.modulemap" "$OUT/headers/nc_ffiFFI/module.modulemap"
          '';
          # The iPhone app, signed for the phones registered with the development team. The team
          # id stays out of the repository: it is read from ~/.nix3code/team. The build number is
          # derived from what the app is built of, so a phone's installed build says which it has.
          ios = pkgs.writeShellScript "nix3code-ios" ''
            set -euo pipefail
            ${appleSigning}
            mkdir -p build Nix3Code/Generated
            cp "$CORE/nc_ffi.swift" Nix3Code/Generated/nc_ffi.swift
            hash=$( (/usr/bin/find Nix3Code Nix3Code.xcodeproj -type f -print0 | LC_ALL=C /usr/bin/sort -z \
              | /usr/bin/xargs -0 /usr/bin/shasum -a 256; /usr/bin/shasum -a 256 < "$CORE/libnc_ffi.a") \
              | /usr/bin/shasum -a 256 | /usr/bin/cut -c1-7)
            version=$((16#$hash))
            /usr/bin/xcodebuild -create-xcframework -library "$CORE/libnc_ffi.a" \
              -headers "$CORE/headers" -output build/Nix3CodeCore.xcframework >/dev/null
            /usr/bin/xcodebuild build -project Nix3Code.xcodeproj -scheme Nix3Code \
              -configuration Release -destination 'generic/platform=iOS' \
              -derivedDataPath "$TMPDIR/derived" "''${signing[@]}" CURRENT_PROJECT_VERSION="$version" -quiet
            app="$TMPDIR/derived/Build/Products/Release-iphoneos/Nix3Code.app"
            # Signed by that team and no other, whatever identities the keychain holds.
            signed=$(/usr/bin/security cms -D -i "$app/embedded.mobileprovision" \
              | /usr/bin/plutil -extract TeamIdentifier.0 raw -o - -)
            [ "$signed" = "$team" ] || { echo "signed by team $signed, not the one in ~/.nix3code/team" >&2; exit 1; }
            /usr/bin/ditto "$app" "$OUT/Nix3Code.app"
            verify_signature "$OUT/Nix3Code.app"
            echo "Nix3Code for iPhone, build $version"
          '';
        in
        {
          core = provable.lib.check {
            command = [ core ];
            inputs = source;
            shell = checkShell pkgs;
            cache = [ "CARGO_TARGET_DIR" ];
            cacheSlot = "core";
            outputs = "OUT";
          };
          app = provable.lib.check {
            command = [ app ];
            inputs = appSource;
            host = true;
            consumes.CORE = "core";
            # One Xcode build at a time: two at once have failed in the asset catalog compiler.
            exclusive = [ "xcodebuild" ];
            outputs = "OUT";
            timeout = 1800;
          };
          # Optional UI checks have no admission consumers. Run fresh because the
          # host's Xcode and simulator runtime are outside the source key.
          login-build = provable.lib.check {
            inputs = source;
            host = true;
            always = true;
            on.named = true;
            cache = [ "CARGO_TARGET_DIR" ];
            outputs = "OUT";
            timeout = 1800;
            command = [ (pkgs.writeShellScript "login-build" ''
              set -euo pipefail
              export PATH="${toolchainFor pkgs}/bin:$PATH"
              ${everyCargo}
              cargo build -p nc-server --example fixture ${offline}
              cargo build -p nc-ffi --lib --target aarch64-apple-ios-sim ${offline}
              lib="$CARGO_TARGET_DIR/aarch64-apple-ios-sim/debug/libnc_ffi.a"
              cargo run -p nc-ffi --features bindgen --bin uniffi-bindgen ${offline} -- \
                generate --library "$lib" --language swift --out-dir "$TMPDIR/gen" >/dev/null
              mkdir -p "$OUT/headers/nc_ffiFFI"
              cp "$lib" "$CARGO_TARGET_DIR/debug/examples/fixture" "$TMPDIR/gen/nc_ffi.swift" "$OUT/"
              cp "$TMPDIR/gen/nc_ffiFFI.h" "$OUT/headers/nc_ffiFFI/"
              cp "$TMPDIR/gen/nc_ffiFFI.modulemap" "$OUT/headers/nc_ffiFFI/module.modulemap"
            '') ];
          };
          ios-logins = provable.lib.check {
            inputs = nixpkgs.lib.fileset.toSource {
              root = ./.;
              fileset = nixpkgs.lib.fileset.unions [
                ./apple/Nix3Code
                ./apple/Nix3CodeUITests
                ./apple/Nix3Code.xcodeproj/project.xcproj
                ./scripts/test-ios
                ./scripts/login-lock.sh
              ];
            };
            consumes.LOGIN_BUILD = "login-build";
            host = true;
            always = true;
            on.named = true;
            exclusive = [ "xcodebuild" ];
            timeout = 900;
            notNow = 75;
            command = [ (pkgs.writeShellScript "ios-logins" ''
              export PATH="${pkgs.flock}/bin:${pkgs.jq}/bin:$PATH" NIX3CODE_GIT="${pkgs.gitMinimal}/bin/git"
              exec ${pkgs.bash}/bin/bash scripts/test-ios logins
            '') ];
          };
          core-ios = provable.lib.check {
            command = [ coreIos ];
            inputs = source;
            host = true;
            cache = [ "CARGO_TARGET_DIR" ];
            outputs = "OUT";
            timeout = 1800;
          };
          ios = provable.lib.check {
            command = [ ios ];
            inputs = appSource;
            host = true;
            consumes.CORE = "core-ios";
            exclusive = [ "xcodebuild" ];
            outputs = "OUT";
            timeout = 1800;
          };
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
            # provable-trust comes from provable's private repository, fetched at evaluation
            # with the user's SSH key as the flake input is.
            cargoLock = {
              lockFile = ./Cargo.lock;
              allowBuiltinFetchGit = true;
            };
            nativeBuildInputs = [
              pkgs.removeReferencesTo
            ]
            ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux (linuxLinker pkgs);
            # The standard library's source paths are compiled into a binary (its panic
            # messages name them), which would make the whole toolchain part of what an
            # install brings. Nothing reads them at run time.
            postInstall = "find $out -type f -exec remove-references-to -t ${rust} {} +";
            # nixpkgs' cargo hook forces the system SQLite; use the bundled one, as dev builds do,
            # so the server binary carries its own.
            preBuild = "export LIBSQLITE3_SYS_USE_PKG_CONFIG=0";
          }
          // args
        );

      # The `nix3code` binary, with the pinned agent's store path compiled in: installing it
      # brings its own `claude`, and nothing on the host's PATH is ever used.
      server =
        pkgs:
        workspaceFor pkgs {
          pname = "nix3code";
          cargoBuildFlags = [
            "-p"
            "nc-server"
            "-p"
            "nc-client"
            "--bin"
            "nix3code"
            "--bin"
            "nix3code-agent"
          ];
          NIX3CODE_PINNED_CLAUDE = "${(agents pkgs).claude}/bin/claude";
          NIX3CODE_PINNED_AGY = "${(agents pkgs).antigravity}/bin/agy";
          NIX3CODE_PINNED_CODEX = "${(agents pkgs).codex}/bin/codex";
          # And the git it makes worktrees and turn snapshots with, plus provable for devShells.
          NIX3CODE_PINNED_GIT = "${pkgs.gitMinimal}/bin/git";
          NIX3CODE_PINNED_PROVABLE = "${
            provable.packages.${pkgs.stdenv.hostPlatform.system}.provable
          }/bin/provable";
          # On Linux, pin bubblewrap for kernel-enforced agent process confinement.
          NIX3CODE_PINNED_BWRAP = pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isLinux "${pkgs.bubblewrap}/bin/bwrap";
          # `nix flake check` runs the tests.
          doCheck = false;
          meta.mainProgram = "nix3code";
        };

      # The native Linux Iced client (`nix3code-linux`), wrapped with the libraries Iced dlopens
      # at runtime (Wayland, X11 fallback, xkbcommon, Vulkan, OpenGL) plus a desktop entry.
      linuxApp =
        pkgs:
        let
          runtimeLibs = pkgs.lib.makeLibraryPath [
            pkgs.wayland
            pkgs.libxkbcommon
            pkgs.vulkan-loader
            pkgs.libGL
            pkgs.libx11
            pkgs.libxcursor
            pkgs.libxi
            pkgs.libxrandr
          ];
        in
        workspaceFor pkgs {
          pname = "nix3code-linux";
          cargoBuildFlags = [
            "-p"
            "nc-linux"
            "--bin"
            "nix3code-linux"
          ];
          nativeBuildInputs = [
            pkgs.removeReferencesTo
            pkgs.makeWrapper
          ]
          ++ linuxLinker pkgs;
          postInstall = ''
            find $out -type f -exec remove-references-to -t ${toolchainFor pkgs} {} +
            wrapProgram "$out/bin/nix3code-linux" \
              --prefix LD_LIBRARY_PATH : "${runtimeLibs}:/run/opengl-driver/lib"
            mkdir -p "$out/share/applications"
            cat > "$out/share/applications/nix3code.desktop" <<'EOF'
            [Desktop Entry]
            Type=Application
            Name=Nix3Code
            Comment=Native coding-agent environment
            Exec=nix3code-linux
            Terminal=false
            Categories=Development;IDE;
            EOF
          '';
          doCheck = false;
          meta.mainProgram = "nix3code-linux";
        };
    in
    {
      packages = forAllSystems (
        pkgs:
        agents pkgs
        // rec {
          nix3code = server pkgs;
          clis = clisFor pkgs;
          default = nix3code;
        }
        // pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          nix3code-linux = linuxApp pkgs;
        }
      );

      checks = forAllSystems (
        pkgs:
        {
          # The whole workspace: build, test, clippy (warnings are errors) and rustfmt.
          workspace = workspaceFor pkgs {
            pname = "nix3code-workspace";
            nativeCheckInputs = [ pkgs.gitMinimal pkgs.bash pkgs.zsh ];
            # The listener's tests bind 127.0.0.1.
            __darwinAllowLocalNetworking = true;
            postCheck = ''
              cargo clippy --workspace --all-targets --offline -- -D warnings
              cargo fmt --all --check
            '';
            installPhase = "touch $out";
          };
          nix3code = server pkgs;
        }
        // agents pkgs
      );

      # Project name carried in channel records so followers refuse another project's record
      # even if signed by the same key.
      provable.project = "nix3code";

      # provable's checks: `fmt`, `clippy`, `compile`, and one `tests.<binary>` for each test
      # binary, which runs again only when that binary or the recorded sessions change.
      #   nix develop -c provable prove
      provable.checks = forAllSystems (
        pkgs:
        provable.lib.cargo {
          inherit pkgs;
          src = source;
          data = testData;
          shell = checkShell pkgs;
          cargoLock = ./Cargo.lock;
          allowBuiltinFetchGit = true;
        }
        // {
          # Cargo and the flake must agree on the source used to build provable-trust.
          pin = provable.lib.cargoPin {
            inherit pkgs;
            src = nixpkgs.lib.fileset.toSource {
              root = ./.;
              fileset = nixpkgs.lib.fileset.unions [
                ./flake.lock
                ./Cargo.lock
              ];
            };
            input = "provable";
          };
        }
        // pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isDarwin (appChecks pkgs)
      );

      # What a commit must meet before it counts as main: its checks passed on both macOS and
      # Linux (signed by max-framework's own key).
      #   nix develop -c provable admit --only-judge main
      # What `provable prove --builds` builds, pushes to the binary cache and signs: the server, whose
      # closure holds the pinned agent. The cache and the signing key belong to a machine (the
      # dev shell names them); the keys here are the machines' that may build.
      provable.builds = nixpkgs.lib.genAttrs [ "aarch64-darwin" "x86_64-linux" ] (
        system:
        let
          pkgs = import nixpkgs {
            inherit system;
            config.allowUnfreePredicate = pkg: builtins.elem (nixpkgs.lib.getName pkg) unfree;
          };
        in
        {
          server = server pkgs;
          clis = clisFor pkgs;
        }
        // pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          app = linuxApp pkgs;
        }
      );
      provable.binaryCache = {
        publicKeys = [
          "m5-max-toast-build-1:uHf1KcNWBuq1v4+GXp6KslPsFmCAGI9+ldHvHjdzY+4="
          "max-framework-build-1:FVUoVHxNExNOvGs3NNL/aGX6iwuu0FeldvE7pePaYI4="
        ];
        # The cache is private. provable reaches it only as these authorities, which a machine
        # holds as a credentials file of its own (the dev shell names it).
        readAuthority = "nix-cache-read";
        writeAuthority = "nix-cache-write";
        # The key that signs what a machine builds is an authority too, where the machine has
        # it as one (the Mac: sealed to its Secure Enclave, unsealed for the one build).
        signAuthority = "nix-cache-sign";
      };

      # Keep Cargo's pin when a Provable update leaves the crate's build inputs unchanged.
      provable.takes.provable.crates = true;
      provable.targets.main = {
        # The gate signs the channel's commit as this authority and co-signs it with the
        # post-quantum ML-DSA-65 authority; followers pin both keys, so only what this gate
        # admitted is followed. Both keys live in the gating Mac's Secure Enclave.
        channelAuthority = "this-machine";
        channelCosigner = "this-machine-pq";
        channelKeys = import ./nix/channel-keys.nix;
        # Linux's check passes come from max-framework, signed with its own key.
        passAuthority = "this-machine-pq";
        passKeys = import ./nix/pass-keys.nix;
        # Allow enough time for a cold Linux check run on max-framework.
        wait = 900;
        # The gate pushes the channel there, so another machine can follow it.
        channelRemote = "origin";
        # Move the branch alongside the channel in one atomic push once admitted.
        land = {
          remote = "origin";
          branch = "main";
        };
        checks.aarch64-darwin = [
          "pin"
          "fmt"
          "clippy"
          "compile"
          "tests"
          "core"
          "app"
          "core-ios"
          "ios"
        ];
        checks.x86_64-linux = [
          "pin"
          "fmt"
          "clippy"
          "compile"
          "tests"
        ];
        # What an admitted commit offers this Mac to install: the Mac app as Xcode built it, the
        # iPhone app for it to put on the phones, the server, and the pinned agent CLIs.
        channel.aarch64-darwin = {
          app = "app";
          ios = "ios";
          server.build = "server";
          clis.build = "clis";
        };
        # And a Linux machine the Iced desktop app, the server, and the pinned agent CLIs.
        channel.x86_64-linux = {
          app.build = "app";
          server.build = "server";
          clis.build = "clis";
        };
        # The server, agent CLIs, and Linux app, built and held by the binary cache with all they run.
        # Each system's is built on a machine of that system; the gate only asks the cache for it.
        builds.aarch64-darwin = [
          "server"
          "clis"
        ];
        builds.x86_64-linux = [
          "server"
          "clis"
          "app"
        ];
      };

      devShells = forAllSystems (
        pkgs:
        let
          inherit (pkgs.stdenv.hostPlatform) isDarwin isLinux;
          rust = toolchainFor pkgs;
        in
        {
          # On macOS, Xcode supplies the C toolchain, linker and SDK (also needed for Swift and
          # UniFFI XCFrameworks); Nix's compiler wrapper would hide them.
          default = (if isDarwin then pkgs.mkShellNoCC else pkgs.mkShell) (
            {
              packages = [
                rust
                pkgs.rust-analyzer
                pkgs.cargo-nextest
                pkgs.bash
                pkgs.zsh
                pkgs.sqlite
                pkgs.nixfmt
              ]
              ++ pkgs.lib.optionals isDarwin [ pkgs.flock pkgs.jq ]
              ++ builtins.attrValues (agents pkgs)
              ++ [ provable.packages.${pkgs.stdenv.hostPlatform.system}.provable ]
              ++ pkgs.lib.optionals isLinux (linuxLinker pkgs ++ [ pkgs.pkg-config ]);

              RUST_SRC_PATH = "${rust}/lib/rustlib/src/rust/library";
              # Scripts check this to refuse running outside the dev shell (and its pinned Rust).
              # The tailnet's private binary cache, for `provable admit` (and `build` and `gate`).
              # What reaches it, signs builds and signs the channel are named credentials the
              # machine has (its routes file, which its own configuration names in
              # PROVABLE_AUTHORITIES). Nothing here is worked out on entering the shell: the
              # shell is declared, so provable's shell hook can load it.
              PROVABLE_BINARY_CACHE = "s3://nix-cache?endpoint=http://max-framework:9000&region=us-east-1&profile=nix-cache";
              NIX3CODE_DEV_SHELL = "1";
              NIX3CODE_TEST_NIXPKGS = "${nixpkgs}";
              NIX3CODE_TEST_SYSTEM = pkgs.stdenv.hostPlatform.system;
              # The pinned agents the dev server runs, by store path (never a PATH lookup).
              NIX3CODE_CLAUDE = "${(agents pkgs).claude}/bin/claude";
              NIX3CODE_AGY = "${(agents pkgs).antigravity}/bin/agy";
              NIX3CODE_CODEX = "${(agents pkgs).codex}/bin/codex";
              NIX3CODE_GIT = "${pkgs.gitMinimal}/bin/git";
              NIX3CODE_PROVABLE = "${provable.packages.${pkgs.stdenv.hostPlatform.system}.provable}/bin/provable";
            }
            // pkgs.lib.optionalAttrs isLinux {
              LD_LIBRARY_PATH = "${
                pkgs.lib.makeLibraryPath [
                  pkgs.wayland
                  pkgs.libxkbcommon
                  pkgs.vulkan-loader
                  pkgs.libGL
                  pkgs.libx11
                  pkgs.libxcursor
                  pkgs.libxi
                  pkgs.libxrandr
                ]
              }:/run/opengl-driver/lib";
            }
          );
        }
      );

      formatter = forAllSystems (pkgs: pkgs.nixfmt);
    };
}
