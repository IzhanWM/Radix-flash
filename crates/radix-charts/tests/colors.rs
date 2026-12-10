//! Port of `RadixCoreTests/TreemapColorResolverTests.swift`.

mod common;

use common::distinct_count;
use radix_charts::color::{Appearance, ColorComponents, ColorRole, ColorToken, treemap_components};

#[test]
fn top_level_branches_use_distinct_curated_hues() {
    let tokens: Vec<ColorToken> = (0..8)
        .map(|index| {
            let id = format!("branch-{index}");
            ColorToken::new(id.clone(), id, index, index, 8, 0, ColorRole::Normal)
        })
        .collect();

    let colors: Vec<ColorComponents> = tokens
        .iter()
        .map(|token| treemap_components(token, Appearance::Dark))
        .collect();

    let mut hues: Vec<u64> = colors.iter().map(|c| c.hue.to_bits()).collect();
    hues.sort_unstable();
    hues.dedup();
    assert_eq!(hues.len(), 8);
    assert!(colors.iter().all(|c| (0.44..=0.66).contains(&c.saturation)));
    assert!(colors.iter().all(|c| (0.46..=0.68).contains(&c.brightness)));
}

#[test]
fn sibling_tiles_vary_within_the_same_branch() {
    let tokens: Vec<ColorToken> = (0..5)
        .map(|index| {
            ColorToken::new(
                "branch",
                format!("branch/child-{index}"),
                0,
                index,
                5,
                1,
                ColorRole::Normal,
            )
        })
        .collect();

    let colors: Vec<ColorComponents> = tokens
        .iter()
        .map(|token| treemap_components(token, Appearance::Dark))
        .collect();

    assert_eq!(distinct_count(&colors), tokens.len());
    let max_hue = colors.iter().map(|c| c.hue).fold(f64::NEG_INFINITY, f64::max);
    let min_hue = colors.iter().map(|c| c.hue).fold(f64::INFINITY, f64::min);
    assert!(max_hue - min_hue > 0.04);
}

#[test]
fn appearance_uses_dark_and_light_brightness_bands() {
    let token = ColorToken::single("branch", 2, ColorRole::Normal);

    let dark = treemap_components(&token, Appearance::Dark);
    let light = treemap_components(&token, Appearance::Light);

    assert!(dark.brightness < light.brightness);
    assert!(dark.brightness >= 0.46);
    assert!(dark.brightness <= 0.68);
    assert!(light.brightness >= 0.73);
    assert!(light.brightness <= 0.93);
}

#[test]
fn aggregate_and_free_space_tiles_remain_neutral() {
    let aggregate = ColorToken::single("aggregate", 0, ColorRole::Aggregate);
    let free_space = ColorToken::single("free", 0, ColorRole::FreeSpace);

    for appearance in [Appearance::Light, Appearance::Dark] {
        assert_eq!(treemap_components(&aggregate, appearance).saturation, 0.0);
        assert_eq!(treemap_components(&free_space, appearance).saturation, 0.0);
    }
}
