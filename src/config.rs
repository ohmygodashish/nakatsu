//! Configuration schema, section 4.6 of the spec.
//!
//! The Discord bot token is the only secret here (SEC-002). No Spotify client id,
//! client secret, or redirect uri exists or is permitted.

use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::Deserialize;

pub const DEFAULT_PATH: &str = "nakatsu.toml";

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    pub discord: Discord,
    #[serde(default)]
    pub spotify: Spotify,
    #[serde(default)]
    pub audio: Audio,
    // Parsed and validated now; read by the idle timer state machine in milestone 3.
    #[allow(dead_code)]
    #[serde(default)]
    pub timers: Timers,
    // Read by the AC-007 "selected but not bound" notice in milestone 3.
    #[allow(dead_code)]
    #[serde(default)]
    pub text: Text,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Discord {
    pub token: String,
    pub guild_id: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Spotify {
    /// Advertised in the Spotify device list.
    pub device_name: String,
    /// Selects the icon Spotify shows. See `DeviceType::from_str` in librespot.
    pub device_type: String,
    /// 0-100. Mapped to u16 full scale by [`crate::config::spirc_volume`].
    pub initial_volume: u8,
    /// `false` disables credential caching only (SPT-004).
    pub remote_visibility: bool,
    /// Created with owner-only permissions (SEC-001).
    pub cache_dir: PathBuf,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Audio {
    /// AUD-002. Sole real-time clocking parameter of the pipeline.
    pub buffer_depth_ms: u32,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Timers {
    pub empty_channel_secs: u64,
    pub paused_secs: u64,
    pub transferred_secs: u64,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Text {
    /// Receives the single "selected but not bound" notice (AC-007).
    pub notify_channel_id: Option<u64>,
}

impl Default for Spotify {
    fn default() -> Self {
        Self {
            device_name: "nakatsu".into(),
            device_type: "speaker".into(),
            initial_volume: 100,
            remote_visibility: true,
            cache_dir: PathBuf::from("./cache"),
        }
    }
}

impl Default for Audio {
    fn default() -> Self {
        Self {
            buffer_depth_ms: 300,
        }
    }
}

impl Default for Timers {
    fn default() -> Self {
        Self {
            empty_channel_secs: 60,
            paused_secs: 300,
            transferred_secs: 10,
        }
    }
}

impl Config {
    pub fn load(path: &str) -> Result<Self> {
        let raw = std::fs::read_to_string(path).with_context(|| {
            format!("reading config `{path}`. Copy nakatsu.example.toml to get started")
        })?;
        let cfg: Self = toml::from_str(&raw).with_context(|| format!("parsing config `{path}`"))?;
        cfg.validate()?;
        Ok(cfg)
    }

    fn validate(&self) -> Result<()> {
        anyhow::ensure!(
            !self.discord.token.trim().is_empty(),
            "discord.token is empty"
        );
        anyhow::ensure!(self.discord.guild_id != 0, "discord.guild_id is unset");
        anyhow::ensure!(
            self.spotify.initial_volume <= 100,
            "spotify.initial_volume must be 0-100, got {}",
            self.spotify.initial_volume
        );
        // Below one frame the ring cannot hold a single 20 ms drain and the pipeline stalls.
        anyhow::ensure!(
            self.audio.buffer_depth_ms >= 20,
            "audio.buffer_depth_ms must be at least 20 (one frame), got {}",
            self.audio.buffer_depth_ms
        );
        Ok(())
    }
}

/// Section 4.2. `level` is 0-100; the result goes to `Spirc::set_volume(u16)`.
pub fn spirc_volume(level: u8) -> u16 {
    ((level as u32 * u16::MAX as u32) / 100) as u16
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_mapping_matches_spec() {
        // The spec contradicts itself here. Section 4.2 gives the normative formula
        // `(level * u16::MAX) / 100`, which for 45 truncates to 29490. The illustrative
        // comment in section 9.5 claims 29491, which is the rounded value. The formula
        // is normative and wins; the difference is 1/65535 of full scale.
        assert_eq!(spirc_volume(45), 29490);
        assert_eq!(spirc_volume(0), 0);
        assert_eq!(spirc_volume(100), u16::MAX);
        // Strictly monotonic across the whole input range. The u32 intermediate is what
        // keeps `level * u16::MAX` from overflowing before the divide.
        for l in 1..=100u8 {
            assert!(spirc_volume(l) > spirc_volume(l - 1));
        }
    }

    #[test]
    fn defaults_match_spec_section_4_6() {
        let cfg: Config = toml::from_str(
            r#"
            [discord]
            token = "x"
            guild_id = 1
            "#,
        )
        .unwrap();
        assert_eq!(cfg.spotify.device_name, "nakatsu");
        assert_eq!(cfg.audio.buffer_depth_ms, 300);
        assert_eq!(cfg.timers.empty_channel_secs, 60);
        assert_eq!(cfg.timers.paused_secs, 300);
        assert_eq!(cfg.timers.transferred_secs, 10);
        assert!(cfg.spotify.remote_visibility);
        cfg.validate().unwrap();
    }

    #[test]
    fn rejects_unusable_buffer_depth() {
        let cfg: Config = toml::from_str(
            r#"
            [discord]
            token = "x"
            guild_id = 1
            [audio]
            buffer_depth_ms = 5
            "#,
        )
        .unwrap();
        assert!(cfg.validate().is_err());
    }
}
