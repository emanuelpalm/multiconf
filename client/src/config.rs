use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};

pub const DEFAULT_SERVER_URL: &str = "http://127.0.0.1:3000";
pub const DEFAULT_NDI_OUT_VENUE: &str = "Conference-Projector";
pub const DEFAULT_NDI_OUT_OBS_A: &str = "Conf-Venue-A";
pub const DEFAULT_NDI_OUT_OBS_B: &str = "Conf-Venue-B";
pub const DEFAULT_UNMUTE_GUARD_MS: u64 = 150;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OperatingMode {
    VenueA,
    VenueB,
    ObsBridge,
}

impl OperatingMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            OperatingMode::VenueA => "venue-a",
            OperatingMode::VenueB => "venue-b",
            OperatingMode::ObsBridge => "obs-bridge",
        }
    }

    pub fn display_name(&self) -> &'static str {
        match self {
            OperatingMode::VenueA => "Venue A",
            OperatingMode::VenueB => "Venue B",
            OperatingMode::ObsBridge => "OBS Bridge",
        }
    }

    pub fn venue_id(&self) -> Option<&'static str> {
        match self {
            OperatingMode::VenueA => Some("venue-a"),
            OperatingMode::VenueB => Some("venue-b"),
            OperatingMode::ObsBridge => None,
        }
    }

    pub fn other_venue_id(&self) -> Option<&'static str> {
        match self {
            OperatingMode::VenueA => Some("venue-b"),
            OperatingMode::VenueB => Some("venue-a"),
            OperatingMode::ObsBridge => None,
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "venue-a" | "venue_a" | "a" => Some(OperatingMode::VenueA),
            "venue-b" | "venue_b" | "b" => Some(OperatingMode::VenueB),
            "obs-bridge" | "obs_bridge" | "obs" => Some(OperatingMode::ObsBridge),
            _ => None,
        }
    }

    pub fn default_dev_api_key(&self) -> &'static str {
        match self {
            OperatingMode::VenueA => "venue-a-dev-key",
            OperatingMode::VenueB => "venue-b-dev-key",
            OperatingMode::ObsBridge => "obs-dev-key",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VideoSourceKind {
    Ndi,
    OsCamera,
    TestPattern,
}

impl VideoSourceKind {
    #[cfg_attr(not(feature = "gui"), allow(dead_code))]
    pub fn display_name(&self) -> &'static str {
        match self {
            VideoSourceKind::Ndi => "NDI",
            VideoSourceKind::OsCamera => "OS Camera",
            VideoSourceKind::TestPattern => "Test Pattern",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VideoCodecChoice {
    Vp8,
    H264,
}

impl VideoCodecChoice {
    #[cfg_attr(not(feature = "gui"), allow(dead_code))]
    pub fn display_name(&self) -> &'static str {
        match self {
            VideoCodecChoice::Vp8 => "VP8",
            VideoCodecChoice::H264 => "H.264",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ClientConfig {
    pub server_url: String,
    pub mode: OperatingMode,
    pub api_key: String,
    pub auto_connect: bool,

    // Venue input settings (stored by human-readable name for reboot resilience)
    pub video_source_kind: VideoSourceKind,
    pub ndi_input_name: String,
    pub camera_device_name: String,
    pub test_pattern_tone: bool,

    pub audio_input_device: String,
    pub audio_input_channel: usize,

    // Video codec choice
    pub video_codec: VideoCodecChoice,

    // Venue output settings
    pub ndi_output_name: String,
    pub audio_output_device: String,
    pub audio_delay_ms: u32,
    pub embed_audio_in_ndi: bool,

    // Echo prevention transition guard (auditorium PA reverb decay)
    pub unmute_guard_ms: u64,

    // OBS Bridge output names
    pub obs_ndi_name_a: String,
    pub obs_ndi_name_b: String,
    pub obs_venue_a_id: String,
    pub obs_venue_b_id: String,

    // Network testing: force TURN/TCP relay mode when true
    pub force_relay: bool,

    // Runtime-only flag (CLI): skip opening host cpal audio input/output devices
    #[serde(skip)]
    pub no_audio_io: bool,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            server_url: DEFAULT_SERVER_URL.to_string(),
            mode: OperatingMode::VenueA,
            api_key: String::new(),
            auto_connect: false,
            video_source_kind: VideoSourceKind::TestPattern,
            ndi_input_name: String::new(),
            camera_device_name: String::new(),
            test_pattern_tone: false,
            audio_input_device: String::new(),
            audio_input_channel: 0,
            video_codec: VideoCodecChoice::Vp8,
            ndi_output_name: DEFAULT_NDI_OUT_VENUE.to_string(),
            audio_output_device: String::new(),
            audio_delay_ms: 0,
            embed_audio_in_ndi: false,
            unmute_guard_ms: DEFAULT_UNMUTE_GUARD_MS,
            obs_ndi_name_a: DEFAULT_NDI_OUT_OBS_A.to_string(),
            obs_ndi_name_b: DEFAULT_NDI_OUT_OBS_B.to_string(),
            obs_venue_a_id: "venue-a".to_string(),
            obs_venue_b_id: "venue-b".to_string(),
            force_relay: false,
            no_audio_io: false,
        }
    }
}

impl ClientConfig {
    pub fn default_path() -> Result<PathBuf> {
        let dirs = ProjectDirs::from("com", "conf-bridge", "conf-bridge")
            .context("Could not determine OS config directory")?;
        Ok(dirs.config_dir().join("config.toml"))
    }

    pub fn load_from(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(path)
            .with_context(|| format!("Failed to read config file {}", path.display()))?;
        let cfg: Self = toml::from_str(&raw)
            .with_context(|| format!("Failed to parse TOML config {}", path.display()))?;
        Ok(cfg)
    }

    #[cfg_attr(not(feature = "gui"), allow(dead_code))]
    pub fn save_to(&self, path: &Path) -> Result<()> {
        use std::io::Write;

        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).with_context(|| {
                format!("Failed to create config directory {}", parent.display())
            })?;
        }
        let encoded =
            toml::to_string_pretty(self).context("Failed to serialize config to TOML")?;

        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("config.toml");
        let tmp_path = path.with_file_name(format!(".{file_name}.tmp.{}", std::process::id()));

        let write_result = (|| -> Result<()> {
            let mut opts = fs::OpenOptions::new();
            opts.write(true).create(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut file = opts.open(&tmp_path).with_context(|| {
                format!("Failed to open temporary config file {}", tmp_path.display())
            })?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600));
            }
            file.write_all(encoded.as_bytes()).with_context(|| {
                format!("Failed to write temporary config file {}", tmp_path.display())
            })?;
            let _ = file.sync_all();
            Ok(())
        })();

        if let Err(err) = write_result {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }

        fs::rename(&tmp_path, path).with_context(|| {
            let _ = fs::remove_file(&tmp_path);
            format!(
                "Failed to atomically move {} to {}",
                tmp_path.display(),
                path.display()
            )
        })?;
        Ok(())
    }

    pub fn load_default() -> Result<Self> {
        let path = Self::default_path()?;
        Self::load_from(&path)
    }

    #[cfg_attr(not(feature = "gui"), allow(dead_code))]
    pub fn save_default(&self) -> Result<()> {
        let path = Self::default_path()?;
        self.save_to(&path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_toml_config() {
        let mut cfg = ClientConfig::default();
        cfg.mode = OperatingMode::VenueB;
        cfg.server_url = "https://app.example.com".to_string();
        cfg.audio_delay_ms = 120;
        cfg.video_source_kind = VideoSourceKind::Ndi;
        cfg.ndi_input_name = "PTZ-Cam-1".to_string();

        let serialized = toml::to_string_pretty(&cfg).unwrap();
        let parsed: ClientConfig = toml::from_str(&serialized).unwrap();
        assert_eq!(parsed.mode, OperatingMode::VenueB);
        assert_eq!(parsed.server_url, "https://app.example.com");
        assert_eq!(parsed.audio_delay_ms, 120);
        assert_eq!(parsed.video_source_kind, VideoSourceKind::Ndi);
        assert_eq!(parsed.ndi_input_name, "PTZ-Cam-1");
    }

    #[test]
    fn parse_operating_modes() {
        assert_eq!(OperatingMode::parse("venue-a"), Some(OperatingMode::VenueA));
        assert_eq!(OperatingMode::parse("venue-b"), Some(OperatingMode::VenueB));
        assert_eq!(
            OperatingMode::parse("obs-bridge"),
            Some(OperatingMode::ObsBridge)
        );
        assert_eq!(OperatingMode::parse("unknown"), None);
    }

    #[test]
    fn save_to_is_atomic_and_restricts_unix_permissions() {
        let dir = std::env::temp_dir().join(format!(
            "conf-bridge-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let path = dir.join("config.toml");

        let mut cfg = ClientConfig::default();
        cfg.api_key = "super-secret-api-key".to_string();
        cfg.save_to(&path).unwrap();

        let reloaded = ClientConfig::load_from(&path).unwrap();
        assert_eq!(reloaded.api_key, "super-secret-api-key");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let _ = fs::remove_dir_all(&dir);
    }
}
