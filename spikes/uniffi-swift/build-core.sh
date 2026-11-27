#!/usr/bin/env bash
# Build the Rust core for macOS + iOS simulator, generate Swift bindings, package an XCFramework.
# Run inside the dev shell: nix develop -c spikes/uniffi-swift/build-core.sh [debug|release]
set -euo pipefail

profile="${1:-debug}"
here="$(cd "$(dirname "$0")" && pwd)"
core="$here/core"
out="$here/build"
gen="$out/bindings"
xcf="$out/SpikeCore.xcframework"
swift_dst="$here/apple/Spike/Generated/spike_core.swift"
targets=(aarch64-apple-darwin aarch64-apple-ios-sim)   # same order as the slices below

cargo_profile="$profile"
[[ "$profile" == debug ]] && cargo_profile=dev

cd "$core"
target_args=()
for t in "${targets[@]}"; do target_args+=(--target "$t"); done
cargo build --lib --profile "$cargo_profile" "${target_args[@]}"

libs=()
for t in "${targets[@]}"; do libs+=("$core/target/$t/$profile/libspike_core.a"); done

# Bindings come from the metadata embedded in the library itself ("library mode").
cargo run --quiet --features bindgen --bin uniffi-bindgen -- \
  generate --library "${libs[0]}" --language swift --out-dir "$gen.tmp" >/dev/null

# Only replace outputs whose content changed, so Xcode sees no new inputs on a Rust-internal edit.
replace_if_changed() { cmp -s "$1" "$2" || { mkdir -p "$(dirname "$2")"; cp "$1" "$2"; }; }

headers="$out/headers/spike_coreFFI"   # a per-module subdirectory avoids module.modulemap clashes
replace_if_changed "$gen.tmp/spike_coreFFI.h" "$headers/spike_coreFFI.h"
replace_if_changed "$gen.tmp/spike_coreFFI.modulemap" "$headers/module.modulemap"
replace_if_changed "$gen.tmp/spike_core.swift" "$swift_dst"
rm -rf "$gen.tmp"

# Recreate the XCFramework only when the C interface changes. Otherwise swap the static libraries in
# place: fresh header mtimes would make Xcode recompile every Swift file that imports the module.
slices=(macos-arm64 ios-arm64-simulator)
if [[ -d "$xcf" ]] && diff -rq "$out/headers" "$xcf/${slices[0]}/Headers" >/dev/null; then
  for i in "${!libs[@]}"; do replace_if_changed "${libs[$i]}" "$xcf/${slices[$i]}/libspike_core.a"; done
  exit 0
fi

rm -rf "$xcf"
xcf_args=()
for lib in "${libs[@]}"; do xcf_args+=(-library "$lib" -headers "$out/headers"); done
xcodebuild -create-xcframework "${xcf_args[@]}" -output "$xcf" >/dev/null
echo "wrote $xcf"
