//! `cargo xtask bundle`: build `Radix Flash.app`.
//!
//! Builds each slice with its own CPU tuning (set per target in
//! `.cargo/config.toml`), joins them with `lipo`, writes the bundle and signs
//! it (ad-hoc by default). macOS only: it needs `lipo` and `codesign`.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use clap::{Args, ValueEnum};

pub const APP_NAME: &str = "Radix Flash";
pub const BUNDLE_ID: &str = "io.github.izhanwm.radixflash";
pub const EXECUTABLE: &str = "radix-flash";
pub const MINIMUM_MACOS: &str = "14.0";
const APPLE_SILICON: &str = "aarch64-apple-darwin";
const INTEL: &str = "x86_64-apple-darwin";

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

#[derive(Debug, Args)]
pub struct BundleArgs {
    /// Which CPU slices to include.
    #[arg(long, value_enum, default_value_t = Arch::Universal)]
    arch: Arch,
    /// Cargo profile.
    #[arg(long, default_value = "release")]
    profile: String,
    /// Code-signing identity; "-" signs ad hoc.
    #[arg(long, default_value = "-")]
    sign: String,
    /// Output folder. Defaults to `target/bundle`.
    #[arg(long)]
    output: Option<PathBuf>,
}

pub fn run(args: &BundleArgs) -> Result<(), String> {
    if !cfg!(target_os = "macos") {
        return Err("bundle needs macOS (lipo and codesign); use the macOS CI job or a Mac".into());
    }
    let root = crate::workspace_root();
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let profile_directory = if args.profile == "dev" {
        "debug"
    } else {
        args.profile.as_str()
    };

    let mut slices = Vec::new();
    for target in args.arch.targets() {
        run_command(
            Command::new(&cargo).current_dir(&root).args([
                "build",
                "--package",
                "radix-app",
                "--profile",
                &args.profile,
                "--target",
                target,
            ]),
            "cargo build",
        )?;
        slices.push(
            root.join("target")
                .join(target)
                .join(profile_directory)
                .join(EXECUTABLE),
        );
    }

    let output = args.output.clone().unwrap_or_else(|| root.join("target/bundle"));
    let app = app_path(&output);
    if app.exists() {
        fs::remove_dir_all(&app).map_err(|error| format!("{}: {error}", app.display()))?;
    }
    let macos = app.join("Contents/MacOS");
    fs::create_dir_all(&macos).map_err(|error| error.to_string())?;
    fs::create_dir_all(app.join("Contents/Resources")).map_err(|error| error.to_string())?;

    let executable = macos.join(EXECUTABLE);
    let mut lipo = Command::new("lipo");
    lipo.arg("-create").args(&slices).arg("-output").arg(&executable);
    run_command(&mut lipo, "lipo -create")?;

    let version = env!("CARGO_PKG_VERSION");
    fs::write(app.join("Contents/Info.plist"), info_plist(version)).map_err(|error| error.to_string())?;
    fs::write(app.join("Contents/PkgInfo"), "APPL????").map_err(|error| error.to_string())?;

    let mut codesign = Command::new("codesign");
    codesign
        .args([
            "--force",
            "--options",
            "runtime",
            "--timestamp=none",
            "--sign",
            &args.sign,
        ])
        .arg(&app);
    run_command(&mut codesign, "codesign")?;

    let archs = Command::new("lipo")
        .arg("-archs")
        .arg(&executable)
        .output()
        .map_err(|error| format!("lipo -archs: {error}"))?;
    println!("built {}", app.display());
    println!("architectures: {}", String::from_utf8_lossy(&archs.stdout).trim());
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

/// The bundle's `Info.plist`.
#[must_use]
pub fn info_plist(version: &str) -> String {
    let entries: [(&str, PlistValue<'_>); 11] = [
        ("CFBundleDevelopmentRegion", PlistValue::String("en")),
        ("CFBundleDisplayName", PlistValue::String(APP_NAME)),
        ("CFBundleExecutable", PlistValue::String(EXECUTABLE)),
        ("CFBundleIdentifier", PlistValue::String(BUNDLE_ID)),
        ("CFBundleName", PlistValue::String(APP_NAME)),
        ("CFBundlePackageType", PlistValue::String("APPL")),
        ("CFBundleShortVersionString", PlistValue::String(version)),
        ("CFBundleVersion", PlistValue::String(version)),
        (
            "LSApplicationCategoryType",
            PlistValue::String("public.app-category.utilities"),
        ),
        ("LSMinimumSystemVersion", PlistValue::String(MINIMUM_MACOS)),
        ("NSHighResolutionCapable", PlistValue::Bool(true)),
    ];
    let mut plist = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n<dict>\n",
    );
    for (key, value) in entries {
        let _ = writeln!(plist, "\t<key>{}</key>", escape(key));
        match value {
            PlistValue::String(text) => {
                let _ = writeln!(plist, "\t<string>{}</string>", escape(text));
            }
            PlistValue::Bool(flag) => {
                let _ = writeln!(plist, "\t<{}/>", if flag { "true" } else { "false" });
            }
        }
    }
    plist.push_str("</dict>\n</plist>\n");
    plist
}

enum PlistValue<'a> {
    String(&'a str),
    Bool(bool),
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Path of the app bundle for a given output folder.
#[must_use]
pub fn app_path(output: &Path) -> PathBuf {
    output.join(format!("{APP_NAME}.app"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn info_plist_has_identity_and_minimum_macos() {
        let plist = info_plist("1.2.3");
        assert!(
            plist.contains("<key>CFBundleIdentifier</key>\n\t<string>io.github.izhanwm.radixflash</string>")
        );
        assert!(plist.contains("<key>LSMinimumSystemVersion</key>\n\t<string>14.0</string>"));
        assert!(plist.contains("<key>CFBundleExecutable</key>\n\t<string>radix-flash</string>"));
        assert!(plist.contains("<string>1.2.3</string>"));
        assert!(plist.contains("<key>NSHighResolutionCapable</key>\n\t<true/>"));
        assert!(plist.trim_end().ends_with("</plist>"));
    }

    #[test]
    fn universal_builds_both_slices() {
        assert_eq!(Arch::Universal.targets(), [APPLE_SILICON, INTEL]);
        assert_eq!(app_path(Path::new("/out")), Path::new("/out/Radix Flash.app"));
    }
}
