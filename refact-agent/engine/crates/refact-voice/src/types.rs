use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize)]
pub struct TranscribeRequest {
    pub audio_data: String,
    #[serde(default = "default_mime")]
    pub mime_type: String,
    pub language: Option<String>,
}

fn default_mime() -> String {
    "audio/webm".to_string()
}

#[derive(Debug, Default, Deserialize)]
pub struct StreamingStartRequest {
    pub language: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct StreamingChunkRequest {
    pub audio_data: String,
    #[serde(default)]
    pub is_final: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TranscriptState {
    Active,
    Ended,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptProjection {
    pub state: TranscriptState,
    pub text: String,
    pub is_final: bool,
    pub duration_ms: u64,
    pub error: Option<String>,
}

impl Default for TranscriptProjection {
    fn default() -> Self {
        Self {
            state: TranscriptState::Active,
            text: String::new(),
            is_final: false,
            duration_ms: 0,
            error: None,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct TranscribeResponse {
    pub text: String,
    pub language: String,
    pub duration_ms: u64,
}

#[derive(Debug)]
pub struct TranscribeResult {
    pub text: String,
    pub language: String,
    pub duration_ms: u64,
}

#[derive(Debug, Deserialize)]
pub struct DownloadModelRequest {
    #[serde(default = "default_model")]
    pub model: String,
}

fn default_model() -> String {
    "base.en".to_string()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoiceStatusResponse {
    pub enabled: bool,
    pub model_loaded: bool,
    pub model_name: String,
    pub is_downloading: bool,
    pub download_progress: u8,
}

#[cfg(feature = "voice")]
#[derive(Debug, Serialize)]
pub struct DownloadModelResponse {
    pub success: bool,
    pub message: String,
}
