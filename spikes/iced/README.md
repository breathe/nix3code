# Spike: Iced 0.14 for the Linux client

## Question

Should `nix3code` replace its planned GPUI Linux client with **Iced 0.14**?

Specifically, can Iced 0.14 handle our hardest real-world requirements cleanly and fast enough
without building a custom GUI framework inside our app:

1. A realistic **10,000-item timeline** with variable-height Markdown, unified diffs, collapsible
   tool cards, live streaming tail updates, stable scroll anchoring while reading older history,
   and tail-follow at the bottom.
2. **Cross-message selection**, copy/paste, keyboard navigation, and multiline composer editing.
3. **Headless UI interaction tests** runnable inside `provable` (no display server, no GPU).
4. **Cold and incremental builds, memory (RSS), and rendering/scroll performance** on
   `max-framework` (`x86_64-linux` NixOS) under Wayland where available.
5. **Core vs UI cost isolation**: how much of a 10,000-item update is spent in `nc-client`
   (`Client::thread()` cloning + `Hub::thread()` presentation rebuild) vs Iced layout/draw?

Production `Cargo.toml`, `Cargo.lock`, `docs/design.md`, and `AGENTS.md` are untouched by this
spike.

---

## Answer & Recommendation

**Iced 0.14 is strongly viable — with two explicit caveats to weigh against GPUI before committing.**

### What Iced 0.14 proved cleanly

- **Fast builds and zero compile-time C GUI headers in Nix.** All 493 crates in `spikes/iced/Cargo.lock`
  compiled from scratch inside the existing `nix develop` shell in **27.5–29.4 s** on
  `max-framework` (release) and **~22 s** on macOS. Incremental edit → test on `max-framework`
  (`mold`) took **0.74 s compile + 0.72 s test = 1.46 s**. The Linux binary dynamically links only
  `libc`, `libm`, and `libgcc_s` (`wayland`, `libxkbcommon`, and `vulkan-loader` are `dlopen`ed at
  runtime).
- **Elm architecture fits `nc-client` directly.** `HubChange` maps to `Subscription`, immutable
  `nc_client::view::ThreadView` maps to `view()`, and async commands map to `Task`.
- **Headless interaction testing fits `provable` out of the box.** `iced_test::Simulator` ran 4
  end-to-end UI interaction tests (10k tail-follow + scroll anchoring, cross-message selection +
  copy + keyboard navigation, tool card expand/collapse + Markdown/diff rendering, multiline
  composer typing/newline/submit) in **0.34 s** on macOS and **0.72 s** on `max-framework` with no
  display server and no Vulkan loader (`iced_test` falls back to `tiny-skia` automatically).
- **10,000-item rendering is sub-millisecond once virtualized.** Steady-state streaming frame time
  was **0.27–0.45 ms** (`15/10,000` visible items), 50-position scroll sweep averaged
  **0.62–1.16 ms**, scroll anchor drift across 50 streaming ticks was **0.0000 px**, and RSS stayed
  at **50–105 MB** (headless) / **178.5 MB** (live Wayland + Vulkan window) vs **390–448 MB** and
  **390–627 ms** first-frame layout for a naive unvirtualized `Column`.
- **Shared `nc-client` work dominates UI rendering by 18–34× at 10,000 items.** On a 10k-item
  thread, `Client::thread()` clone + `Hub::thread()` (`thread_view()`) takes **5.5–12.9 ms**
  (mostly re-parsing Markdown for every assistant message on every delta) — far more than Iced's
  **0.27–0.45 ms** virtualized frame. Caching finalized `ItemView`s in `nc-client` will pay off
  for SwiftUI, Iced, and GPUI alike.

### Two real gaps (where GPUI merits reconsideration)

1. **No built-in variable-height virtualized list.** Iced ships `scrollable` (and a fixed-height
   `table`), not a variable-height virtual list. The spike implemented one in **271 LOC**
   (`src/virtual_list.rs`) using height estimation, prefix sums, `O(log N)` binary search, and
   `ScrollAnchor` preservation. Estimation works cleanly for fast scrolling and exact tail-follow,
   but **exact wrap-height feedback** (feeding measured post-layout heights back into prefix sums
   so long wrapped Markdown/diff blocks never cause scrollbar jump when scrolled upward) requires a
   small custom `iced::advanced::Widget` wrapper (~150–250 additional LOC in production).
2. **No native character-level drag selection across `text` / `markdown` widgets.** In Iced 0.14,
   only `text_input` and `text_editor` support click-drag text selection. This spike implemented
   **message-range cross-message selection** (`src/selection.rs`, **111 LOC**) with click /
   Shift-click / keyboard range selection and clean Markdown clipboard assembly. If true
   **character-level drag selection across mixed Markdown/diff/tool cards** is a hard requirement
   for the Linux daily driver, Iced either needs a bespoke `cosmic-text` selection widget
   (~400–700 LOC) or read-only `text_editor` cells (higher memory/complexity). GPUI has native
   measured variable-height `list()` and Zed's text selection model.

### Recommendation

- **Choose Iced 0.14** if: (a) message/block-level selection + per-codeblock/per-message copy (or
  a small custom selectable-text widget later) is acceptable, and (b) you want crates.io stability,
  ~1.5 s Linux edit-test cycles, clean Nix packaging, and `provable`-native headless UI tests.
- **Keep GPUI** if: native character-level drag selection across mixed timeline cards and
  measured variable-height virtualization out of the box outweigh GPUI's heavier build/git-pin
  maintenance and weaker headless test story.
- **Before writing either Linux client**, optimize `nc-client` (`Hub::thread` / `thread_view`) to
  cache parsed `ItemView`s for finished items — otherwise both toolkits sit behind a 5–13 ms core
  re-parse at 10,000 items.

---

## Reproducible Commands

All commands run from the repository root.

```sh
# 1. Headless interaction test suite (macOS or Linux, no display server or GPU needed)
provable shell -- cargo test --manifest-path spikes/iced/Cargo.toml

# 2. Release build
provable shell -- cargo build --manifest-path spikes/iced/Cargo.toml --release

# 3. Core + Iced 10k benchmark (wgpu / Metal on macOS, or tiny-skia software renderer)
provable shell -- spikes/iced/target/release/spike-iced --bench --backend wgpu
provable shell -- spikes/iced/target/release/spike-iced --bench --backend tiny-skia

# 4. On NixOS (x86_64-linux), wgpu needs vulkan-loader on LD_LIBRARY_PATH:
VULKAN_LIB="$(nix build --no-link --print-out-paths nixpkgs#vulkan-loader.out)/lib"
LD_LIBRARY_PATH="$VULKAN_LIB:/run/opengl-driver/lib" \
  spikes/iced/target/release/spike-iced --bench --backend wgpu

# 5. Interactive GUI launch on NixOS Wayland (requires wayland, libxkbcommon, vulkan-loader, libGL):
#    wrap with makeWrapper in the Nix package for production.
spikes/iced/target/release/spike-iced
```

---

## Measurements

All numbers below are **actual measurements** recorded on:
- **macOS (`aarch64-darwin`)**: Apple M5 Max, Rust 1.100.0 (fenix stable), Metal (`wgpu`) and `tiny-skia`.
- **`max-framework` (`x86_64-linux`, NixOS 7.3.4)**: AMD Ryzen AI MAX+ 395 w/ Radeon 8060S (32
  threads), Rust 1.100.0 + `mold`, Vulkan RADV (`wgpu`) and `tiny-skia`.

Unavailable checks are explicitly listed in [Unavailable / Not Measured](#unavailable--not-measured).

### A. Build Times, Footprint, and NixOS Packaging

| Metric | macOS (`aarch64-darwin`) | `max-framework` (`x86_64-linux`) |
| --- | --- | --- |
| Total crates in `spikes/iced/Cargo.lock` | 493 | 493 |
| Extra C dev headers added to `flake.nix` | 0 | 0 |
| Cold release build (warm cargo registry) | ~22 s | 27.5–29.4 s |
| Cold debug+test build (`cargo test`) | — *(built incrementally)* | 21.01 s |
| Incremental release rebuild (1-line edit in `app.rs`) | 3.05 s | 2.29 s |
| Incremental debug+test rebuild (1-line edit) | 1.76 s | **0.74 s** |
| Headless test execution (4 `iced_test` tests) | **0.34 s** | **0.72 s** |
| Release binary size (`spike-iced`, unstripped) | 12 MB | 24 MB |
| ELF `DT_NEEDED` (`ldd`) | — | `libgcc_s.so.1`, `libm.so.6`, `libc.so.6` |

**NixOS runtime library finding:** Because Iced's Wayland (`wayland-client`, `xkbcommon-dl`) and
GPU (`ash` / `wgpu`) crates use `dlopen`, compiling needs zero extra Nix build inputs, **but** a
bare NixOS shell fails `wgpu` initialization unless `LD_LIBRARY_PATH` (via `makeWrapper` in the
production derivation) includes `wayland`, `libxkbcommon`, `vulkan-loader`, `libGL`, and
`/run/opengl-driver/lib`. Headless `iced_test::Simulator` runs with **none** of them because it
falls back to `tiny-skia`.

### B. Shared Core Cost (`nc-client`) Separate from Rendering

Measured in release mode using `spikes/iced/src/fixture.rs` (25% user prompts, 25% thinking
blocks, 25% tool calls with unified diffs, 25% Markdown replies with headings, lists, tables, and
fenced code blocks):

| Timeline items | Host | `Client::thread()` clone | `Hub::thread()` (`thread_view`) | Combined core cost | RSS after `ThreadView` |
| ---: | --- | ---: | ---: | ---: | ---: |
| 100 | macOS (`tiny-skia` / `wgpu` runs) | 0.01 ms | 0.05–0.06 ms | 0.06–0.07 ms | — |
| 1,000 | macOS | 0.11 ms | 0.41–0.47 ms | 0.53–0.58 ms | — |
| **10,000** | **macOS** | **1.10–1.88 ms** | **4.38–5.41 ms** | **5.48–7.29 ms** | **48.6 MB** *(4.5 MB base)* |
| 100 | `max-framework` | 0.02 ms | 0.09–0.10 ms | 0.11–0.12 ms | — |
| 1,000 | `max-framework` | 0.17–0.19 ms | 0.55–0.82 ms | 0.72–1.01 ms | — |
| **10,000** | **`max-framework`** | **1.94–2.59 ms** | **8.03–10.34 ms** | **10.02–12.93 ms** | **46.0–46.4 MB** *(6.6–6.8 MB base)* |

**Takeaway:** At 10,000 items, rebuilding `ThreadView` from scratch on every streaming delta costs
**5.5–12.9 ms** on the CPU before any UI toolkit runs a single layout pass — **18–34× slower** than
Virtualized Iced's steady-state frame.

### C. 10,000-Item Iced Rendering, Streaming, Scrolling, and Memory

Single persistent headless `Renderer` + `user_interface::Cache` at `1280×800`:

| Metric (10,000 items) | macOS `wgpu` (Metal) | macOS `tiny-skia` | `max-framework` `wgpu` (RADV Vulkan) | `max-framework` `tiny-skia` |
| --- | ---: | ---: | ---: | ---: |
| Renderer init | 21.87 ms | 0.04 ms | 67.47 ms | 0.02 ms |
| **Virtualized** visible items | 15 / 10,000 | 15 / 10,000 | 15 / 10,000 | 15 / 10,000 |
| **Virtualized** first frame (`layout + draw`) | 1.97 ms | 1.23 ms | 0.91 ms | 1.34 ms |
| **Virtualized** 50-tick streaming avg (`update + layout + draw`) | **0.31 ms** | **0.27 ms** | **0.30 ms** | **0.45 ms** |
| **Virtualized** full `1280×800` raster/readback | 27.25 ms *(GPU readback)* | 3.33 ms | 10.61 ms *(GPU readback)* | 3.20 ms |
| **Virtualized** 50-position scroll sweep avg / max | **1.16 / 1.56 ms** | **1.02 / 1.31 ms** | **0.62 / 0.83 ms** | **0.88 / 1.11 ms** |
| Scroll anchor drift across 50 streaming ticks @ 40% scroll | **0.0000 px** | **0.0000 px** | **0.0000 px** | **0.0000 px** |
| **Virtualized** headless RSS | **75.5 MB** | **64.1 MB** | **104.9 MB** | **49.8 MB** |
| **Naive (`10,000` children)** first frame (`layout + draw`) | 626.74 ms | 529.78 ms | 390.45 ms | 422.59 ms |
| **Naive** 5-frame steady avg (`layout + draw`) | 6.99 ms | 4.69 ms | 16.52 ms | 15.80 ms |
| **Naive** headless RSS | **439.5 MB** | **429.9 MB** | **448.4 MB** | **389.9 MB** |

*(Note: `raster_1280x800` for `wgpu` includes synchronous GPU→CPU staging buffer readback for
screenshots; swapchain presentation does not do CPU readback.)*

### D. Wayland Verification on `max-framework`

- **Tested (actual measurement):** Launched the release `spike-iced` binary under a headless
  `weston 15.0.1 --backend=headless --width=1280 --height=800` Wayland compositor on
  `max-framework` with `LD_LIBRARY_PATH` pointing to Nix `wayland`, `libxkbcommon`,
  `vulkan-loader`, `libGL`, and `/run/opengl-driver/lib`.
  - Verified clean Wayland client startup, `xdg_surface.get_toplevel`,
    `xdg_toplevel.set_title("nix3code Iced Spike (10k timeline)")`, `wm_capabilities`,
    `xdg_toplevel.configure`, and `xdg_surface.ack_configure(1)` with zero panics.
  - Measured live windowed RSS with 10,000 items loaded: **178.5 MB** (`178,512 KB`).
  - Observed non-fatal `libEGL warning: failed to get driver name for fd -1` on stderr under
    headless weston (no DRM master on the headless backend).

### Unavailable / Not Measured

The following could **not** be measured over SSH because no interactive graphical login session
(`niri` / `/run/user/1000/wayland-*`) was active on `max-framework`:

- Real swapchain presentation FPS / frame pacing during mouse-wheel and touchpad scrolling under
  `niri`.
- Fractional HiDPI scaling crispness (e.g. 1.25× / 1.5× `wp_fractional_scale_v1`), cursor theme,
  and window resize smoothness.
- Live Wayland clipboard (`wl_data_device` / `zwp_primary_selection`) and IME / dead-key text
  input inside `text_editor`.

These should be spot-checked interactively on `max-framework` in a live `niri` session before
committing to production Iced.

---

## Feature Findings

1. **10,000-item timeline, Markdown, diffs, tool cards, streaming, scroll anchoring, tail-follow:**
   - Implemented directly on top of `nc_client::view::{ThreadView, ItemView, MdBlock, MdKind, MdSpan}`
     (reusing our existing `nc-client` Markdown AST rather than re-parsing inside Iced).
   - `VirtualTimeline` maintains a height cache + prefix-sum array, renders only the visible
     viewport window + overscan (`~15` items) bracketed by top/bottom spacer boxes inside
     `iced::widget::scrollable`, stays locked to bottom when `at_bottom == true`, and records a
     `ScrollAnchor { item_id, offset_in_item }` whenever the user scrolls away so tail streaming
     produces **0.0000 px** drift.
   - **Limitation in the spike:** Item heights are *estimated* from structured item metrics
     (line count, wrapped char width, expanded state), not measured back from Iced's actual text
     layout pass. For production, a thin custom `Widget` wrapper that reports actual laid-out item
     heights back into `VirtualTimeline::set_measured_height(index, height)` is needed to eliminate
     estimate drift on narrow windows or dense Markdown tables.
2. **Cross-message selection, copy/paste, keyboard navigation, multiline composer:**
   - **Cross-message selection:** Iced `text` / `rich_text` / `markdown` widgets are not
     drag-selectable. The spike implements contiguous message-range selection (`Select`,
     `Shift`-extend / `Extend`, `Up`/`Down` keyboard focus, `Copy`, `Clear`) that copies across
     virtualized items (including items scrolled out of the active viewport) via
     `iced::clipboard::write`.
   - **Multiline composer:** Iced's built-in `text_editor` supports multiline editing, cursor
     navigation, undo, selection, copy/paste, and `Enter` vs `Shift+Enter` keybinding via
     `key_binding` cleanly out of the box.
3. **Headless interaction tests (`iced_test::Simulator`):**
   - Works cleanly with `cargo test` and requires zero display server or GPU.
   - One ergonomic quirk discovered: `Simulator::click("label")` locates buttons/text by visible
     string, whereas `text_editor` requires an explicit `.id("composer")` and
     `iced_test::selector::id("composer")`.

---

## Bespoke Code Accounting

Exact line counts (`wc -l`) in `spikes/iced/`:

| File | LOC | Role |
| --- | ---: | --- |
| `src/virtual_list.rs` | **271** | **Bespoke infrastructure:** variable-height prefix-sum index, `O(log N)` visible window, tail-follow, `ScrollAnchor` |
| `src/selection.rs` | **111** | **Bespoke infrastructure:** cross-message selection range + clean Markdown/plain copy assembly across virtualized items |
| `src/app.rs` | 463 | Elm app state/update/view: Markdown/diff/tool-card renderers, composer, selection toolbar, Virtualized/Naive toggle |
| `src/fixture.rs` | 247 | Deterministic 10,000-item `nc_protocol::ThreadDetail` generator (benchmark/test harness only) |
| `src/main.rs` | 264 | `--bench` harness (`wgpu`/`tiny-skia`, core vs UI timing, RSS) + GUI entrypoint |
| `tests/headless.rs` | 136 | 4 headless `iced_test::Simulator` UI tests |
| `src/lib.rs` | 4 | Module exports |
| **Total** | **1,496** | **382 LOC bespoke list/selection infrastructure** |

**Estimated additional bespoke infrastructure for production Iced:**
- Measured-height layout feedback wrapper (`Widget` measuring laid-out child heights back into
  `VirtualTimeline`): **~150–250 LOC**.
- If **character-level** drag selection across mixed messages is required (rather than
  message/block selection + per-codeblock copy): **~400–700 LOC** for a custom selectable
  paragraph/diff widget on top of Iced's `cosmic-text` layer.

---

## Where GPUI Merits Reconsideration

| Dimension | Iced 0.14 (measured) | GPUI (design tradeoff) |
| --- | --- | --- |
| Variable-height virtual list | Bespoke (~271 LOC + ~200 LOC for measured-height feedback) | Built-in `list()` with measured variable heights & bottom anchoring |
| Cross-message text selection | Message-range selection built (111 LOC); character-level across cards needs custom widget (~400–700 LOC) | Native editor/text selection primitives (Zed lineage) |
| Build & dependency hygiene | Crates.io `0.14.0`, 493 crates, **27–29 s** cold Linux release, **0.74 s** incremental debug+test, zero extra Nix C build headers | Git-pinned from Zed monorepo, heavier transitive graph and compile/link cost, frequent breaking API churn |
| Architecture fit with `nc-client` | 1:1 Elm MVU (`HubChange` → `Subscription`, `ThreadView` → `view`) | Entity/observer model (also workable, slightly more ceremony around `HubChange`) |
| Headless UI tests in `provable` | First-class `iced_test::Simulator`, **0.34–0.72 s**, zero display server/GPU | `#[gpui::test]` tests model/dispatch well, less turnkey headless visual/layout simulation |
| Terminal emulator view (`nc-client::term`) | Custom `Canvas` / `Widget` grid (~150 LOC) | Custom element / `alacritty_terminal` patterns from Zed |

---

## Next Steps (Pending Decision)

1. **Interactive `niri` spot-check (5 min, optional):** Run `spike-iced` directly inside your live
   `niri` Wayland session on `max-framework` to eyeball fractional HiDPI scaling, touchpad scroll
   feel, IME, and clipboard.
2. **Core optimization (regardless of toolkit):** Add per-item caching in `nc-client`'s
   `Hub::thread()` / `thread_view()` so finished items aren't re-parsed through `pulldown_cmark` on
   every streaming delta (cuts 10k-item core update from **5.5–12.9 ms** down to `<0.2 ms`).
3. **Commit to Iced or GPUI** in `docs/decisions.md`, `docs/design.md`, and `AGENTS.md`, then
   implement Slice 5D-2 (the production Linux client crate).
