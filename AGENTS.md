# AGENTS.md

Run core tests (they scan with the Rust engine, so build that first):

    cargo xtask engine
    swift test

Build the complete app (required for UI/app changes; `swift test` only covers `RadixCore`):

    xcodebuild -project Radix.xcodeproj -scheme Radix \
      -configuration Debug -destination 'platform=macOS' \
      -derivedDataPath .build/xcode-derived-data build

For manual UI testing, stop other instances and launch `.build/xcode-derived-data/Build/Products/Debug/Radix.app` directly (never target `Radix` or `com.colinkim.Radix`).

## Rust rewrite (Radix Flash)

Radix Flash is Radix's own SwiftUI interface with a Rust engine underneath; see `docs/rust-migration-plan.md`. The Swift code holds the interface, app state and thin layers over macOS frameworks. Everything else is in `crates/`: scans, rescans, the tree, search and table order, chart layout, comparisons, saved scans, volume capacity, folder watching and permanent deletion. There is no Swift engine to fall back on.

The last merge of upstream (`colinvkim/Radix`) is `0266b0c` (2026-12-27). When merging a newer one, port changes to engine files to `crates/` with their tests, and do not bring the Swift files back. Other Swift changes for Radix Flash stay in new files (`Radix/Services/Rust*.swift`) and small hooks, so upstream still merges.

    cargo test --workspace                     # all Rust tests (Linux or macOS)
    cargo clippy --workspace --all-targets -- -D warnings
    cargo clippy --workspace --all-targets --target aarch64-apple-darwin -- -D warnings
    cargo clippy --workspace --all-targets --target x86_64-apple-darwin -- -D warnings
    cargo fmt --all
    cargo run -p radix-cli --release -- scan PATH [--bench-json]
    cargo xtask engine                                   # only the engine library, which debug builds find in target/mac (macOS)
    cargo xtask bench --path PATH [--swift-checkout UPSTREAM]   # alternating benchmark against a checkout of upstream Radix
    cargo xtask mac-app --open                           # Radix Flash: the SwiftUI app with the Rust engine (macOS, Xcode 27)

- `crates/radix-ffi` is the library the SwiftUI app loads. A finished scan stays in Rust: `FileTreeStore` is a handle to it (`RustTree`), and records become Swift values only when something reads them. Changing a function, a message or a layout there means changing the `Radix/Services/Rust*.swift` files and both ABI version numbers. Every test that makes a tree goes through that bridge, `RustScanEngineTests` and `FileTreeStoreTests` most directly.
- `ScanEngine.swift`, `IncrementalRescan.swift`, `FileBrowserSearch.swift`, `FileBrowserResults.swift`, `ScanComparisonService.swift`, `ScanArchiveService.swift`, `VolumeCapacityAccounting.swift`, `PermanentDeletion.swift` and the `FileSystem*.swift` files only call Rust, as do `TreemapLayout` and `SunburstLayout` in the `*Geometry.swift` files.
- Text must compare as it does in Swift: `folding.rs` follows Foundation's `folding(options:)`, `collation.rs` its `localizedStandardCompare`, and IDs and paths that spell accents differently are equal (`node_ids.rs`).
- `crates/radix-archive` saves and opens scans for the app. It writes version 6 and reads 3 to 6. Radix must be able to open its files and the other way around, byte for byte (`ScanArchiveTreeCodec.swift` in upstream).
- `crates/radix-core` and `crates/radix-charts` must stay free of macOS-only dependencies so they build and test on Linux. `radix-charts` produces plain shapes and must not depend on a UI toolkit.
- macOS-only code goes behind `#[cfg(target_os = "macos")]`. On Linux it can be type-checked with the Apple-target clippy commands, but not linked or run.
- Per-CPU tuning (`x86-64-v3` for Intel, `apple-m1` for Apple silicon) is set in `.cargo/config.toml`; do not override it in code.
- `radix-cli scan` runs the real engine (`radix-scan`, `engine: "radix-scan"`) on the POSIX backend on Linux and the `getattrlistbulk` backend on macOS. Parity with Swift fingerprints is only checked on a Mac (`cargo xtask bench --require-parity`).
Any test program that renders Radix views (benchmarks, screenshots, image comparisons) must record the same SDK as the app, or macOS gives it the pre-macOS 26 design and the results are not about the real app. SwiftPM records the minimum version (14.0) instead. Fix each binary before running it, and check it:

    vtool -set-build-version macos 14.0 "$(xcrun --show-sdk-version)" -replace -output Bench.fixed Bench
    codesign -f -s - Bench.fixed
    vtool -show-build Bench.fixed   # sdk must match Radix.app, not 14.0

Users on macOS 14 and 15 see the older design, so check that one as well, and say which design a result comes from.
