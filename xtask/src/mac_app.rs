//! `cargo xtask mac-app`: build Radix Flash.
//!
//! Builds the Xcode project unchanged, adds the Rust engine
//! (`crates/radix-ffi`) to the app's Frameworks folder, gives the copy its
//! own identity and signs it ad hoc. macOS only; needs Xcode 27.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use clap::{Args, ValueEnum};

const APP_NAME: &str = "Radix Flash";
const BUNDLE_ID: &str = "io.github.izhanwm.radixflash";
const APPLE_SILICON: &str = "aarch64-apple-darwin";
const INTEL: &str = "x86_64-apple-darwin";
const LIBRARY: &str = "libradix_engine.dylib";

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Arch {
    /// Apple silicon and Intel in one binary.
    Universal,
    /// Apple silicon only.
    Arm64,
    /// Intel only.
    X86_64,
}

impl Arch {
    pub const fn targets(self) -> &'static [&'static str] {
        match self {
            Self::Universal => &[APPLE_SILICON, INTEL],
            Self::Arm64 => &[APPLE_SILICON],
            Self::X86_64 => &[INTEL],
        }
    }
}

/// This Mac's CPU.
pub const NATIVE: Arch = if cfg!(target_arch = "aarch64") {
    Arch::Arm64
} else {
    Arch::X86_64
};

#[derive(Debug, Args)]
pub struct MacAppArgs {
    /// Which CPUs to build for. Defaults to this Mac's.
    #[arg(long, value_enum)]
    arch: Option<Arch>,
    /// Xcode configuration.
    #[arg(long, default_value = "Release")]
    configuration: String,
    /// Open the app when it is built.
    #[arg(long)]
    open: bool,
}

pub fn run(args: &MacAppArgs) -> Result<(), String> {
    if !cfg!(target_os = "macos") {
        return Err("mac-app needs macOS and Xcode 27".into());
    }
    let root = crate::workspace_root();
    let targets = args.arch.unwrap_or(NATIVE).targets();

    let library = build_engine(&root, targets)?;
    let built = build_app(&root, targets, &args.configuration)?;

    let app = root.join("target/mac").join(format!("{APP_NAME}.app"));
    if app.exists() {
        fs::remove_dir_all(&app).map_err(|error| format!("{}: {error}", app.display()))?;
    }
    // `ditto` keeps the symlinks and permissions inside Sparkle.framework.
    run_command(Command::new("ditto").arg(&built).arg(&app), "ditto")?;
    let frameworks = app.join("Contents/Frameworks");
    fs::create_dir_all(&frameworks).map_err(|error| error.to_string())?;
    fs::copy(&library, frameworks.join(LIBRARY)).map_err(|error| error.to_string())?;
    set_identity(&app.join("Contents/Info.plist"))?;

    // Ad hoc, without the hardened runtime: that would refuse a library
    // that has no signing team.
    run_command(
        Command::new("codesign")
            .args(["--force", "--deep", "--timestamp=none", "--sign", "-"])
            .arg(&app),
        "codesign",
    )?;
    println!("built {}", app.display());
    if args.open {
        run_command(Command::new("open").arg(&app), "open")?;
    }
    Ok(())
}

/// Builds the library for this Mac and leaves it in `target/mac`.
pub fn run_engine() -> Result<(), String> {
    if !cfg!(target_os = "macos") {
        return Err("engine needs macOS".into());
    }
    let library = build_engine(&crate::workspace_root(), NATIVE.targets())?;
    println!("built {}", library.display());
    Ok(())
}

pub fn run_command(command: &mut Command, what: &str) -> Result<(), String> {
    let status = command.status().map_err(|error| format!("{what}: {error}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{what} failed ({status})"))
    }
}

/// Builds the engine for each target and joins the results.
pub fn build_engine(root: &Path, targets: &[&str]) -> Result<PathBuf, String> {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let mut slices = Vec::new();
    for target in targets {
        run_command(
            Command::new(&cargo).current_dir(root).args([
                "build",
                "--release",
                "--package",
                "radix-ffi",
                "--target",
                target,
            ]),
            "cargo build",
        )?;
        slices.push(root.join("target").join(target).join("release").join(LIBRARY));
    }
    let output = root.join("target/mac");
    fs::create_dir_all(&output).map_err(|error| error.to_string())?;
    let library = output.join(LIBRARY);
    let mut lipo = Command::new("lipo");
    lipo.arg("-create").args(&slices).arg("-output").arg(&library);
    run_command(&mut lipo, "lipo -create")?;
    Ok(library)
}

/// Builds the Xcode project and returns the app it made.
fn build_app(root: &Path, targets: &[&str], configuration: &str) -> Result<PathBuf, String> {
    let derived_data = root.join(".build/xcode-derived-data");
    let archs: Vec<&str> = targets
        .iter()
        .map(|target| {
            if target.starts_with("aarch64") {
                "arm64"
            } else {
                "x86_64"
            }
        })
        .collect();
    run_command(
        Command::new("xcodebuild")
            .current_dir(root)
            .args([
                "-project",
                "Radix.xcodeproj",
                "-scheme",
                "Radix",
                "-configuration",
            ])
            .arg(configuration)
            .args(["-destination", "generic/platform=macOS", "-derivedDataPath"])
            .arg(&derived_data)
            .arg("build")
            .arg(format!("ARCHS={}", archs.join(" ")))
            .args(["ONLY_ACTIVE_ARCH=NO", "CODE_SIGNING_ALLOWED=NO"]),
        "xcodebuild",
    )?;
    Ok(derived_data
        .join("Build/Products")
        .join(configuration)
        .join("Radix.app"))
}

/// Gives the app its own name and bundle ID, so it runs beside Radix with its
/// own settings, and takes out Radix's update feed: with it, the app would
/// replace itself with the original.
fn set_identity(plist: &Path) -> Result<(), String> {
    for command in [
        format!("Set :CFBundleIdentifier {BUNDLE_ID}"),
        format!("Set :CFBundleDisplayName {APP_NAME}"),
        format!("Set :CFBundleName {APP_NAME}"),
        "Set :SUEnableAutomaticChecks false".to_owned(),
        "Delete :SUFeedURL".to_owned(),
    ] {
        run_command(
            Command::new("/usr/libexec/PlistBuddy")
                .args(["-c", &command])
                .arg(plist),
            &command,
        )?;
    }
    Ok(())
}
