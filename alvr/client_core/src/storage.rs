use alvr_common::{error, info, parking_lot::Mutex};
use alvr_graphics::{HeightPresets, LastSession};
use app_dirs2::{AppDataType, AppInfo};
use rand::Rng;
use serde::{Deserialize, Serialize};
use std::{fs, path::PathBuf};

fn config_path() -> PathBuf {
    app_dirs2::app_root(
        AppDataType::UserConfig,
        &AppInfo {
            name: "ALVR Client",
            author: "ALVR",
        },
    )
    .unwrap()
    .join("session.json")
}

#[derive(Serialize, Deserialize)]
pub struct Config {
    pub hostname: String,
    pub protocol_id: String,

    #[serde(flatten)]
    pub heights: HeightPresets,

    #[serde(default)]
    pub last_session: Option<LastSession>,
}

impl Default for Config {
    fn default() -> Self {
        let mut rng = rand::rng();

        Self {
            hostname: format!(
                "{}{}{}{}.client",
                rng.random_range(0..10),
                rng.random_range(0..10),
                rng.random_range(0..10),
                rng.random_range(0..10),
            ),
            protocol_id: alvr_common::protocol_id(),
            heights: HeightPresets::default(),
            last_session: None,
        }
    }
}

impl Config {
    pub fn load() -> Self {
        if let Ok(config_string) = fs::read_to_string(config_path()) {
            // Failure happens if the Config signature changed between versions.
            // todo: recover data from mismatched Config signature. low priority
            if let Ok(config) = serde_json::from_str(&config_string) {
                return config;
            } else {
                info!("Error parsing ALVR config. Using default");
            }
        } else {
            info!("Error reading ALVR config. Using default");
        }

        let config = Config::default();
        config.store();

        config
    }

    // A disconnect can finish while the lobby is saving a height. Serialize the whole
    // read/modify/write and publish the completed file by rename for concurrent readers.
    pub fn update(change: impl FnOnce(&mut Self)) {
        static WRITER: Mutex<()> = Mutex::new(());
        let _guard = WRITER.lock();
        let mut config = Self::load();
        change(&mut config);
        config.store();
    }

    pub fn store(&self) {
        let config_string = serde_json::to_string(self).unwrap();
        let path = config_path();
        let temp = path.with_extension("json.tmp");
        if let Err(e) = fs::write(&temp, config_string).and_then(|_| fs::rename(&temp, path)) {
            error!("Error writing ALVR config: {e}")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_config_preserves_identity_height_and_size_but_not_stale_bitrate() {
        let mut c: Config = serde_json::from_str(
            r#"{
            "hostname":"0073.client","protocol_id":"v20","height_offset_cm":-6,
            "last_session":{"width":2912,"height":2560,"hz":90},
            "last_requested_mbps":450,"last_bandwidth_mbps":245
        }"#,
        )
        .unwrap();
        assert_eq!(c.heights.offset(), -6);
        assert_eq!(c.last_session.unwrap().report, None);
        c.heights.standing = true;
        assert_eq!(c.heights.offset(), 0);
        c.heights.set_offset(12);
        let mut saved: Config = serde_json::from_str(&serde_json::to_string(&c).unwrap()).unwrap();
        assert_eq!(saved.hostname, "0073.client");
        assert_eq!(saved.protocol_id, "v20");
        assert_eq!(saved.heights.offset(), 12);
        saved.heights.standing = false;
        assert_eq!(saved.heights.offset(), -6);
        assert_eq!(saved.last_session.unwrap().width, 2912);
    }

    #[test]
    fn pairing_only_config_defaults_to_zero() {
        let c: Config =
            serde_json::from_str(r#"{"hostname":"0073.client","protocol_id":"v20"}"#).unwrap();
        assert_eq!(c.heights.offset(), 0);
        assert!(c.last_session.is_none());
    }
}
