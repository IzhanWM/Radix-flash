//! Facts about the running binary, shown by the M0 shell.

/// CPU features the binary was compiled to assume, e.g. `avx2 bmi2 fma` for
/// the Intel slice built with `target-cpu=x86-64-v3`.
#[must_use]
pub fn compiled_cpu_features() -> String {
    let features: &[(&str, bool)] = &[
        ("sse4.2", cfg!(target_feature = "sse4.2")),
        ("avx2", cfg!(target_feature = "avx2")),
        ("bmi2", cfg!(target_feature = "bmi2")),
        ("fma", cfg!(target_feature = "fma")),
        ("neon", cfg!(target_feature = "neon")),
        ("aes", cfg!(target_feature = "aes")),
        ("sha3", cfg!(target_feature = "sha3")),
    ];
    let enabled: Vec<&str> = features
        .iter()
        .filter(|(_, on)| *on)
        .map(|(name, _)| *name)
        .collect();
    if enabled.is_empty() {
        "baseline".to_owned()
    } else {
        enabled.join(" ")
    }
}

/// Label/value rows for the build-info grid.
#[must_use]
pub fn rows(renderer: &str) -> Vec<(&'static str, String)> {
    vec![
        ("Version", env!("CARGO_PKG_VERSION").to_owned()),
        (
            "Target",
            format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS),
        ),
        ("Compiled CPU features", compiled_cpu_features()),
        (
            "Build",
            if cfg!(debug_assertions) {
                "debug"
            } else {
                "release"
            }
            .to_owned(),
        ),
        ("Renderer", renderer.to_owned()),
        (
            "Logical CPUs",
            std::thread::available_parallelism()
                .map_or(0, std::num::NonZero::get)
                .to_string(),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_cover_target_and_features() {
        let rows = rows("test");
        assert!(
            rows.iter()
                .any(|(label, value)| *label == "Target" && value.contains(std::env::consts::ARCH))
        );
        assert!(!compiled_cpu_features().is_empty());
    }
}
