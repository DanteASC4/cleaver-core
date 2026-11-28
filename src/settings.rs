use std::time::Duration;

use colored::Colorize;
use serde::{Deserialize, Serialize};

// TODO - auto-detect compat gpus for encoders

fn default_generate_thumbnails() -> bool {
    true
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default)]
pub enum QualityPreset {
    Low,
    Medium,
    #[default]
    High,
}

// * Comes from user/client
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordingSettings {
    #[serde(skip)]
    settings_loc: String,
    #[serde(default)]
    pub encoder: EncoderKind,
    pub quality: QualityPreset,
    pub framerate: u32,
    pub record_duration: u64,
    #[serde(default = "default_generate_thumbnails")]
    pub generate_thumbnails: bool,
    // * Clipping specific
    pub clip_duration: Duration, // seconds
                                 // * Later: Maybe add clip output location
}

impl Default for RecordingSettings {
    fn default() -> Self {
        Self {
            encoder: EncoderKind::default(),
            quality: QualityPreset::default(),
            framerate: 60,
            settings_loc: String::from(""), // Will never be "" since the ::new is definitely assigned
            clip_duration: Duration::from_secs(30),
            record_duration: 1800,
            generate_thumbnails: true,
        }
    }
}

impl RecordingSettings {
    /*
     * Read local settings from given path.
     *   If valid, parse and return;
     *   Else, use defaults & write default settings to path.
     */
    pub fn new(settings_path: &str) -> Self {
        println!("{}: {}", "Given settings".cyan(), settings_path);
        let local = std::fs::read_to_string(settings_path)
            .inspect_err(|e| {
                eprintln!("Failed to read settings file: {e} - using defaults...");
                if e.kind() != std::io::ErrorKind::NotFound {
                    crate::error_log::log_error("settings file read", e);
                }
            })
            .ok();

        let mut settings = if let Some(local) = local {
            serde_json::from_str(&local).unwrap_or_else(|e| {
                eprintln!("Failed to parse settings file: {} - using defaults...", e);
                crate::error_log::log_error("settings file parse", &e);
                if let Err(error) = RecordingSettings::save_default(settings_path) {
                    crate::error_log::log_error("default settings write", error);
                }
                Self::default()
            })
        } else {
            if let Err(error) = RecordingSettings::save_default(settings_path) {
                crate::error_log::log_error("default settings write", error);
            }
            Self::default()
        };

        settings.settings_loc = settings_path.to_owned();
        settings
    }

    // TODO: Better error handling
    fn save_default(settings_path: &str) -> std::io::Result<()> {
        std::fs::write(settings_path, serde_json::to_string(&Self::default())?)
    }

    // TODO: Better error handling
    pub fn save(&self) -> std::io::Result<()> {
        std::fs::write(&self.settings_loc, serde_json::to_string(self)?)
    }

    pub fn save_to(&self, settings_path: &str) -> std::io::Result<()> {
        std::fs::write(settings_path, serde_json::to_string(self)?)
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.framerate != 30 && self.framerate != 60 {
            return Err("framerate must be either 30 or 60".to_string());
        }
        if self.record_duration == 0 {
            return Err("record_duration must be greater than zero".to_string());
        }
        if self.clip_duration.is_zero() {
            return Err("clip_duration must be greater than zero".to_string());
        }

        Ok(())
    }

    /// Clip duration only sets how far back a clip reaches, so changing it
    /// doesn't require restarting a running recording.
    pub fn matches_ignoring_clip_duration(&self, other: &Self) -> bool {
        let mut other = other.clone();
        other.clip_duration = self.clip_duration;
        match (serde_json::to_value(self), serde_json::to_value(&other)) {
            (Ok(current), Ok(next)) => current == next,
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum EncoderKind {
    #[serde(rename = "libx264")]
    #[default]
    LibX264,
    Nvenc,
    Amf,
    Qsv,
}

impl EncoderKind {
    pub fn enc_str(&self) -> &'static str {
        match self {
            EncoderKind::LibX264 => "libx264",
            EncoderKind::Nvenc => "h264_nvenc",
            EncoderKind::Amf => "h264_amf",
            EncoderKind::Qsv => "h264_qsv",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoProfile {
    #[serde(skip)]
    pub encoder: EncoderKind,
    pub width: u32,
    pub height: u32,
    pub framerate: u32,
    #[serde(skip)]
    pub bitrate: u64,
    #[serde(skip)]
    pub gop_frames: u32,
    #[serde(skip)]
    pub segment_duration: Duration,
}

impl VideoProfile {
    // TODO - change bitrate based on whether 30/60
    pub fn from_settings(preset: QualityPreset, framerate: u32, encoder: EncoderKind) -> Self {
        let fps = if framerate != 30 && framerate != 60 {
            30
        } else {
            framerate
        };

        match preset {
            QualityPreset::Low => VideoProfile {
                framerate: fps,
                encoder,
                width: 854,
                height: 480,
                bitrate: 350_000,
                gop_frames: 2 * fps,
                segment_duration: Duration::from_secs(2),
            },
            QualityPreset::Medium => VideoProfile {
                framerate: fps,
                encoder,
                width: 1280,
                height: 720,
                bitrate: 600_000,
                gop_frames: 2 * fps,
                segment_duration: Duration::from_secs(2),
            },
            QualityPreset::High => VideoProfile {
                framerate: fps,
                encoder,
                width: 1920,
                height: 1080,
                bitrate: 6_000_000,
                gop_frames: 2 * fps,
                segment_duration: Duration::from_secs(2),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{EncoderKind, QualityPreset, RecordingSettings, VideoProfile};

    #[test]
    fn existing_settings_default_thumbnail_generation_to_enabled() {
        let settings: RecordingSettings = serde_json::from_str(
            r#"{"quality":"High","framerate":60,"record_duration":1800,"clip_duration":{"secs":30,"nanos":0}}"#,
        )
        .expect("settings without the thumbnail flag still deserialize");

        assert!(settings.generate_thumbnails);
        assert_eq!(settings.encoder.enc_str(), "libx264");
        assert_eq!(
            serde_json::to_value(&settings)
                .expect("settings serialize")
                .get("encoder")
                .and_then(serde_json::Value::as_str),
            Some("libx264")
        );
    }

    #[test]
    fn video_profile_uses_the_selected_encoder() {
        let profile = VideoProfile::from_settings(QualityPreset::High, 60, EncoderKind::Nvenc);

        assert_eq!(profile.encoder.enc_str(), "h264_nvenc");
    }

    #[test]
    fn encoder_settings_use_stable_client_values() {
        for (encoder, expected) in [
            (EncoderKind::LibX264, "libx264"),
            (EncoderKind::Nvenc, "nvenc"),
            (EncoderKind::Amf, "amf"),
            (EncoderKind::Qsv, "qsv"),
        ] {
            assert_eq!(serde_json::to_value(encoder).unwrap(), expected);
        }
    }
}
