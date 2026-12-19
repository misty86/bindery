use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::aac::Profile;
use crate::convert::{Quality, Split};

/// Per-device settings, stored as JSON in the OS config dir
/// (%APPDATA%\com.bindery.audiobooks on Windows,
/// ~/Library/Application Support/com.bindery.audiobooks on macOS).
#[derive(Serialize, Deserialize, Clone)]
#[serde(default)]
pub struct Config {
    /// "system", "dark" or "light".
    pub theme: String,
    /// "source": next to the source files; "folder": into `out_dir`.
    pub out_mode: String,
    pub out_dir: String,
    /// File name for a new book: {author}, {title}, {series}, {number}, {year}.
    pub name_template: String,
    /// Quality and split used for a new book.
    pub quality: Quality,
    pub split: Split,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            theme: "system".into(),
            out_mode: "source".into(),
            out_dir: String::new(),
            name_template: "{author} - {title}".into(),
            quality: Quality { profile: Profile::Lc, vbr: None, bitrate: 64, rate: 0, channels: 0 },
            split: Split { mode: "none".into(), hours: 10.0 },
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> Self {
        fs::read_to_string(path)
            .ok()
            // Tolerate a UTF-8 BOM (files hand-edited with Windows tools).
            .and_then(|s| serde_json::from_str(s.trim_start_matches('\u{feff}')).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let json = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        fs::write(path, json).map_err(|e| e.to_string())
    }
}
