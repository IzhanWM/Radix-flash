# Radix → Rust migration plan

Status: decisions made, ready to start M0 · Scope: full rewrite of the macOS app in Rust, shipped as one cutover release.


## Change of direction (2026-12-22)

**The interface is Radix's SwiftUI app, with the Rust engine underneath.** The user chose this over an AppKit interface in Rust and over restyling egui, because Radix Flash is macOS first and has to match the original interface. This replaces every decision below that says egui, "full rewrite", or that the Swift code is deleted at cutover (M8). The egui app (`crates/radix-app`) and `cargo xtask bundle` were removed on 2026-12-23; commit `f9976e1` is the last one with them, and the M6 notes below describe them.

How it works:
- `crates/radix-ffi` builds `libradix_engine.dylib`: one blocking scan call, a cancellation flag, JSON events, and the finished tree as one binary block (`tree.rs`).
- `ScanEngine.scan` uses it through `RustScanEngine.swift` and `RustScanTree.swift` when the library is in the app's Frameworks folder. Without the library nothing can be scanned, and the app says so. `swift test` and builds from Xcode load it from `target/mac`, where `cargo xtask engine` puts it.
- `cargo xtask mac-app` builds the Xcode project unchanged, adds the library, gives the app its own name and bundle ID, and removes Radix's update feed.

Measured (2026-12-23, the user's Mac, `cargo xtask compare`, a folder of 1,294,851 files, hand-over included, median of 3 rounds): Swift 14.98 s, Rust 10.89 s, **1.38x as fast**; Rust was faster in every round. The file counts differed by one file and 4,096 bytes. The tool was writing its logs inside the scanned folder, which accounts for exactly that; it now writes them elsewhere, and a run on a folder without the project still has to confirm identical results.

Not verified: `RustScanEngineTests` (compares the two engines item by item) has not been run, nor has a scan of a whole disk or an Intel Mac.

### Moving the rest (started 2026-12-23, branch `claude/rust-core`)

The user asked for everything below the interface to move to Rust. Rust keeps the finished tree, and the Swift `FileTreeStore` is a handle to it. Since 2026-12-31 (branch `claude/rust-only`) no Swift engine code is left.

| Part | State |
| --- | --- |
| Reading the tree, removing items, opening a folder as its own scan | Rust |
| Chart layout (treemap and sunburst) | Rust |
| Search and the order of the file table (Swift passes the localized names of the kinds) | Rust |
| Rescans of changed folders, rescanning one folder | Rust (`radix_scan::rescan`, a port of `IncrementalRescan.swift`). It also reads the change log and lists the open files (`radix-platform`) |
| Expanding a grouped folder, and keeping it expanded | Rust |
| The entry for space that no file accounts for | Rust |
| Comparing scans | Rust, rows and change tree included. Filtering, sorting and the Significant view work on the finished rows in Swift, for the screen |
| Discard Pile marks in the charts | Rust |
| Saved scans | Rust: reads versions 3 to 6, writes 6. An opened scan's tree is a Rust tree too, so everything above applies to it. Details inside error messages are only in English |
| Permanent deletion | Rust (`radix_platform::deletion`). What may be deleted at all, and whether the item is the scanned one, is still checked in Swift |
| Live folder refresh | Rust watches and interprets the events; what to refresh is app state in Swift |
| Trash, access checks, preferences, recent items | Swift: thin layers over macOS frameworks and app state |
| The Swift scan engine | Removed on 2026-12-23 at the user's request: scanner, rescans, change log, folder watching and permanent deletion. `claude/rust-migration-plan` at `b80c984` is the last commit with it. Upstream's changes to it have to be ported by hand from now on |
| Trees that tests and the settings preview make | Rust: `radix_tree_new` takes the records (`FileTreeStore(madeOf:childrenByID:)`) |
| The Swift tree, search, layout, comparison and archive code | Removed on 2026-12-31 at the user's request, together with the merge of upstream `0266b0c` |

The app builds on a Mac, and all Rust tests and the engine comparison tests pass there (2026-12-23). The scanner's fault tests (`engine_faults.rs`, `rescan_faults.rs`: folders that fail, vanish or are swapped during a scan, cancellation, links between folders) are ported from Swift, whose own versions use fakes that Rust can't see.

Rust differs from the Swift engine on purpose here:
- It opens a saved scan that holds one name in both spellings of an accent. Some network volumes really have such files, and Rust can scan and save them, so refusing to open the result would lose it.
- It keeps paths, not URLs, and so not whether the URL of a link was marked as a folder's.
- Its order of names is a total order. `localizedStandardCompare` contradicts itself for a few characters, such as the ligature "ﬁ", and for numbers longer than 19 digits.
- In Turkish and Azerbaijani, search treats "I" as the capital of "i", as in other languages.

Upstream's 82 commits up to `0266b0c` were merged on 2026-12-31, with their engine changes ported. The core and its tests were compiled on Linux with stand-ins for Apple's frameworks. What failed there needs APFS, FSEvents, LaunchServices or Foundation parts that Linux lacks. The merged app has not been built or tested on a Mac yet.

Not tried yet: a scan of a whole disk, an Intel Mac, permanent deletion by hand in the app, and the speed since the tree moved to Rust and against the newer upstream.

## Decisions taken

| Question | Decision |
|---|---|
| Goal | **Performance first, including on Intel Macs** |
| Platforms | **macOS only**, macOS 14+ |
| CPU | **Universal binary.** Each slice is tuned for its CPU: `x86-64-v3` (AVX2) for Intel, `apple-m1` for Apple silicon. See [Performance plan](#performance-plan) |
| Strategy | **Full rewrite**, one switch-over release |
| GUI | **egui / eframe on the wgpu (Metal) backend** |
| `.radixscan` | **Read v3–v6, write v6** (v5 until 2026-12-23), byte-compatible with the Swift app. LZFSE goes through Apple's system `libcompression` |
| Identity | **Own identity**: app name "Radix Flash", bundle ID `io.github.izhanwm.radixflash`, own Sparkle feed and EdDSA key. Settings, recents and stats are imported once from `com.colinkim.Radix` |
| Swift reference | **Upstream `0266b0c`** (`main`, 2026-12-27; earlier `4325316`, `ab8568d`, `6c287da`). Upstream is merged from time to time, and its engine changes are ported to Rust |
| macOS testing | **GitHub-hosted runners for correctness**: Apple silicon on every PR, `macos-15-intel` nightly. **Physical Macs, one Intel and one Apple silicon, for performance gates** |

Why each choice was made is under [Decisions and rationale](#decisions-and-rationale).

## What we are porting

About 51k lines of Swift app code and 52k lines of tests (about 1,234 Swift Testing cases).

| Area | Swift lines | Nature | Port difficulty |
|---|---:|---|---|
| Scan engine and enumeration (`ScanEngine`, `BulkDirectoryEnumerator`, `AtomicDirectorySummary*`, descriptor pool, metadata loader) | ~9k | Darwin syscalls, custom parallel scheduler | **Hardest** |
| Tree model (`FileTreeStore`, `FileNodeRecord`, `ScanSnapshot`) | ~3.6k | Pure value code, CSR (compressed sparse row) arena | Medium |
| Archive (`ScanArchive*`) | ~3k | LZFSE + JSON + SHA-256, strict validation | Medium (byte-exact) |
| Comparison and projection | ~2.5k | Pure | Medium |
| Incremental rescan, FSEvents, live refresh | ~2.2k | FSEvents + pure planner | Medium-hard |
| Search, sort, browser | ~1.7k | Pure, but locale-aware collation and folding | Medium |
| Chart geometry, colours, viewport | ~3.5k | Pure maths | Medium |
| View models (`AppModel` 3.4k, Trash flow, navigation, sidebar cache, refresh) | ~7.6k | Main-actor/Combine state machines | Medium (redesign) |
| SwiftUI views and AppKit glue (`Features/*`, `Shared/*`) | ~11k | Rewrite from scratch in egui | Large |
| OS integration (Trash, permanent delete, Quick Look, Full Disk Access, drag & drop, Sparkle, defaults) | ~2.5k | AppKit / Darwin | Medium, a few sharp edges |

The full maps of each area are summarised in the [Appendix](#appendix-invariants-the-port-must-preserve).

## Target architecture

### Workspace layout

A Cargo workspace at the repo root, next to the Swift sources until cutover:

```
Cargo.toml                 workspace
crates/
  radix-core/              tree store and mutations, node records, saturating size maths,
                           hard-link/clone dedup, exclusion matcher, path containment,
                           search/sort/filter, comparison + projection + query,
                           progress model, incremental planner, navigation and Discard Pile state,
                           TextOps trait (collation, folding, formatting)
  radix-fs/                FileSystem trait + backends:
                             macos  – getattrlistbulk, openat(O_NOFOLLOW|O_RESOLVE_BENEATH),
                                      clone IDs, getmntinfo, firmlinks, FSEvents history
                             posix  – openat + fstatat; dev/test backend for Linux, not shipped
  radix-scan/              scan scheduler, descriptor pool, package classifier,
                           atomic directory summaries, volume accounting, incremental service
  radix-archive/           .radixscan read (v3–v5) / write (v5), autosave naming
  radix-charts/            sunburst + treemap layout, colours, hit-testing, viewport,
                           spatial keyboard selection; outputs plain shapes, no egui dependency
  radix-platform/          macOS services via objc2: identity-bound Trash, permanent delete,
                           reveal/open/Terminal, pasteboard, Quick Look, Full Disk Access probe,
                           volumes/Smart Locations, NSUserDefaults prefs, Sparkle
  radix-i18n/              .xcstrings loader + CLDR plural rules
  radix-app/               eframe app: AppState + controllers, views, menus, shortcuts
  radix-cli/               dev tool: scan, fingerprint, export, import, compare, bench
xtask/                     bundle .app, lipo universal binary, codesign, notarize, parity runs
parity/fixtures/           golden data exported from the Swift app
```

The Swift app in `Radix/` keeps building and shipping until the cutover release. It is deleted afterwards.

### Key crates

| Need | Crate |
|---|---|
| GUI, tables, accessibility | `eframe` with the `wgpu` renderer (Metal; OpenGL is deprecated on macOS and weaker on Intel integrated GPUs), `egui`, `egui_extras` (virtualised tables); AccessKit is built in and exposes a real macOS AX tree |
| Native menu bar | `muda` |
| AppKit / Foundation / Quick Look / FSEvents | `objc2`, `objc2-foundation`, `objc2-app-kit`, `objc2-quick-look-ui`, `objc2-core-services` |
| Syscalls | `libc` (`getattrlistbulk`, `openat`, `clonefile`, `ATTR_CMNEXT_CLONEID` are all present) |
| Concurrency | std threads + `crossbeam` channels and deques; an `Arc<AtomicBool>` cancellation token |
| Archive | Apple `libcompression` (`compression_stream`, LZFSE) through FFI on macOS: the system codec Swift uses, tuned for both CPUs. `lzfse_rust` (same stream format) only for Linux tests. Plus `sha2`, `base64`, `serde_json` with a custom formatter |
| File dialogs | `rfd` (uses `NSOpenPanel`) |
| Updates | Sparkle.framework, linked through objc2 (`SPUStandardUpdaterController`) |
| Tests and benchmarks | `rstest` (table-driven cases replace `@Test(arguments:)`), `proptest`, `criterion`, `cargo-mutants` |

Feasibility checks already done in the cloud environment:
- An eframe window renders headlessly under Xvfb.
- An LZFSE round trip works.
- Code using `objc2-app-kit` and `libc::getattrlistbulk` type-checks for `aarch64-apple-darwin`.

### Swift → Rust mapping

- **Actors and AsyncStream → threads + channels.** The scan engine keeps the Swift design:
  - one scheduler that owns the LIFO work stack and the key-ordered completion maps;
  - worker threads for enumeration, leaf batches and summaries;
  - the same worker-count formula, `clamp(cpu/2, 2, 8)` and so on;
  - cancellation checks every 64–256 items.

  The UI receives `Progress`, `Warning` and `Finished(Arc<Snapshot>)` messages.
- **`@MainActor AppModel` + Combine → one `AppState` owned by the eframe app.** `AppModel` is split into the controllers that already exist as seams:
  - navigation, which is already an immutable value type;
  - Trash flow, comparison flow, tour, presentation, sidebar cache and folder refresh.

  Background work posts results back over a channel and calls `ctx.request_repaint()`. The Swift "struct of closures" view actions (`WorkspaceActions` and similar) become a `UiAction` enum.
- **`FileTreeStore` → the same CSR arena, behind an `Arc` and immutable.** Mutations return a new store, as in Swift.
  - Memory improvement: store only each node's name and parent index, and derive full paths. Today every node carries its full path `String` plus a `URL`.
  - Fingerprints are computed over the derived paths, so parity is unaffected.
- **SwiftUI `Canvas` layers → egui `Painter`.**
  - The base chart is tessellated once per `layoutID` into a cached `egui::Mesh`.
  - Discard Pile, selection and hover overlays are drawn every frame.
  - Zoom and pan apply a transform to the cached mesh, then re-tessellate when idle.
  - Animations reuse the existing curves: 0.16 s cubic ease-out for the viewport, 0.22 s ease-in-out for layout changes.
- **Locale-sensitive text → a `TextOps` trait.**
  - The macOS implementation calls Foundation (`localizedStandardCompare`, `stringByFoldingWithOptions`, `NSByteCountFormatter`, `NSDateFormatter`) for exact parity with Swift. Child order depends on this, and child order is part of the tree fingerprint.
  - An ICU4X implementation lets the portable crates run on Linux.
- **Localisation.** Keep the three `.xcstrings` catalogs as the source of truth: 725 keys, 8 languages, 181 of them plural. A small Rust loader reads them, maps `%@` / `%lld` placeholders, and applies CLDR plural rules. Translators' workflow does not change.

## Performance plan

The bar is that the Rust app is **never slower and never uses more memory than the pinned Swift build, on either reference Mac**. It should beat Swift where the design allows. Intel Macs are the harder target:
- 2–8 cores; the 2018–2019 MacBook Air has 2 cores.
- Thermal throttling.
- Often 8 GB of RAM.
- Intel integrated GPUs driving Retina screens.

So Intel numbers gate releases, not just Apple silicon numbers.

### Build

- **Two slices, joined with `lipo`:**
  - `aarch64-apple-darwin` with `-C target-cpu=apple-m1`;
  - `x86_64-apple-darwin` with `-C target-cpu=x86-64-v3`.

  The Intel flag is safe: every Intel Mac macOS 14 supports has AVX2, BMI2 and FMA. That list is the 2018+ MacBook Air, MacBook Pro and Mac mini, the 2019 iMac, the 2017 iMac Pro and the 2019 Mac Pro. Hackintoshes with older CPUs are unsupported.
- **Release profile:** `lto = "fat"`, `codegen-units = 1`, `opt-level = 3`, split debug info to a `.dSYM` for crash symbolication.
- **PGO per slice** (`cargo-pgo`), trained on the scan and chart benchmarks. Keep it only if it wins at least 5% on the reference Macs.
- **Allocator:** benchmark the system allocator against `mimalloc` on both slices during M2, and pick per measured result.
- `x86_64-apple-darwin` is a Tier 2 Rust target. It builds fine; its tests run on the Intel CI runner and the Intel reference Mac. Don't test the Intel slice under Rosetta: Rosetta's AVX2 support depends on the macOS version.

### Scan engine

- **Scan threads run at user-initiated QoS** (`pthread_set_qos_class_self_np`), so macOS keeps them on performance cores on Apple silicon and prioritises them on Intel.
- **Worker counts:** keep Swift's formula, including the low-power and thermal halving, but tune the constants separately per architecture using M2 benchmarks. Dual-core Intel machines need fewer, busier workers.
- **No per-entry heap allocation on the hot path:**
  - reuse the 64 KiB `getattrlistbulk` buffers;
  - write names straight into a per-scan string arena;
  - send files to the scheduler in 2,048-entry batches.
- **One owner for scheduler state, with message passing between threads.** No shared locks in the enumeration loop.

### Memory

- **Compact tree:**
  - hot fields as struct-of-arrays: allocated size, parent index, child spans, flags packed into one `u32`;
  - names as `(offset, len)` into one arena;
  - full paths derived on demand.

  Swift stores a full path `String`, a `URL` and a name for every node. Target: at most 50% of Swift's peak RSS on the same scan. That headroom matters most on 8 GB Intel Macs.
- Load and save snapshots with bounded buffers. Nodes are decoded in parallel chunks, as in Swift.

### Rendering

- **wgpu/Metal backend; repaint only on input or animation.** eframe's reactive mode means no continuous redraw and no idle GPU or battery cost.
- **Build chart meshes on a worker thread.** Sunburst and treemap meshes are built off the UI thread for each `layoutID`, cancelled when superseded, and drawn as cached `egui::Mesh` data. Only the hover, selection and Discard Pile overlays are rebuilt per frame.
- **Cap segment counts** with the existing grouping (2° for the sunburst, 120 pt² for the treemap). Cull labels and tiles outside the viewport.
- **Virtualised file table:** only visible rows are formatted.
- Target: 60 fps hover, zoom and pan on a ~1M-node scan on the **Intel integrated-GPU** reference Mac at Retina resolution.

### Measuring

- **`xtask bench`** runs the pinned Swift build and the Rust build alternately: at least 5 rounds, median, same method as `tools/benchmark-rejected-probe.py`. It writes `records.json`. Workloads:
  - full scans of the fixture tree, `/Applications`, home and `/`;
  - incremental rescans;
  - snapshot export and import;
  - chart layout;
  - cold start.
- **Metrics:** wall time, CPU time, peak RSS, frame time p50/p99.
- **Reference machines:** one Intel Mac with integrated graphics (2018–2020 MacBook Pro or Mac mini) and one base Apple silicon Mac (M1/M2). Both are needed by M0. CI runners are noisy VMs, so they only track trends, not gates.
- M0 records the Swift baselines on both machines. Every milestone exit from M2 onwards includes "no regression against Swift on both machines".

## How we prove parity

1. **Port the pure test groups as Rust unit tests.**
   - Groups: tree store, dedup, exclusions, search/sort, comparison, chart geometry, navigation and Discard Pile state, the incremental planner.
   - This is roughly 20k lines of Swift tests, all with in-memory fixtures.
2. **Export golden data from the Swift app.**
   - Add one env-gated Swift test that dumps the existing builders' output into `parity/fixtures/` as JSON: `makeTestSnapshot`, `makeComparisonSnapshot`, `makeArchiveSnapshot`, chart layouts, comparison rows and projections, and sample `.radixscan` files.
   - Rust tests read these files, so geometry and comparison results must match exactly instead of being re-derived.
3. **Fingerprint the scan trees.**
   - Port `ScanResultFingerprint`: FNV-1a 64-bit over length-prefixed big-endian fields.
   - The Swift `RADIX_BENCH_FULL_SCAN_SCALING_RESULT` line already emits tree, semantic, representation and warning fingerprints. `radix-cli scan --bench-json` emits the same JSON.
   - `xtask parity` runs both apps over the same inputs and diffs the results:
     - the adversarial fixture tree from the tests;
     - `/Applications`, `~/Library` and `/`;
     - every worker count (port `tools/check-scan-worker-representation.py`).
4. **Disk-based scan tests.**
   - Port the `ScanEngineTests` family as Rust integration tests over temp directories.
   - Clone, firmlink, Finder-bit, dataless and FSEvents cases are behind `#[cfg(target_os = "macos")]`.
5. **Mutation tests.** The 15 deliberate mutations in `tools/verify-test-audit-mutations.py` become a `cargo-mutants` allowlist that CI expects to be caught.
6. **Performance.**
   - Port the `RADIX_BENCH_*` output lines and reuse `tools/benchmark-rejected-probe.py` against the Rust binary.
   - Release gate: Rust wall time and peak RSS are no worse than Swift on the same Mac.
7. **UI acceptance.**
   - The `verify-radix` recipes (scan, disk-map navigation, search and filter, Discard Pile and Trash, snapshot export/import) are the acceptance checklist.
   - Because egui exposes AccessKit through the macOS AX API, the existing AX harness can drive the Rust app once widgets carry stable AX identifiers.

## Where work can run

| Where | Can do |
|---|---|
| **Cloud sessions (Linux)** | Build and test the portable crates (`radix-core`, `radix-charts`, `radix-archive`, `radix-i18n`, and the scan engine on the posix backend). Run the egui app under Xvfb with a stub platform for screenshots. `cargo clippy --target aarch64-apple-darwin` type-checks macOS code but cannot link or run it |
| **A Mac (dev machine or macOS CI)** | Everything macOS-specific: the getattrlistbulk backend, clones, FSEvents, Trash, Quick Look, parity and benchmark runs, `.app` bundling, signing, notarisation, AX verification |

**CI.** Add `.github/workflows/rust.yml`:
- **Every PR, Linux:** fmt, clippy, portable-crate tests, and `clippy` for both `aarch64-apple-darwin` and `x86_64-apple-darwin`.
- **Every PR, macOS Apple silicon (`macos-15`):** full tests, universal `xtask bundle`, parity on fixtures.
- **Nightly, `macos-15-intel`:** full tests on the Intel slice. GitHub says this is its last Intel image, supported until about August 2027. After that, Intel tests move to the Intel reference Mac as a self-hosted runner.
- **Performance gates** run on the two physical reference Macs (see [Measuring](#measuring)), not on CI VMs.
- **Current setting (2026-12-17, at the user's request):** pushes run only the Apple silicon job, which now also runs fmt and clippy and builds the arm64 app alone. The Linux job and the universal bundle run only when the workflow is started by hand, and the Intel job and its nightly schedule are paused.

The existing Swift `tests.yml` stays until cutover.

## Milestones

Each milestone has an exit check. Effort is relative (S/M/L/XL) and based on the size of the Swift code and tests being replaced.

### M0 Foundations (M)
- Workspace, CI, lint config, `xtask`.
- **De-risk the macOS shell first.** Build a signed eframe "hello" `.app` with:
  - a `muda` menu bar;
  - Sparkle.framework linked and checking a test appcast;
  - a Quick Look panel opened from the egui window;
  - a file drag out of the egui window;
  - the AccessKit tree visible to the AX harness.

  These are the places egui and winit could fight AppKit, so they need proof before UI work starts.
- Universal build: both slices tuned per CPU, joined with `lipo`, and launched on both reference Macs.
- Port `ScanResultFingerprint`. Add the Swift golden-data exporter.
- `xtask bench` skeleton. Record **Swift baselines on the Intel and Apple silicon reference Macs**.
- Exit: a signed universal hello-world `.app` passes all five probes on both Macs, and the Swift baselines are recorded.

**Progress:**
- Done in a cloud session:
  - Cargo workspace, toolchain pin, per-CPU target flags;
  - `rust.yml` CI;
  - `ScanResultFingerprint` port in `radix-core`, checked against an independent reference implementation;
  - `radix-cli scan --bench-json`, using a placeholder walker until M2;
  - `cargo xtask bench` and `cargo xtask bundle`;
  - an eframe/wgpu shell app that reports its build and GPU backend.
- Still to do, on a Mac:
  - the menu bar, Sparkle, Quick Look, drag-out and AX probes;
  - the Swift golden-data exporter;
  - the first universal bundle run;
  - Swift baselines on both reference Macs.

### M1 Core model (L)
- Tree store with `removingSubtrees`, `replacingSubtrees`, `logicalScope` and ancestor repair.
- Node records, the shared-allocation owner accumulator and deduplicator, saturating maths.
- Exclusion matcher, path containment.
- Search, filter and sort; `CancellableSort`.
- Comparison, projection and query.
- Navigation state; Discard Pile state, including a 50-level undo.
- Exit: the ported pure tests pass on Linux and macOS, and golden comparison and tree fixtures match.

**Progress:**
- Done: path containment (`path.rs`), the exclusion matcher (`exclusion.rs`) and `CloudStorageLocation` (`cloud.rs`), with all of their Swift tests ported.
  - The matcher compares extended grapheme clusters. Case-sensitive matching uses NFC equality; case-insensitive matching uses the full Unicode case fold. When both pattern and name are ASCII, it matches on bytes.
  - The scan engine asks the file system for the volume's case policy (`FileSystem::is_case_sensitive`). The `/private` root rewrite is left to the macOS layer (M2).
- Done: the shared-allocation owner accumulator, claims, the summary type and the rebalancer's replacement pass (`shared_allocation.rs`), with the accumulator tests ported. Cooperative cancellation is `Result<(), Cancelled>` (`cancel.rs`).
  - The deduplicator tests that change a store (removal, replacement, scoping) wait for the tree store, as do `rebalancedStore` and the metadata-based claim, which moves to M2 with `NodeMetadata`.
- Done: `FileTreeStore` (`store.rs`) with the Swift compact arena and logical scopes. It covers removal, batch replacement, combining, scoping, allocated-size replacement and root-leaf updates.
  - Finder name order (`collation.rs`) uses ICU4X root collation: secondary strength with numeric ordering, then tertiary strength, then UTF-16 order as the forced-ordering tie-break. Golden fixtures from the Swift exporter must confirm it, because child order feeds the tree fingerprint.
  - `CancellableSort` (`sort.rs`) does a stable chunked merge, checking for cancellation between chunks.
  - 50 of the 52 Swift `FileTreeStore` tests are ported, plus the 5 store-dependent deduplicator tests (`tests/store_part1.rs`, `tests/store_part2.rs`). The two volume-reconciliation tests are in `tests/volume.rs`.
- Done: browser query, whole-scan search, sorting and result shaping (`browser/`, `labels.rs`), using English labels until app localization.
- Done: `ScanTarget`, `ScanOptions`, `ScanSnapshot` and its updates (`snapshot.rs`), and volume capacity accounting (`volume.rs`). Symlink resolution, mounted-volume lookup and the startup volume's name come from the macOS layer (M2).
- Done: navigation state (`navigation.rs`) and Discard Pile state with a 50-level undo history (`discard.rs`). The app model that owns them, publishes changes and runs the asynchronous table load arrives with the UI (M6).
- Done: comparison, projection and query (`comparison/`), with 48 of the 49 Swift service tests ported, plus 2 adapted browser-model tests. The two halves of a comparison run on scoped threads above 16,384 nodes. Where Swift leaves set iteration order unspecified, identity groups are processed in a fixed order.
- M1's code is in place. Still to do for the exit criteria: the golden comparison and tree fixtures from the Swift exporter, which needs a Mac.

### M2 Scan engine (XL)
- The `radix-fs` macOS backend plus the posix backend.
- Scheduler, descriptor pool (limit 128, EMFILE eviction), leaf batching (2,048).
- Package classifier, namespace and hidden filters, exclusions applied during enumeration.
- Atomic summaries: the probe with its thresholds, and the pool.
- Mount boundaries and APFS containers, firmlinks.
- Hard-link and clone correction, volume accounting ("System & Unattributed" when the gap is at least 64 MiB).
- Progress model (weights, frontier extrapolation, never regresses), warnings, cancellation.
- Per-architecture worker tuning, QoS, allocator choice.
- Exit: fingerprints match Swift on the fixture suite and on `/Applications` + home at every worker count. Wall time and peak RSS are no worse than Swift **on both reference Macs**, and RSS is at most 50% of Swift.

**Progress:**
- Done:
  - `radix-fs`: the traits, the POSIX backend, and the macOS `getattrlistbulk` backend with a per-entry fallback. The kernel calls are type-checked only; the buffer parsing is unit-tested on Linux.
  - `radix-core::progress`: the progress model.
  - `radix-scan` foundation: metadata loader with Foundation seams, package classifier, descriptor pool, entry filter, path index and resolvers, warnings, diagnostics, engine policy.
- Done:
  - Atomic directory summaries: probe, summarizer, parallel summary, pool.
  - The engine core (`radix-scan::engine`): a single scheduler thread with capped worker lanes, 2,048-entry leaf batches, package and auto-summary handling, bottom-up assembly into the compact store, finalization progress, and volume reconciliation.
  - `radix-cli scan` runs on the engine. Results are identical across repeated runs and across 1, 3 and 8 workers, for example the same tree fingerprint for `/usr/share` every time.
  - 38 engine scan tests are ported. Package tests use a test package provider instead of Foundation.
- Next:
  - Run the macOS Foundation providers on a Mac. `radix-platform` (objc2) supplies `isPackage`, resource identifiers with creation dates, important-usage capacity, the volume root, Low Power Mode and thermal state. `radix-cli` uses them. On the macOS 15 Apple silicon CI runner (commit `0d7b1ff`), all 584 tests pass. That includes the `getattrlistbulk` backend tests (bulk listing agrees with the fallback, mid-listing restart) and the Foundation provider test, and the universal bundle passes `lipo` and `codesign` checks. Not yet run on Intel; that job runs nightly. Swift parity runs still need the reference Macs.
  - macOS-only engine tests are ported in `radix-platform` and pass on the Apple silicon and Intel CI runners: APFS clones (shared storage counted once, unique resource forks, modified clones, deterministic owner under parallel traversal, opaque packages), the `/usr/libexec/cups` firmlink, and RAM-disk mounts (a foreign HFS+ volume and a same-container APFS volume become leaves with one boundary warning). The RAM-disk tests run when `RADIX_MOUNT_TESTS=1`, which both macOS CI jobs set.
  - Swift reference moved from `6c287da` to `ab8568d` (1,180 upstream commits; 40 files changed). Ported what touches existing Rust code:
    - Descriptor-pool leases use a read-write lock, so sibling directories open concurrently.
    - Legacy v3 archives load through the same ordinal tree builder as v4/v5. Malformed topology and missing node records are rejected for both, and an empty child list keeps a summarized folder's totals.
    - Comparison row and change-tree IDs no longer collide (names containing `->`, a folder named `root`).
    - The row query skips filtering when nothing filters.
    - The cloud-storage check sees `/System/Volumes/Data` paths through their firmlink; firmlinks now live in `radix_core::firmlinks`.
    - Not ported yet, because the code they touch isn't ported yet: app models (browser search scheduling, drag, sidebar, preferences), the discard overlay cache, incremental rescans, and localization. Each picks up the `ab8568d` behavior when it is ported.
  - Swift reference moved from `ab8568d` to `4325316` (5 upstream commits; 54 files, +7,313/−3,631 lines). Written without builds.
    - Ported: paths are split by byte, not `Character` (`path::remainder_below`, Swift `FilePathContainment.remainder`), in containment, exclusions, and comparison paths and filters, so files whose names start with a combining mark are no longer lost; the root may use an equivalent Unicode spelling. The allocation-overlap warning is refreshed after a folder rescan.
    - **Not ported: snapshot format v6** (`ScanArchiveTreeCodec`, `ScanArchiveTreeIO`, `ScanArchiveJSONScanner`; parallel binary frames, exact dates). Rust reads v3–v5 and writes v5, so it rejects snapshots from the current Swift app, which writes v6.
    - Not ported: comparison matching by node index (`ScanComparisonMatch`, faster).
    - Not ported: `IncrementalRescan` and `UnloggedFileChanges`, which replace `IncrementalRescanPlanner` and most of `IncrementalScanService`. Rust's `radix_scan::incremental` is a port of the replaced design. The new one also follows clones and hard links, finds changes FSEvents doesn't log, reads everything at least once a day, and rescans a folder with linked or cloned files on its own.
  - Warning texts checked against Foundation on both runners. For the scanner's `NSPOSIXErrorDomain` errors, `localizedDescription` is "The operation couldn’t be completed. " followed by Darwin's `strerror` text, for every code from 1 to 106. Rust warnings had only the `strerror` part; they now match.
  - Swift parity runs on the reference Macs.
  - More of the performance work in the plan. First pass done on Linux (4-CPU VM, warm `/usr/share`, 30,215 nodes, best of 15 in-process runs with `cargo run -p radix-scan --release --example repeat`):
    - One worker per lane: 0.25 s → 0.14 s. Four workers: 0.14 s → 0.085 s. Default limits: about 0.11 s. The bare backend walk (`radix-fs` example `walk`) takes 0.055 s.
    - Thread hand-offs were the largest cost. Directory and leaf workers now hold up to 4 tasks (one running), so they start the next task without waiting for the scheduler. A lane still runs at most its worker limit at once. Leaf batches of up to 256 entries are prepared on the scheduler thread.
    - Finder name order has an ASCII fast path, with byte weights read from ICU at start-up. A randomized test checks it against ICU on 60,000 pairs (6 million checked once). Ties among non-ASCII names use precomputed ICU sort keys. The path index uses `foldhash`. Instructions per scan went from 470M to 273M.
    - Tree fingerprints are unchanged at 1, 3 and 8 workers.
    - Second pass: leaf batches reserve only the entries left in their range (118 MB less allocation per scan), and the store's node-id index (`NodeIdIndex`) uses `foldhash`. Four workers: about 0.072 s.
    - What remains is mostly serial assembly after the traversal: sorting, deduplication and the id index. It cannot move earlier, because hard-link deduplication changes sizes at the end. On Linux the per-entry `fdopendir` buffer (32 KB) is glibc's; macOS uses `getattrlistbulk` instead.
    - Still to do: measurement on the reference Macs, where thread wake-ups and `getattrlistbulk` costs differ.
- Verified on CI Macs: Foundation's POSIX error texts (see above), and the `getattrlistbulk` layout on both Apple silicon and Intel (the `radix-fs` bulk-versus-fallback tests pass on both).

### M3 Archive and autosave (M)
- Read v3–v5 and write v5: manifest, compact `nodes.jsonl.lzfse`, `topology.json.lzfse`, warnings, stats, integrity and size caps.
- Apple-style pretty-printed JSON for the scan-options fingerprint.
- Autosave naming and the keep-both collision suffix.
- Exit: Swift → Rust and Rust → Swift imports give identical fingerprints, and the golden options hash `vrZHfBWHKFSVW/Wj90PXwF3ZDHHCphJAdnb1LmzfeT0=` is reproduced.

**Progress:**
- Done, in parallel with M1: `radix-archive` reads v3–v5 and writes v4/v5. It covers manifest and section streams, compact nodes and ordinal topology, integrity and size caps, atomic package install, autosave naming and the keep-both suffix. All 61 Swift archive tests are ported. Both pinned options hashes (`vrZHf…` and the legacy cloud-options hash) are reproduced.
- The LZFSE codec calls `libcompression` through FFI on macOS, which type-checks but hasn't been run, and uses `lzfse_rust` elsewhere.
- Must verify on a Mac before relying on cross-app archives:
  - Foundation's pretty-printed layout for **empty arrays**. Default options have no exclusion patterns, so this decides the options fingerprint of most archives.
  - The Double exponent threshold.
  - The libcompression path itself.

### M4 Incremental rescan and live refresh (L)
- FSEvents checkpoint and history replay (10 s timeout).
- The planner and its full-scan fallback matrix.
- Relist and subtree-rescan execution and splice.
- The live watcher (0.6 s latency, 4,096-event buffer), and the folder refresh controller (1 s debounce, 5 s max).
- Exit: the "incremental equals full scan" tests and the fallback tests pass on macOS.

### M5 Disk maps (L)
- Port sunburst and treemap geometry, colour resolvers, child grouping, free space and viewport maths, with golden layouts.
- egui rendering: hover, tooltips, click, double-click and centre-click semantics; arrow-key spatial selection; ⌘-scroll, pinch and drag pan; animations; Discard Pile marks; drag images.
- Mesh building off the UI thread, cached per `layoutID`; reactive repaint.
- Exit: golden layouts match, and a scan of about 1M nodes keeps 60 fps hover, zoom and pan on the **Intel integrated-GPU** reference Mac at Retina resolution.

**Progress:**
- Done, in parallel with M1: `radix-charts` with treemap and sunburst layout, renderer geometry, hit testing, child grouping, both palettes, colour branches and the free-space overlay. Sunburst arcs come out as `ScreenArc`s with a tessellated outline for the mesh builder.
- Done: viewport zoom/pan transform and its ease-out motion (`viewport.rs`), with all 15 Swift tests and the transformed-pointer treemap hit test.
- Done: treemap arrow-key selection (`spatial.rs`), with the Swift tests plus entry and tie-break cases.
- Done: tooltip placement (`tooltip.rs`), with the Swift tests.
- Done: `RadixFormatters` (`radix_core::format`). On macOS, `radix_platform::install_formatting()` installs Foundation's `ByteCountFormatter`, `DateFormatter` and percent `NumberFormatter` with Swift's settings; a macOS test compares them with Swift's own output. Elsewhere an `en_US` approximation with UTC dates is used.
- Done: Discard Pile and Moving-to-Trash chart marks (`overlay.rs`): roles, visual roots, containing ancestors, aggregate segments, the per-layout cache and the presentation's layout ID. All 13 Swift tests are ported; those that go through a chart model use the layout functions and the same cache.
- Done: the treemap chart model's synchronous core (`treemap_model.rs`): the prepared layout (paint, size labels, lookups, hit index), hover, layout versions, arrow-key candidates (entry among the shallowest tiles; free space and items moving to the Trash skipped) and cached Discard Pile marks. The Swift layout and arrow-key tests are ported. Loading layouts off the UI thread and dropping stale results is left to the app shell (M6), which owns the threads; Swift's request-coordinator tests move there.
- Done: the sunburst chart model's synchronous core (`sunburst_model.rs`): colours, hit testing, hover, ring-based arrow keys (left and right wrap around the ring, up and down move to the segment at the same angle, equal angles ordered by ID), selection highlights with their cache, the keyboard selection point and Discard Pile marks. The Swift selection, hover and highlight tests are ported.
- Done: tooltip content (`TreemapTooltipContent` in `tooltip.rs`): title, icon, size with share of the root, location path, file count, modification date or free-space detail, grouped-item count, and Discard Pile status, using the string catalog's English singular and plural forms. The three Swift tests are ported, plus singular and free-space cases.
- Done: the layout loader (`loader.rs`): each request runs on its own thread with a cancellation flag, a new request cancels the previous one, results of older requests are dropped, and the UI polls once per frame (with a repaint callback). `ChartLayoutReadiness` and `ChartLayoutPresentationState` are ported unchanged. The six presentation-state tests and the eight async request tests from both chart models are ported.
- Next: the M5 exit criteria (golden layouts, 60 fps on the Intel reference Mac) need the egui renderer (M6).

### M6 App shell and features (XL)
- Main window:
  - sidebar with Smart Locations, Recents and the Discard Pile drop target;
  - header with breadcrumbs, metric strip, warnings popover and read-only badge;
  - resizable split (0.56 default, persisted);
  - virtualised file table;
  - inspector, including the multi-selection view.
- Toolbar, all menu shortcuts, search bar and filters, Go to Path with Tab completion.
- Comparison view: Significant/All modes, kind filters, confidence banner.
- Discard Pile review, plus Trash and permanent-delete flows behind `TrashSafetyPolicy` and its cloud-storage confirmation.
- Settings (four tabs), onboarding and the guided tour (practice directory), sidebar scan cache (250k-node LRU), usage stats, read-only mode.
- Drag in (folders, `.radixscan` files), drag out (with a reconciliation rescan), and opening `.radixscan` files from Finder.
- Exit: every `verify-radix` recipe passes on the Rust app.

**Progress:**
- First slice running (checked with screenshots under Xvfb on Linux, wgpu on Mesa lavapipe):
  - `radix-flash [PATH]` scans on a worker thread with a live progress bar and Stop (`scan.rs`).
  - The disk map lays out on background threads through `radix_charts::loader` and switches between sunburst and treemap. The sunburst is drawn from a mesh cached per layout and size; the treemap draws labelled tiles.
  - Hover outlines and tooltips (the treemap uses `TreemapTooltipContent`); click selects; double-click drills into a folder; clicking the sunburst's centre goes up.
  - Breadcrumbs, a summary line, and a virtualised table of the focused folder (name, size, share, kind) that selects and drills in too.
  - An About window with the build and GPU report from M0.
- Second slice:
  - The Swift window layout: sidebar | disk map over table (resizable split, map 56 %) | inspector (300–380 pt).
  - The file table has Name, Allocated, Kind, Files and Modified columns with click-to-sort, plus a search field and kind filter for this folder or the entire scan. Whole-scan search runs in the background with Swift's 180 ms debounce, and results show their folder and can be revealed.
  - The inspector shows name and path, storage with share of parent and scan, APFS shared-storage notes, warnings, the summarized-folder note, the three largest children, and details.
  - The sidebar has Smart Locations (startup disk, home and its standard folders, Applications, other volumes, with "free of" capacity) and Recent Scans (newest first, at most 10, removable, saved in `preferences.json`). Choosing one scans it.
  - App scans use the Swift app's defaults (hidden files shown, auto-summarize on).
- Discard Pile:
  - Add with ⇧⌘L, from a table row's context menu, or from the inspector; undo and redo with ⌘Z and ⇧⌘Z.
  - Marked items leave the table, are veiled and outlined in both charts (folders containing them get a thin outline), and the inspector shows membership.
  - The sidebar button shows "N items • size" and opens the review window: per-item removal, "Remove All Marks…", and "Move to Trash…" behind a "Move to Trash?" confirmation.
  - Moving refuses the scan root, synthetic nodes and `TrashSafetyPolicy` roots, moves only top-level items through `radix_platform::move_to_trash`, drops their marks, and removes them from the snapshot.
  - Tested under Xvfb on a scratch folder with a scratch Trash: both items landed in the Trash with correct `.trashinfo` records, and the chart and table updated.
- Settings (⌘, or the toolbar button), saved in `preferences.json`:
  - Scanning: hidden files, package contents, auto-summarize large folders, and exclusions with a pattern editor and "Restore Common Patterns" (Swift's five common patterns). Changes apply to the next scan.
  - Disk Maps: detail depth (3–10 levels, default 6) and free space in volume scans; both re-lay out the open map at once.
  - General: appearance (System, Light, Dark) and "Reset Settings…", which keeps recent scans.
  - Checked under Xvfb: depth 3 shows three rings, Light applies at once, and reset restores the defaults.
- Go to Path (⇧⌘G or the toolbar button), on `radix_scan::path_resolver`:
  - Starts at the focused folder. Up to 8 completions as "ancestor › … › name" with the typed prefix marked. Arrow keys move the selection, Tab completes, a click completes, a double click or Return goes, and Escape or ✕ (with an empty field) cancels.
  - Relative paths, `..`, `~` and case-insensitive spellings resolve as in Swift. Folders with shown contents are focused; files, packages and summarized folders are revealed in their parent. The search is cleared first. Unknown paths show "This path is not available in the current scan."
  - Every key press in a frame is handled in order, so fast typing ("vi", Tab, Down ×3, Return) lands where it should. Checked under Xvfb.
- Cloud storage: adding items that are in, or contain, `~/Library/CloudStorage` or iCloud Drive to the Discard Pile, and moving them to the Trash, ask a second time with Swift's titles and warnings (`CloudStorageLocation` via `radix_core::cloud`).
- Rescan (⌘R, ⇧⌘R and the toolbar) scans the target again and keeps the focus and selection where they still exist. After a Trash move that took the focused folder, its parent is focused (Swift `postTrashFocusFallbackID`). Rescanning only the current folder waits for the incremental scan service.
- Menus (`menus.rs`): File, Edit, View, Navigate and Help with Swift's shortcuts, shown in the items. Menu items and shortcuts run the same commands: rescan, stop, Discard Pile add/review/undo/redo, search this folder or the whole scan (⌘F, ⇧⌘F), sunburst or treemap, show or hide the inspector (⌃⌘I), Go to Path, Go to Parent (⌘↑), Zoom Into Selection (⌘↓), Back to Scan Root, Settings and About. On macOS these move to the native menu bar in M7.
- The cloud confirmation, Rescan and menus were written without local builds (at the user's request); CI compiles and tests them.
- Navigation runs on `radix_core::navigation::NavigationState`: focus history with Back (⌘[) and Forward (⌘]) in the menu and beside the breadcrumbs, Swift's selection rules when focusing, and `reconciling_after_snapshot_applied` after a Trash move or rescan (a missing focus moves to its nearest surviving ancestor).
- Multi-selection: ⌘-click toggles table rows and ⇧-click extends from the primary row. The inspector then shows Swift's `InspectorMultiSelectionView`: "N Items Selected" with a folders/files/packages breakdown, the deduplicated size of the top-level items and its share of the scan, overlap and missing-item notes, shared-storage notes, the three largest items with "Show N More", and "Add to Discard Pile" for the top-level items. ⇧⌘L marks the whole selection.
- Back/Forward and multi-selection were also written without local builds; CI compiles and tests them.
- Drag to the Discard Pile: table rows drag (the whole selection when the dragged row is in it) onto the sidebar's Discard Pile button, which outlines while something is over it. A label with the item's name or "N items" follows the pointer. ⌘-click in either disk map adds an item to the selection or takes it out.
- Rescan Current Folder (⌘R): scans only the focused folder with the original scan's namespace behavior and summary depth (`subtree_scan_options`, `scan_preserving`), then splices it in with `replacing_node` and `updated_after_subtree_rescan`. At the scan root, or when shared APFS allocations are involved (they span folders), it rescans everything, as Swift does. ⇧⌘R and the toolbar's Rescan always rescan everything. As in Swift, ⌘R scans the whole folder; the relisting below belongs to Rescan Entire Scan.
- Snapshots: File > Export Snapshot… (⇧⌘E) and Import Snapshot… (⇧⌘I) run `radix_archive::ScanArchiveService` on a worker thread with a progress window and Stop. Export suggests `~/Desktop/<Swift default name>.radixscan` (local time) and keeps existing packages (` (n)` suffix). A path sheet stands in for the save and open panels until M7. An imported snapshot opens read-only: the Discard Pile refuses its items with Swift's saved-scan notice.
- Snapshot autosave (Settings > Scanning > Snapshots, Swift `autosaveSnapshot`): after each complete full scan (not folder rescans), a snapshot is saved in the background to the chosen folder with `autosave_destination` and keep-both, optionally for volume scans only. The folder is typed for now (the folder panel comes in M7); an unavailable folder shows Swift's message.
- Compare Scans (File menu, ⇧⌘D; `comparison.rs`): the setup sheet takes the current scan or a saved `.radixscan` for Earlier and Later (with swap), loads and validates them on a worker thread with Swift's messages (two different scans, same location, earlier before later), and runs `ScanComparisonService::compare`. The result replaces the workspace until "Back to Scan": Swift's headline, Earlier → Later timeline, added/reclaimed totals, coverage banner, Files/Folders/Size Changed/Warnings metrics, search and change-kind filters, and the sortable All Changes table (Item, Change, Increase, Decrease, Net Change) through `ScanComparisonRowQuery`. Swift's default Significant mode shows `significant_projection` (95 % coverage, at most 12 named items per level) as an expandable tree with Swift's change labels and status line; a remainder row or "Show All Changes" switches to All Changes filtered to that location (a clearable chip), and searching always uses All Changes. Rows have Swift's actions on the side that is the scan on screen (`currentScanNode`): Reveal in Finder (the primary action in All Changes), Show in File Browser (the primary action in the tree; it closes the comparison and selects the item in its folder) and Copy Path. Dropping saved scans on the setup sheet comes later.
- Reveal in Finder and Copy Path are also in the file table's context menu and under the inspector's path, gated like Swift for saved scans. `radix_platform::reveal` uses `open -R` on macOS (no AppKit link) and opens the parent folder elsewhere.
- Usage stats (`usage_stats.rs`): Swift `AppUsageStats`, stored as `usage-stats.json` next to the preferences with Swift's JSON keys and reference-date encoding, so the planned import from `com.colinkim.Radix` can read it as is. Complete scans (not folder rescans spliced in place, as in Swift), sunburst segment clicks and Trash moves are recorded. Settings gains the Stats tab (between Disk Maps and General) and Reset Stats in General; `AppUsageStatsStoreTests` is ported. Not yet: the empty state's Start First Scan button (M7 folder panel), the Space explored counting animation, locale-aware count grouping.
- First-launch welcome (`onboarding.rs`, Swift `OnboardingFlowView` and `SignatureMapView`): an egui modal with the animated signature map and Swift's text, shown until finished, remembered in preferences (`did_complete_onboarding`, `onboarding_page`) and reopened from Settings > General > Welcome. The Full Disk Access page is macOS-only; its status check and "Open System Settings" wait for M7, and the tour page waits for the workspace tour.
- Read-only mode (Swift `isReadOnlyMode`, Settings > General > File Cleanup): blocks marking, Discard Pile undo and redo, and Move to Trash, and drops a waiting Trash or cloud confirmation; the inspector shows Swift's "Read-only mode" notice, and Reset Settings turns it off.
- Sidebar scan cache (`scan_cache.rs`, Swift `SidebarScanCacheController` and `CompletedScanCache`): finished scans of Smart Locations and Recent Scans are kept by target and options in a 250k-node LRU budget, charged per backing tree, so choosing a row again shows it at once. A target inside a kept or shown tree is shown as a scope derived on a worker thread, which waits for discarded trees to be freed on a background release thread. Trash clears the cache and marks the shown tree stale until the moved rows are gone; folder rescans update the cached entry. The Swift cache and controller tests are ported. External file-transfer revalidation waits for drag-out transfers.
- (Replaced on 2026-12-23 by `radix_scan::rescan`; the app reads the event log in Swift.) Incremental rescans (`radix_scan::incremental`): the event-history models and provider trait, Swift's `IncrementalRescanPlanner` (events and forced source-parent relists become disjoint relists and subtree rescans, with every full-scan fallback reason), and `IncrementalScanService`, which relists directories on worker threads, reuses child folders whose identity, package and readability are unchanged, rescans subtrees, splices the results in one transaction, and checks shared APFS allocations before falling back. The Swift planner tests and the POSIX-runnable service tests are ported. Rescan Entire Scan (⇧⌘R, toolbar) now goes through the service with the current snapshot as baseline, as Swift's `startScan(baseline:)` does. On systems without an event journal, `NoEventHistory` makes rescans fall back to full scans that keep expanded folders.
- (Removed on 2026-12-23, see above.) FSEvents history (`radix_platform::FsEventHistoryProvider`, Swift `FileSystemEventHistory.swift`): checkpoints and journal replay with Swift's stream flags, 50 ms latency and 10 s limit, through a few hand-declared CoreServices, CoreFoundation and libdispatch functions. The flag mapping, path projection and event collector are portable code in `radix_scan::incremental` with Swift's tests ported; `tests/fsevents_macos.rs` covers the real journal on a Mac. App scans now go through `IncrementalScanService::scan`, so finished scans carry the checkpoint a rescan needs. It type-checks for macOS; linking and running the hand-written declarations needs a Mac. The live watcher ("Keep the current folder updated", `FileSystemChangeWatcher.swift`) is not ported.
- Next: Delete Permanently (port `PermanentDeletion`'s identity- and change-checked removal, with its tests, once builds are back), and the live folder watcher. As of 2026-12-22 the whole workspace, tests included, passes `cargo clippy --target aarch64-apple-darwin -D warnings`; the tests added since the CI change (2026-12-17) have not been run, which needs a Mac. Settings still lacks the fourth (Updates) tab, which waits for Sparkle in M7.

### M7 macOS integration and release engineering (M–L)
- Quick Look with arrow-key forwarding.
- Full Disk Access detection and the permission advisor.
- Sparkle with **our own** appcast and EdDSA key, hosted on GitHub Pages or GitHub Releases for this repo.
- All 8 languages; appearance override; AX labels everywhere.
- App icon: export `AppIcon.icon` to `.icns` once with Xcode.
- Universal binary (per-CPU slices, PGO if it pays off), hardened runtime, notarisation.
- Bundle ID `io.github.izhanwm.radixflash`; register the `.radixscan` document type and UTI under it.
- On first launch, import settings, `recentTargets` and `usageStats` once from the `com.colinkim.Radix` defaults domain, if present.
- Exit: a signed, notarised build installs next to the Swift app, imports its settings, recents and stats on first launch, and opens its `.radixscan` files.

### M8 Parity sign-off and cutover (M)
- A beta through a Sparkle beta channel, side-by-side parity and benchmark runs on several Macs (at least two Intel), and a bug bash.
- Release. Then delete `Radix/`, `RadixCoreTests/`, `Package.swift` and the Xcode project, and retire `tests.yml`.

M1 and M5 geometry can run in parallel with M2. M6 depends on M1 and M5. M3 and M4 depend on M2.

**Swift reference:** the parity oracle is the Swift app at commit `0266b0c` (moved from `4325316` on 2026-12-31, to that from `ab8568d` on 2026-12-22, and to that from `6c287da` on 2026-12-14; see below). Upstream (`colinvkim/Radix`) changes are reviewed, not merged automatically. Anything adopted lands in Rust, with its tests, and the pinned reference moves forward deliberately.

## Risks and mitigations

| Risk | Mitigation |
|---|---|
| egui looks and feels less native than SwiftUI: no native table, sheets or inspector | Accepted with the egui choice. Use the `muda` native menu bar, a macOS-like theme and system fonts, and AccessKit for VoiceOver |
| AppKit interop inside a winit window: Quick Look panel, file drag-out (`NSDraggingSource`), Sparkle | Prototype all three in M0 before any UI work. Fallback is a small Objective-C helper compiled with `cc` |
| Child order and search folding must match Foundation exactly (child order feeds the fingerprint) | Call Foundation through `TextOps` on macOS; parity tests run on macOS |
| Sibling order depends on `localizedStandardCompare` (ICU collation inside Foundation), and the order feeds fingerprints and the UI | ICU4X root collation with numeric ordering and a forced-order tie-break; verify against Swift-exported golden orderings (punctuation, digits, accents, case, CJK) before M2 parity runs |
| The scan engine is complex and concurrent; invariants depend on arrival order (hard-link owner is the lexicographically smallest path; parallel results must equal serial) | Port the invariant tests first (M1 dedup tests), then fingerprint parity at multiple worker counts |
| A big-bang rewrite delivers no user value until cutover | Pin the Swift reference. Dogfood the CLI from M2 and internal app builds from M5 |
| Half the work can only be tested on a Mac | macOS CI job from M0. Keep portable crates free of macOS dependencies so cloud sessions stay productive |
| **Fork identity.** Bundle ID `com.colinkim.Radix`, the Sparkle feed `tryradix.app/appcast.xml` and its EdDSA key belong to upstream (`colinvkim/Radix`) | Decided: own name, bundle ID and feed, with a one-time settings import. Existing Radix users are not auto-updated to this build |
| Intel performance: few cores, throttling, 8 GB RAM, integrated GPUs | Intel Mac is a release gate; per-CPU slices; per-architecture worker tuning; compact tree; Metal rendering with cached meshes |
| Intel CI disappears when GitHub retires `macos-15-intel` (about August 2027) | Intel reference Mac becomes a self-hosted runner |
| `.radixscan` byte-exactness: Apple JSON pretty-print layout (including empty arrays, unverified), ISO-8601 dates without fractions, Double `m` values | Golden files from the Swift exporter plus the pinned options hash |

## Decisions and rationale

1. **`.radixscan`: read v3–v5, write v5.** Users keep their autosaved history, and Swift and Rust builds open each other's files during the beta. Swift golden files also become test data for free. A new format would buy little: LZFSE through Apple's `libcompression` is already fast on both CPUs, and the main cost (JSON node lines) is decoded in parallel. A faster v6 can come later if benchmarks show the archive is a bottleneck.
2. **Own identity ("Radix Flash", `io.github.izhanwm.radixflash`).** Upstream's bundle ID, update feed and signing key aren't ours to use. A distinct name avoids confusion with the upstream app at tryradix.app. The name and ID are easy to change before M7.
3. **Pinned Swift reference (now `0266b0c`) instead of a freeze.** This fork doesn't ship the Swift app, so there's nothing to freeze; what matters is a stable oracle for parity tests.
4. **macOS 14+, universal binary with per-CPU tuning.** macOS 14 is the newest release that still runs on every 2018+ Intel Mac, so it keeps the most Intel machines. Raising the minimum would drop them. Each slice gets its own CPU flags, so Intel users get AVX2 code and Apple silicon users get M1-tuned code, with no generic lowest-common-denominator build.
5. **GitHub-hosted runners for correctness, physical Macs for performance.** Hosted runners are cheap and need no upkeep, but their timings are noisy. Performance gates need real hardware, and an Intel Mac with integrated graphics is the machine most likely to expose regressions. **Action needed: name the two reference Macs before M0 ends.**

## Appendix: invariants the port must preserve

These come from the Swift test suite; the test names are the ones to port first.

1. Hard links count once; the owner is the lexicographically smallest path regardless of arrival order (`testHardLinkedFilesOnlyCountAllocatedStorageOnce`, `testWinnerAndCorrectionsAreIndependentOfArrivalOrder`).
2. APFS clones are deduplicated but keep their unique resource-fork allocation (`testAPFSClonedFilesOnlyCountAllocatedStorageOnce`, `testAPFSClonePreservesUniqueResourceForkAllocation`).
3. Parallel results equal serial results, and bulk results equal Foundation results (`testParallelDirectoryTraversalMatchesSerialTraversal`, `testBulkAndFoundationScannersMatchAdversarialFixture`).
4. Children are ordered by allocated size descending, then Finder natural order (`testDirectoryChildrenAreOrderedDeterministically`).
5. Packages are leaves by default and include their nested contents (`testPackagesAreLeafNodesByDefault`).
6. Auto-summaries apply at ≥5,000 files, average ≤4 KiB, depth ≥2 (depth 1 for `node_modules` / `.pnpm`); probe limits are 40,000 / 5,000 visits (`testAutoSummaryRespectsEnabledFlagAndFileCountThreshold`).
7. Exclusions: `*` never crosses `/`, `**` works, a trailing `/` means directories only, `.DS_Store` is always excluded, and excluded bytes never roll up.
8. Symlinks are never followed; a directory swapped mid-scan is refused (`testDirectorySymlinkSwapAfterDiscoveryIsRefused`).
9. Nested mounts become leaves, firmlinks are traversed, and volume scans add "System & Unattributed" when the gap is at least 64 MiB on non-APFS volumes.
10. Size arithmetic saturates and never overflows.
11. Tree edits repair ancestor totals and re-sort children.
12. Progress never goes backwards and never reaches "finalizing" early.
13. An incremental rescan equals a full scan, with defined fallbacks for hard links, changed clones, events inside summaries, dropped or mount events, and imported or incomplete baselines.
14. Archive v5 requires all checksums and byte counts, applies size caps before and after decompression, still imports v3/v4, and rejects an options-fingerprint mismatch.
15. Comparison matches by relative path; rows never overlap; a new link or clone does not move shared allocation; moves are reported only when file identity is unambiguous; coverage warnings suppress rows.
16. Deletion safety: firmlink roots are protected (with a fallback list), Trash moves are bound to file identity, permanent delete leaves replaced or changed items alone, and read-only mode blocks everything.
17. Search is Unicode-normalised and grapheme-safe, applies the same rules in both scopes, and has exact size boundaries (KB = 1000).
18. Treemap tiles are proportional without overlap, with small siblings aggregated (<120 pt²). The sunburst top level covers 360° with children inside the parent arc and a 2° minimum. Branch colours stay stable when sort order changes.
