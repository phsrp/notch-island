use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub theme: usize,
    pub pinned: bool,
    pub show_notch: bool,
    pub volume_popup: bool,
    pub song_popup: bool,
    pub hide_on_fullscreen: bool,
    pub clock_24h: bool,
    pub show_mic: bool,
    pub auto_update: bool,
    /// Empty lets wttr.in guess from your IP address.
    pub weather_location: String,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            theme: 0,
            pinned: false,
            show_notch: true,
            volume_popup: false,
            song_popup: false,
            hide_on_fullscreen: true,
            clock_24h: false,
            show_mic: false,
            auto_update: true,
            weather_location: String::new(),
        }
    }
}

pub struct Theme {
    pub name: &'static str,
    pub bg: u32,
    pub fg: u32,
    pub sub: u32,
    pub accent: u32,
}

const fn theme(name: &'static str, bg: u32, fg: u32, sub: u32, accent: u32) -> Theme {
    Theme { name, bg, fg, sub, accent }
}

/// Background, text and secondary colours match the Windhawk mod's presets.
pub const THEMES: [Theme; 8] = [
    theme("Obsidian", 0x08080A, 0xFFFFFF, 0x9B9BA5, 0x4CC2E6),
    theme("Graphite", 0x1C1C1E, 0xFFFFFF, 0xA8A8AE, 0x4CC2FF),
    theme("Slate", 0x111721, 0xE9EEF6, 0x92A2B8, 0x7AA2F7),
    theme("Nord", 0x2E3440, 0xECEFF4, 0xA7B0C0, 0x88C0D0),
    theme("Evergreen", 0x0C1512, 0xE4F1EA, 0x8CAE9D, 0x5FD39A),
    theme("Espresso", 0x1A1512, 0xF6EEE7, 0xB7A395, 0xE0A072),
    theme("Plum", 0x16111C, 0xF1EAF6, 0xAC9BB9, 0xC79BF2),
    theme("Porcelain", 0xF5F6F8, 0x14161A, 0x5B6270, 0x2F6FDB),
];

pub fn path() -> PathBuf {
    let base = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("notch-island").join("config.json")
}

pub fn load() -> Config {
    match std::fs::read_to_string(path()) {
        Ok(text) => serde_json::from_str(text.trim_start_matches('\u{feff}')).unwrap_or_default(),
        Err(_) => {
            let cfg = Config::default();
            save(&cfg);
            cfg
        }
    }
}

pub fn save(cfg: &Config) {
    let file = path();
    if let Some(dir) = file.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(text) = serde_json::to_string_pretty(cfg) {
        let _ = std::fs::write(file, text);
    }
}
