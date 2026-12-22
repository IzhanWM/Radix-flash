# AGENTS.md

Run core tests:

    swift test

Build the complete app (required for UI/app changes; `swift test` only covers `RadixCore`):

    xcodebuild -project Radix.xcodeproj -scheme Radix \
      -configuration Debug -destination 'platform=macOS' \
      -derivedDataPath .build/xcode-derived-data build

For manual UI testing, stop other instances and launch `.build/xcode-derived-data/Build/Products/Debug/Radix.app` directly (never target `Radix` or `com.colinkim.Radix`).

## Rust rewrite (Radix Flash)

The Rust rewrite lives next to the Swift app; see `docs/rust-migration-plan.md`. The Swift code is the parity reference (`4325316`, upstream `colinvkim/Radix` main as of 2026-12-22; the plan lists what the Rust code has not caught up with) and is not modified for the rewrite.

    cargo test --workspace                     # all Rust tests (Linux or macOS)
    cargo clippy --workspace --all-targets -- -D warnings
    cargo clippy --workspace --all-targets --target aarch64-apple-darwin -- -D warnings
    cargo clippy --workspace --all-targets --target x86_64-apple-darwin -- -D warnings
    cargo fmt --all
    cargo run -p radix-cli --release -- scan PATH [--bench-json]
    cargo xtask bench --path PATH [--swift-checkout .]   # alternating Swift/Rust benchmark
    cargo xtask bundle                                   # universal Radix Flash.app (macOS only)
    cargo run -p radix-app                               # the app (on Linux, under Xvfb)

- `crates/radix-core` and `crates/radix-charts` must stay free of macOS-only dependencies so they build and test on Linux. `radix-charts` produces plain shapes and must not depend on egui.
- macOS-only code goes behind `#[cfg(target_os = "macos")]`. On Linux it can be type-checked with the Apple-target clippy commands, but not linked or run.
- Per-CPU tuning (`x86-64-v3` for Intel, `apple-m1` for Apple silicon) is set in `.cargo/config.toml`; do not override it in code.
- `radix-cli scan` runs the real engine (`radix-scan`, `engine: "radix-scan"`) on the POSIX backend on Linux and the `getattrlistbulk` backend on macOS. Parity with Swift fingerprints is only checked on a Mac (`cargo xtask bench --require-parity`).
