use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceStatusPayload {
    pub enabled: bool,
    pub model_loaded: bool,
    pub model_name: String,
    pub is_downloading: bool,
    pub download_progress: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VoiceTranscriptState {
    Active,
    Ended,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceTranscriptPayload {
    pub session_id: String,
    pub state: VoiceTranscriptState,
    pub text: String,
    pub is_final: bool,
    pub duration_ms: u64,
    pub error: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn status_and_transcript_wire_shapes_are_stable() {
        let status = VoiceStatusPayload {
            enabled: true,
            model_loaded: false,
            model_name: "base.en".into(),
            is_downloading: true,
            download_progress: 37,
        };
        let wire = json!({
            "enabled": true,
            "model_loaded": false,
            "model_name": "base.en",
            "is_downloading": true,
            "download_progress": 37,
        });
        assert_eq!(serde_json::to_value(&status).unwrap(), wire);
        assert_eq!(
            serde_json::from_value::<VoiceStatusPayload>(wire).unwrap(),
            status
        );

        let transcript = VoiceTranscriptPayload {
            session_id: "session-1".into(),
            state: VoiceTranscriptState::Error,
            text: "partial".into(),
            is_final: false,
            duration_ms: 1500,
            error: Some("Voice feature not enabled".into()),
        };
        let wire = json!({
            "session_id": "session-1",
            "state": "error",
            "text": "partial",
            "is_final": false,
            "duration_ms": 1500,
            "error": "Voice feature not enabled",
        });
        assert_eq!(serde_json::to_value(&transcript).unwrap(), wire);
        assert_eq!(
            serde_json::from_value::<VoiceTranscriptPayload>(wire).unwrap(),
            transcript
        );
        for (state, name) in [
            (VoiceTranscriptState::Active, "active"),
            (VoiceTranscriptState::Ended, "ended"),
        ] {
            assert_eq!(serde_json::to_value(state).unwrap(), json!(name));
        }
        assert!(serde_json::from_value::<VoiceTranscriptState>(json!("finished")).is_err());
    }
}
