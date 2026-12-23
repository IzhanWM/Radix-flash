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

The Rust rewrite lives next to the Swift app; see `docs/rust-migration-plan.md`. The Swift code is the parity reference (`4325316`, upstream `colinvkim/Radix` main as of 2026-12-22; the plan lists what the Rust code has not caught up with). The app's interface is Radix's own SwiftUI code, not a copy: the Rust engine runs underneath it. Swift changes for Radix Flash stay in new files (`Radix/Services/Rust*.swift`) and small hooks, so upstream still merges.

    cargo test --workspace                     # all Rust tests (Linux or macOS)
    cargo clippy --workspace --all-targets -- -D warnings
    cargo clippy --workspace --all-targets --target aarch64-apple-darwin -- -D warnings
    cargo clippy --workspace --all-targets --target x86_64-apple-darwin -- -D warnings
    cargo fmt --all
    cargo run -p radix-cli --release -- scan PATH [--bench-json]
    cargo xtask engine                                   # only the engine library, which debug builds find in target/mac (macOS)
    cargo xtask bench --path PATH [--swift-checkout UPSTREAM]   # alternating benchmark against a checkout of upstream Radix
    cargo xtask mac-app --open                           # Radix Flash: the SwiftUI app with the Rust engine (macOS, Xcode 27)

- `crates/radix-ffi` is the library the SwiftUI app loads. A finished scan stays in Rust: `FileTreeStore` reads it through `RustTree`, and `materialized` copies it for features that still run in Swift. Changing a function, a message or a layout there means changing the `Radix/Services/Rust*.swift` files and both ABI version numbers. `RustTreeTests` and `RustScanEngineTests` test that bridge.
- The Swift scan engine is gone: no scanner, rescans, change log, folder watching or permanent deletion in Swift. `ScanEngine.swift`, `IncrementalRescan.swift`, `PermanentDeletion.swift` and the `FileSystem*.swift` files only call Rust. When upstream changes its engine, port the change to `crates/`; do not merge the Swift code back.
- `crates/radix-archive` saves and opens scans for the app. Its format must stay that of `ScanArchiveTreeCodec.swift`, byte for byte readable by both.
- `crates/radix-core` and `crates/radix-charts` must stay free of macOS-only dependencies so they build and test on Linux. `radix-charts` produces plain shapes and must not depend on a UI toolkit.
- macOS-only code goes behind `#[cfg(target_os = "macos")]`. On Linux it can be type-checked with the Apple-target clippy commands, but not linked or run.
- Per-CPU tuning (`x86-64-v3` for Intel, `apple-m1` for Apple silicon) is set in `.cargo/config.toml`; do not override it in code.
- `radix-cli scan` runs the real engine (`radix-scan`, `engine: "radix-scan"`) on the POSIX backend on Linux and the `getattrlistbulk` backend on macOS. Parity with Swift fingerprints is only checked on a Mac (`cargo xtask bench --require-parity`).
