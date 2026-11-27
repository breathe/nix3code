# Spike: Rust core → SwiftUI through UniFFI

## Question

Can a SwiftUI app call the Rust core through UniFFI, with a fast build that Nix provides? Async
calls and streaming have to work. It has to build for macOS and the iOS simulator. A Swift edit
must not rebuild Rust. The Xcode project must use the JSON `.xcproj` format.

## Answer

**Yes.** UniFFI 0.33 proc-macros, a 50-line shell script and a 54-line hand-written
`project.xcproj` cover all of it. One multiplatform SwiftUI target builds for macOS and the iOS
simulator with `xcodebuild`, ad-hoc signed, with no team. The macOS app ran headless:

```
[spike] greeting: Hello, SwiftUI, from Rust
[spike] push tick 1
[spike] pull tick 1
…
[spike] done push=[1, 2, 3, 4, 5, 6, 7, 8, 9, 10] pull=[1, 2, 3, 4, 5, 6, 7, 8, 9, 10]
```

| Requirement | Result |
| --- | --- |
| Async fn | `fetch_greeting(name) async throws -> String`: 200 ms tokio sleep, typed error |
| Push streaming | Swift implements the foreign trait `TickListener`; Rust calls `on_tick` ten times, 100 ms apart, then `on_done`. Swift wraps it in an `AsyncStream`. |
| Pull streaming | `TickStream` object with `async next() -> UInt32?`; Swift loops `while let n = await s.next()` |
| macOS arm64 | Built, ran, logged, killed by PID |
| iOS simulator arm64 | Built (`generic/platform=iOS Simulator`), not launched |
| Swift edit doesn't rebuild Rust | Verified: lib mtimes unchanged, only `ContentView.swift` recompiled |
| JSON project | Hand-written `Spike.xcodeproj/project.xcproj`, synchronized folder, no `project.pbxproj` |

## Layout

```
core/                      Rust crate (staticlib + lib), plus a uniffi-bindgen bin behind a feature
build-core.sh              cargo → bindings → XCFramework
build/                     (ignored) headers + SpikeCore.xcframework
apple/Spike.xcodeproj/project.xcproj
apple/Spike/               synchronized folder: SpikeApp, ContentView, CoreModel, Generated/ (ignored)
```

Run it:

```sh
nix develop -c spikes/uniffi-swift/build-core.sh          # debug (default) or release
cd spikes/uniffi-swift/apple
xcodebuild build -scheme Spike -configuration Debug -destination 'platform=macOS,arch=arm64' -derivedDataPath DerivedData
xcodebuild build -scheme Spike -configuration Debug -destination 'generic/platform=iOS Simulator' -derivedDataPath DerivedData
```

## Build pipeline

1. `cargo build --lib --target aarch64-apple-darwin --target aarch64-apple-ios-sim`, both targets
   in one invocation so they build in parallel.
2. `cargo run --features bindgen --bin uniffi-bindgen -- generate --library <macOS .a> --language swift`.
   Library mode reads the metadata in the static archive, so no UDL and no host cdylib is needed.
3. Copy `spike_coreFFI.h` and `module.modulemap` into `build/headers/spike_coreFFI/`, and the Swift
   file into `apple/Spike/Generated/`. Each file is replaced only if its content changed.
4. If the headers changed, recreate the XCFramework with `xcodebuild -create-xcframework`.
   Otherwise copy the new `.a` files into the existing slices.

Xcode does not call cargo. The app depends on the XCFramework and the generated Swift file, nothing
else. That is why Swift edits never touch Rust.

## Times

M-series Mac, warm cargo registry, Xcode 27.2, Rust 1.100.0 (fenix stable).

| Step | Time |
| --- | --- |
| `nix develop -c true` (cached shell) | 0.4 s |
| Rust clean, debug, both targets (libs only) | 4.1 s |
| uniffi-bindgen binary, first build (askama, goblin, cargo_metadata…) | 12.1 s, once |
| `build-core.sh` clean total | 17.2 s |
| `build-core.sh` no-op | 0.8 s (0.5 s of it is the bindgen run) |
| Rust edit to a function body → `build-core.sh` | 1.3–1.8 s |
| …then `xcodebuild` (relink only, no Swift compile) | 1.0 s |
| Rust clean, release, both targets (proc-macros cached) | 3.0 s |
| `xcodebuild` clean, Debug, macOS | 5.5 s |
| `xcodebuild` clean, Debug, iOS simulator | 4.3–4.7 s |
| Swift-only edit, macOS | 1.4 s |
| Swift-only edit, iOS simulator | 1.6 s |
| `xcodebuild` no-op | 0.6 s |

Debug static libs are about 35 MB each and the release ones about 20 MB. The Release macOS app
binary is 2.4 MB after dead-stripping.

## The JSON project file

It is JSON5: trailing commas, kebab-case keys, short enum names. Defaults are omitted, so the whole
app project is the 54 lines in `apple/Spike.xcodeproj/project.xcproj`. I wrote it by hand from the
schema source in [apple/xcode-project-format](https://github.com/apple/xcode-project-format)
(`Sources/Library/Schema/**`, where each type's `encode(with:)` lists its keys). It parsed on the
first try. The package's `xcprojformatter` CLI is a useful validator and canonical
pretty-printer: `swift build -c release --product xcprojformatter` takes about 10 s, with no
dependencies. Output is the same data with one array item per line and build settings sorted.

```json5
"files": [
  { "kind": "folder", "path": "Spike", "target-membership": ["Spike"] },
  { "path": "../build/SpikeCore.xcframework", "target-membership": ["Spike/frameworks"] },
  …
],
"build-settings": {
  "ARCHS": "arm64",
  "SWIFT_OPTIMIZATION_LEVEL[config=Debug]": "-Onone",
  "ENABLE_DEBUG_DYLIB[config=Debug]": "YES",
},
"targets": [
  {
    "name": "Spike",
    "id": "SPIKEAPPTARGET01",
    "product": "Products/Spike.app",
    "product-type": "application",
    "build-phases": ["compile-sources", "frameworks", "resources"],
    "build-settings": { "SDKROOT": "auto", "SUPPORTED_PLATFORMS": "macosx iphonesimulator", … },
  },
],
```

Findings:

- **Membership lives on the file, not the target.** Linking the XCFramework is one line on the
  file: `"target-membership": ["Spike/frameworks"]`, meaning target `Spike`, build phase
  `frameworks`. Adding a Swift file to the synchronized folder changes nothing in the project.
- **There are no per-configuration blocks.** Configurations are just names. Debug and Release
  differences are build-setting conditions on the key, `KEY[config=Debug]`. `xcodebuild
  -showBuildSettings` confirms that they resolve.
- **References are by name.** `"Products/Spike.app"` and `"Spike/frameworks"` are name paths. An
  `id` is only needed where something outside the file refers to the object; I gave the target one.
- `xcodebuild` auto-creates the `Spike` scheme, so no `xcshareddata` is needed yet.
- Diffs are small and local. Changing a setting or adding a framework is a one-line hunk.

## Flake change

`nixpkgs`' `rustc` ships std for the host only, and there was no iOS target. I added
[fenix](https://github.com/nix-community/fenix) and replaced `pkgs.{cargo,rustc,clippy,rustfmt}`
with a single `fenix.combine` of stable cargo, rustc, clippy, rustfmt and rust-src, plus
`rust-std` for `aarch64-apple-ios` and `aarch64-apple-ios-sim` on Darwin. `RUST_SRC_PATH` now
points into that toolchain. The input uses `git+https://…?shallow=1` because
`github:nix-community/fenix` hit GitHub's unauthenticated API rate limit (HTTP 403) during lock.
The Darwin shell is still `mkShellNoCC`. The Linux shells evaluate. Rust moved from 1.99.1
(nixpkgs) to 1.100.0 (fenix stable at lock time), and `nix flake update fenix` bumps it.

## Hot reload and Previews (research only, nothing installed)

- **InjectionIII / InjectionNext.** InjectionNext (the successor to InjectionIII, by the same
  author) published 2.0.1, titled "Xcode/iOS 27", and 2.0.2RC6, titled "Xcode 27", in November. I found nothing
  specific to 27.2. It patches Swift function bodies in a running macOS or simulator app. It needs
  `-Xlinker -interposable` in Debug `OTHER_LDFLAGS`, plus `EMIT_FRONTEND_COMMAND_LINES` for
  log parsing (Xcode 16.3+), plus `.enableInjection()` / the Inject package on SwiftUI views. It
  does not work with `COMPILATION_CACHE_ENABLE_CACHING`. It cannot change stored properties or
  signatures. Rust code is never injectable: a Rust change means a relink and relaunch, which is
  about 2.3 s here. With thin Swift, a plain rebuild of about 1.5 s is close to what injection
  saves, so I would not adopt it yet.
- **Previews with the binary XCFramework.** Inferred, not run, because Previews need the Xcode
  GUI. `ENABLE_DEBUG_DYLIB=YES` (Debug) puts the app code into `Spike.debug.dylib`. `nm` shows all
  172 `uniffi_spike_core_*` symbols in that dylib and none in the stub executable, and Xcode emits
  `__preview.dylib` for the simulator build. Previews load that dylib, so the Rust code should be
  callable from a `#Preview`, and `ContentView`'s `.task` would really call Rust. Apple forum
  threads report preview failures with *static* XCFrameworks in some layouts, and Xcode 26.2+
  insists on `ENABLE_DEBUG_DYLIB` for executable targets. Open the project in Xcode once and check
  the preview canvas before relying on it. If it breaks, the usual fix is to keep previewable
  views in a framework target. Previews should get fake data instead of the live core anyway,
  which thin Swift makes easy.

## Gotchas

- **Recreating the XCFramework recompiles every Swift file.** New header mtimes invalidate the
  clang module. The script recreates the XCFramework only when the headers change, and otherwise
  copies the `.a` files into place. A Rust-internal edit then costs Xcode only a relink.
- **Put headers in a per-module subdirectory** (`Headers/spike_coreFFI/module.modulemap`). A bare
  `Headers/module.modulemap` clashes as soon as a second XCFramework exists.
- **Release defaults to `ARCHS = arm64 x86_64`.** With an arm64-only XCFramework the link fails,
  so the project sets `ARCHS = arm64`. Debug only escapes because of `ONLY_ACTIVE_ARCH`.
- **Set `ALWAYS_SEARCH_USER_PATHS = NO`**, or Xcode 27 warns about the traditional headermap.
- **Swift 6:** the generated foreign-trait protocols are `Sendable`, so implementations must be
  too. A `final class` holding an `AsyncStream.Continuation` works.
- **The tokio feature is not a runtime.** UniFFI's `async_runtime = "tokio"` wraps each future in
  `async_compat`. Anything spawned from a sync context, like the `TickStream` constructor, needs
  a runtime the crate owns (`OnceLock<Runtime>` here).
- **Cargo 1.100's new build-dir layout** (`target/debug/build/<crate>/<hash>/out/…`). Scripts
  should only read `target/<triple>/<profile>/lib*.a`, which hasn't moved.
- Building with the `bindgen` feature compiles a second, host-only copy of uniffi with the `cli`
  feature. That costs 12 s once and never touches the target libs.
- A fresh clone has no `Generated/spike_core.swift` (it's ignored), so run `build-core.sh` before
  the first `xcodebuild`.

## Recommendation for `ffi` and `apple/`

- **`ffi` crate:** a thin UniFFI facade over the core crates. Use proc-macros only (no UDL), and
  make it `staticlib` + `lib`, with the `uniffi-bindgen` bin behind a feature in the same crate. Own
  one tokio runtime in the crate. Expose long-lived streams as objects with `async next()`, which
  maps cleanly to `AsyncSequence`, cancels by dropping and needs no Swift-side adapter. Keep
  foreign traits for things Rust must *call* (platform services such as keychain or
  notifications), not for event streams. Keep the exported surface small and coarse, because every
  change to it rewrites the header and triggers a full Swift recompile.
- **Build:** keep `build-core.sh` outside Xcode, run through `nix develop -c`. Do not add an Xcode
  run-script phase that calls cargo yet. It would add about 1 s (shell plus cargo no-op) to every
  Swift build and needs script sandboxing turned off. If someone wants one-button GUI builds, a
  scheme pre-action is the place. Add the `aarch64-apple-ios` device slice when signing for
  devices comes up; the flake already provides the target.
- **`apple/`:** one multiplatform app target (`SDKROOT = auto`, `SUPPORTED_PLATFORMS`), a
  hand-maintained `project.xcproj` with synchronized folders, and the XCFramework referenced by
  relative path. Use `xcprojformatter` as an optional check (built on demand, not a dependency).
  Keep generated Swift out of git and regenerate it from the build script.
