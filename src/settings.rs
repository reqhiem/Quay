use std::io;
use std::path::Path;

use gpui_kit::Global;
use gpui_kit::component::ThemeMode;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::project;

const FILE: &str = "settings.json";
const THEME: &str = "theme";
const SIZE: &str = "interface_size";
const USAGE: &str = "usage_label";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Appearance {
    pub mode: ThemeMode,
    pub size: InterfaceSize,
    pub usage: UsageLabel,
}

impl Default for Appearance {
    fn default() -> Self {
        Self {
            mode: ThemeMode::Dark,
            size: InterfaceSize::Medium,
            usage: UsageLabel::Tokens,
        }
    }
}

impl Global for Appearance {}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InterfaceSize {
    Small,
    #[default]
    Medium,
    Large,
}

impl InterfaceSize {
    pub const ALL: [Self; 3] = [Self::Small, Self::Medium, Self::Large];

    /// The theme's base font size, which every rem-based size scales with.
    pub fn rem(self) -> f32 {
        match self {
            Self::Small => 14.,
            Self::Medium => 16.,
            Self::Large => 18.,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Small => "Small",
            Self::Medium => "Medium",
            Self::Large => "Large",
        }
    }
}

/// What the status bar's usage label counts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageLabel {
    #[default]
    Tokens,
    Cost,
}

pub fn load() -> Appearance {
    project::config_file(FILE).map_or_else(Appearance::default, |file| load_from(&file))
}

pub fn save(appearance: Appearance) -> io::Result<()> {
    let file = project::config_file(FILE).ok_or_else(|| io::Error::other("no config directory"))?;
    save_to(&file, appearance)
}

/// Each value falls back to its default on its own, so one bad value keeps the others.
fn load_from(file: &Path) -> Appearance {
    let map: Map<String, Value> = std::fs::read_to_string(file)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    let default = Appearance::default();
    Appearance {
        mode: field(&map, THEME).unwrap_or(default.mode),
        size: field(&map, SIZE).unwrap_or(default.size),
        usage: field(&map, USAGE).unwrap_or(default.usage),
    }
}

fn field<T: DeserializeOwned>(map: &Map<String, Value>, key: &str) -> Option<T> {
    serde_json::from_value(map.get(key)?.clone()).ok()
}

/// Rewrites only our keys, keeping the rest of the file (the quota hotkey) as it was.
fn save_to(file: &Path, appearance: Appearance) -> io::Result<()> {
    let mut map: Map<String, Value> = project::load_from(file);
    map.insert(THEME.into(), serde_json::to_value(appearance.mode)?);
    map.insert(SIZE.into(), serde_json::to_value(appearance.size)?);
    map.insert(USAGE.into(), serde_json::to_value(appearance.usage)?);
    project::save_to(file, &map)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appearance_defaults_round_trips_and_keeps_other_keys() {
        let dir = std::env::temp_dir().join(format!("quay-settings-{}", std::process::id()));
        let file = dir.join("settings.json");
        assert_eq!(load_from(&file), Appearance::default());

        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            &file,
            r#"{"quota_hotkey": "Super+U", "theme": "purple", "interface_size": "large", "usage_label": "joules"}"#,
        )
        .unwrap();
        let loaded = load_from(&file);
        assert_eq!(loaded.mode, ThemeMode::Dark);
        assert_eq!(loaded.size, InterfaceSize::Large);
        assert_eq!(loaded.usage, UsageLabel::Tokens);

        let light = Appearance {
            mode: ThemeMode::Light,
            size: InterfaceSize::Small,
            usage: UsageLabel::Cost,
        };
        save_to(&file, light).unwrap();
        assert_eq!(load_from(&file), light);
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.contains(r#""quota_hotkey": "Super+U""#));

        std::fs::write(&file, "not json").unwrap();
        assert_eq!(load_from(&file), Appearance::default());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
