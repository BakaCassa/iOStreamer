use crate::protocol::{ConfigUpdatePayload, VideoCodec};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AppSettings {
    pub video_codec: u8,
    pub bitrate_bps: u32,
    pub target_fps: u8,
    pub max_long_edge: u32,
    pub volume: f32,
    pub muted: bool,
    pub mouse_sensitivity: f32,
    pub story_space_click: bool,
    pub auto_start_ble: bool,
    pub sidebar_open: bool,
    pub manual_rotation_steps: u8,
    pub audio_output_device: Option<String>,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            video_codec: VideoCodec::H264 as u8,
            bitrate_bps: 25_000_000,
            target_fps: 60,
            max_long_edge: 0,
            volume: 1.0,
            muted: false,
            mouse_sensitivity: 1.0,
            story_space_click: true,
            auto_start_ble: false,
            sidebar_open: true,
            manual_rotation_steps: 0,
            audio_output_device: None,
        }
    }
}

impl AppSettings {
    pub fn data_dir() -> PathBuf {
        if let Ok(appdata) = std::env::var("APPDATA") {
            if !appdata.trim().is_empty() {
                return PathBuf::from(appdata).join("iOStreamer");
            }
        }
        PathBuf::from(".")
    }

    pub fn settings_path() -> PathBuf {
        Self::data_dir().join("settings.json")
    }

    pub fn load() -> Self {
        let path = Self::settings_path();
        let Ok(text) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        serde_json::from_str(&text).unwrap_or_default()
    }

    pub fn save(&self) {
        let path = Self::settings_path();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(path, json);
        }
    }

    pub fn to_stream_config(&self) -> ConfigUpdatePayload {
        ConfigUpdatePayload {
            video_codec: VideoCodec::try_from(self.video_codec).unwrap_or(VideoCodec::H264),
            target_fps: if self.target_fps == 30 { 30 } else { 60 },
            bitrate_bps: self.bitrate_bps.clamp(5_000_000, 50_000_000),
            max_long_edge: self.max_long_edge,
        }
    }

    pub fn apply_stream_config(&mut self, cfg: &ConfigUpdatePayload) {
        self.video_codec = cfg.video_codec as u8;
        self.target_fps = cfg.target_fps;
        self.bitrate_bps = cfg.bitrate_bps;
        self.max_long_edge = cfg.max_long_edge;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_json() {
        let mut s = AppSettings::default();
        s.video_codec = VideoCodec::Hevc as u8;
        s.bitrate_bps = 35_000_000;
        s.volume = 0.75;
        s.muted = true;
        s.auto_start_ble = true;
        s.sidebar_open = false;
        s.manual_rotation_steps = 2;
        s.audio_output_device = Some("TOPPING USB DAC".to_string());

        let json = serde_json::to_string(&s).unwrap();
        let decoded: AppSettings = serde_json::from_str(&json).unwrap();
        assert_eq!(s, decoded);

        let cfg = decoded.to_stream_config();
        assert_eq!(cfg.video_codec, VideoCodec::Hevc);
        assert_eq!(cfg.bitrate_bps, 35_000_000);
    }
}
