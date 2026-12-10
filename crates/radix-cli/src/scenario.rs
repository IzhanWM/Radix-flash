//! Benchmark scenarios, mirroring `BenchmarkScenario` in the Swift
//! `FullDiskScanScalingBenchmarkTests.swift`.

use std::fmt;
use std::str::FromStr;

/// Exclusion patterns used by the `*-no-match` scenarios.
pub const NO_MATCH_PATTERNS: [&str; 3] = [
    "__radix_benchmark_no_match_71F2A8C4__/",
    "*.radix-benchmark-no-match-71F2A8C4",
    "Library/**/__radix_benchmark_no_match_71F2A8C4__/",
];

/// `ScanExclusionMatcher.commonPresetPatterns`.
pub const COMMON_PRESET_PATTERNS: [&str; 5] =
    ["node_modules/", "*.log", ".DS_Store", "build/", "DerivedData/"];

/// Which exclusion patterns a scenario applies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExclusionProfile {
    None,
    NoMatch,
    Common,
}

impl ExclusionProfile {
    /// Swift `rawValue`.
    #[must_use]
    pub const fn raw_value(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::NoMatch => "no-match",
            Self::Common => "common",
        }
    }

    /// The patterns this profile applies.
    #[must_use]
    pub const fn patterns(self) -> &'static [&'static str] {
        match self {
            Self::None => &[],
            Self::NoMatch => &NO_MATCH_PATTERNS,
            Self::Common => &COMMON_PRESET_PATTERNS,
        }
    }
}

/// A named combination of scan options, e.g. `collapsed-auto-none`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Scenario {
    pub name: String,
    pub packages_expanded: bool,
    pub automatic_summarization: bool,
    pub exclusion_profile: ExclusionProfile,
}

impl FromStr for Scenario {
    type Err = String;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        let (packages_expanded, rest) = if let Some(rest) = name.strip_prefix("expanded-") {
            (true, rest)
        } else if let Some(rest) = name.strip_prefix("collapsed-") {
            (false, rest)
        } else {
            return Err(format!("unknown scenario {name:?}"));
        };
        let (automatic_summarization, profile) = if let Some(profile) = rest.strip_prefix("auto-") {
            (true, profile)
        } else if let Some(profile) = rest.strip_prefix("manual-") {
            (false, profile)
        } else {
            return Err(format!("unknown scenario {name:?}"));
        };
        let exclusion_profile = match profile {
            "none" => ExclusionProfile::None,
            "no-match" => ExclusionProfile::NoMatch,
            "common" => ExclusionProfile::Common,
            _ => return Err(format!("unknown scenario {name:?}")),
        };
        Ok(Self {
            name: name.to_owned(),
            packages_expanded,
            automatic_summarization,
            exclusion_profile,
        })
    }
}

impl fmt::Display for Scenario {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_twelve_swift_scenarios() {
        for packages in ["collapsed", "expanded"] {
            for summary in ["auto", "manual"] {
                for profile in ["none", "no-match", "common"] {
                    let name = format!("{packages}-{summary}-{profile}");
                    let scenario: Scenario = name.parse().unwrap();
                    assert_eq!(scenario.packages_expanded, packages == "expanded");
                    assert_eq!(scenario.automatic_summarization, summary == "auto");
                    assert_eq!(scenario.exclusion_profile.raw_value(), profile);
                }
            }
        }
        assert!("collapsed-auto".parse::<Scenario>().is_err());
        assert!("full-auto-none".parse::<Scenario>().is_err());
    }
}
