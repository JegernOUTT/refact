pub mod types;

#[cfg(feature = "voice")]
pub mod audio_decode;
#[cfg(feature = "voice")]
pub mod models;
#[cfg(feature = "voice")]
pub mod transcribe;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch, Mutex as AMutex, RwLock as ARwLock};
#[cfg(feature = "voice")]
use tracing::info;

#[cfg(feature = "voice")]
pub use audio_decode::decode_audio;
#[cfg(feature = "voice")]
pub use models::WhisperModel;
#[cfg(feature = "voice")]
pub use types::DownloadModelResponse;
pub use types::{
    DownloadModelRequest, StreamingChunkRequest, StreamingStartRequest, TranscribeRequest,
    TranscribeResponse, TranscribeResult, TranscriptProjection, TranscriptState,
    VoiceStatusResponse,
};

const DEBOUNCE_MS: u64 = 300;
const LIVE_WINDOW_SAMPLES: usize = 16000 * 20;

pub struct StreamingSession {
    pub audio_buffer: Vec<f32>,
    pub language: Option<String>,
    pub final_requested: bool,
    pub update_tx: watch::Sender<u64>,
    pub update_seq: u64,
    projection_tx: watch::Sender<TranscriptProjection>,
}

impl StreamingSession {
    pub fn new(language: Option<String>) -> Self {
        let (update_tx, _) = watch::channel(0u64);
        let (projection_tx, _) = watch::channel(TranscriptProjection::default());
        Self {
            audio_buffer: Vec::new(),
            language,
            final_requested: false,
            update_tx,
            update_seq: 0,
            projection_tx,
        }
    }

    pub fn subscribe_updates(&self) -> watch::Receiver<u64> {
        self.update_tx.subscribe()
    }

    pub fn subscribe_projection(&self) -> watch::Receiver<TranscriptProjection> {
        self.projection_tx.subscribe()
    }

    pub fn notify_update(&mut self) {
        self.update_seq = self.update_seq.wrapping_add(1);
        let _ = self.update_tx.send(self.update_seq);
    }

    fn publish(&self, projection: TranscriptProjection) {
        self.projection_tx.send_if_modified(|current| {
            let changed = *current != projection;
            if changed {
                *current = projection;
            }
            changed
        });
    }

    pub fn publish_transcript(&self, text: String, is_final: bool, duration_ms: u64) {
        self.publish(TranscriptProjection {
            state: if is_final {
                TranscriptState::Ended
            } else {
                TranscriptState::Active
            },
            text,
            is_final,
            duration_ms,
            error: None,
        });
    }

    pub fn publish_error(&self, message: String, duration_ms: u64) {
        let text = self.projection_tx.borrow().text.clone();
        self.publish(TranscriptProjection {
            state: TranscriptState::Error,
            text,
            is_final: false,
            duration_ms,
            error: Some(message),
        });
    }
}

pub struct VoiceService {
    #[cfg(feature = "voice")]
    ctx: ARwLock<Option<whisper_rs::WhisperContext>>,
    model_name: ARwLock<String>,
    is_downloading: AtomicBool,
    download_progress: AtomicU8,
    status_revision: watch::Sender<u64>,
    queue_tx: mpsc::Sender<QueuedTranscription>,
    streaming_sessions: ARwLock<HashMap<String, Arc<AMutex<StreamingSession>>>>,
}

struct QueuedTranscription {
    request: TranscribeRequest,
    response_tx: oneshot::Sender<Result<TranscribeResult, String>>,
}

impl VoiceService {
    pub fn new() -> Arc<Self> {
        let (queue_tx, queue_rx) = mpsc::channel::<QueuedTranscription>(100);

        let service = Arc::new(Self {
            #[cfg(feature = "voice")]
            ctx: ARwLock::new(None),
            model_name: ARwLock::new("base.en".to_string()),
            is_downloading: AtomicBool::new(false),
            download_progress: AtomicU8::new(0),
            status_revision: watch::channel(0u64).0,
            queue_tx,
            streaming_sessions: ARwLock::new(HashMap::new()),
        });

        let service_clone = service.clone();
        tokio::spawn(async move {
            service_clone.process_queue(queue_rx).await;
        });

        service
    }

    pub fn subscribe_status(&self) -> watch::Receiver<u64> {
        self.status_revision.subscribe()
    }

    fn status_changed(&self) {
        self.status_revision
            .send_modify(|revision| *revision = revision.wrapping_add(1));
    }

    pub async fn status(&self) -> VoiceStatusResponse {
        VoiceStatusResponse {
            enabled: Self::is_enabled(),
            model_loaded: self.is_model_loaded().await,
            model_name: self.model_name().await,
            is_downloading: self.is_downloading(),
            download_progress: self.download_progress(),
        }
    }

    pub fn begin_download(&self) -> bool {
        if self.is_downloading.swap(true, Ordering::SeqCst) {
            return false;
        }
        self.download_progress.store(0, Ordering::SeqCst);
        self.status_changed();
        true
    }

    pub fn report_download_progress(&self, percent: u8) {
        if self.download_progress.swap(percent, Ordering::SeqCst) != percent {
            self.status_changed();
        }
    }

    pub fn finish_download(&self) {
        self.is_downloading.store(false, Ordering::SeqCst);
        self.status_changed();
    }

    pub async fn start_session(
        self: &Arc<Self>,
        session_id: &str,
        language: Option<String>,
    ) -> Arc<AMutex<StreamingSession>> {
        let mut sessions = self.streaming_sessions.write().await;
        if let Some(session) = sessions.get(session_id) {
            return session.clone();
        }

        let created = StreamingSession::new(language);
        let update_rx = created.subscribe_updates();
        let session = Arc::new(AMutex::new(created));
        sessions.insert(session_id.to_string(), session.clone());

        let session_for_worker = session.clone();
        let service_for_worker = self.clone();
        let session_id_for_worker = session_id.to_string();

        tokio::spawn(async move {
            service_for_worker
                .session_worker(session_id_for_worker, session_for_worker, update_rx)
                .await;
        });

        session
    }

    pub async fn session(&self, session_id: &str) -> Option<Arc<AMutex<StreamingSession>>> {
        self.streaming_sessions
            .read()
            .await
            .get(session_id)
            .cloned()
    }

    pub async fn has_session(&self, session_id: &str) -> bool {
        self.streaming_sessions
            .read()
            .await
            .contains_key(session_id)
    }

    pub async fn session_projection(
        &self,
        session_id: &str,
    ) -> Option<watch::Receiver<TranscriptProjection>> {
        let session = self.session(session_id).await?;
        let session = session.lock().await;
        Some(session.subscribe_projection())
    }

    pub async fn remove_session(&self, session_id: &str) {
        self.streaming_sessions.write().await.remove(session_id);
    }

    async fn session_worker(
        self: Arc<Self>,
        session_id: String,
        session_arc: Arc<AMutex<StreamingSession>>,
        mut update_rx: watch::Receiver<u64>,
    ) {
        loop {
            if update_rx.changed().await.is_err() {
                break;
            }

            tokio::time::sleep(Duration::from_millis(DEBOUNCE_MS)).await;

            let (buffer_snapshot, language, is_final, duration_ms) = {
                let session = session_arc.lock().await;
                let is_final = session.final_requested;
                let duration_ms = (session.audio_buffer.len() as f64 / 16.0) as u64;

                let buffer = if session.audio_buffer.is_empty() {
                    Vec::new()
                } else if is_final {
                    session.audio_buffer.clone()
                } else {
                    let start = session
                        .audio_buffer
                        .len()
                        .saturating_sub(LIVE_WINDOW_SAMPLES);
                    session.audio_buffer[start..].to_vec()
                };

                (buffer, session.language.clone(), is_final, duration_ms)
            };

            if !buffer_snapshot.is_empty() {
                match self
                    .transcribe_buffer(&buffer_snapshot, language.as_deref())
                    .await
                {
                    Ok(text) => {
                        let clean_text = text.replace("[BLANK_AUDIO]", "").trim().to_string();
                        if !clean_text.is_empty() || is_final {
                            let session = session_arc.lock().await;
                            session.publish_transcript(clean_text, is_final, duration_ms);
                        }
                    }
                    Err(e) => {
                        if is_final {
                            let session = session_arc.lock().await;
                            session.publish_error(e, duration_ms);
                        }
                    }
                }
            } else if is_final {
                let session = session_arc.lock().await;
                session.publish_transcript(String::new(), true, duration_ms);
            }

            if is_final {
                self.remove_session(&session_id).await;
                break;
            }
        }
    }

    #[cfg(feature = "voice")]
    pub async fn transcribe_buffer(
        &self,
        samples: &[f32],
        language: Option<&str>,
    ) -> Result<String, String> {
        self.ensure_model_loaded().await?;
        let ctx_guard = self.ctx.read().await;
        let ctx = ctx_guard.as_ref().ok_or("Model not loaded")?;
        transcribe::transcribe_pcm(ctx, samples, language)
    }

    #[cfg(feature = "voice")]
    async fn ensure_model_loaded(&self) -> Result<(), String> {
        if self.ctx.read().await.is_some() {
            return Ok(());
        }

        let mut ctx_guard = self.ctx.write().await;
        if ctx_guard.is_some() {
            return Ok(());
        }

        let model_name = self.model_name.read().await.clone();
        let whisper_model = WhisperModel::from_name(&model_name)?;

        if let Some(path) = models::model_exists(whisper_model) {
            info!("Loading model from {:?}", path);
            let ctx = transcribe::load_context(&path)?;
            *ctx_guard = Some(ctx);
            self.status_changed();
            Ok(())
        } else {
            drop(ctx_guard);
            self.download_model(&model_name).await
        }
    }

    #[cfg(not(feature = "voice"))]
    pub async fn transcribe_buffer(
        &self,
        _samples: &[f32],
        _language: Option<&str>,
    ) -> Result<String, String> {
        Err("Voice feature not enabled".to_string())
    }

    async fn process_queue(self: Arc<Self>, mut rx: mpsc::Receiver<QueuedTranscription>) {
        while let Some(item) = rx.recv().await {
            let result = self.do_transcribe(item.request).await;
            let _ = item.response_tx.send(result);
        }
    }

    pub async fn transcribe(&self, request: TranscribeRequest) -> Result<TranscribeResult, String> {
        let (response_tx, response_rx) = oneshot::channel();

        self.queue_tx
            .send(QueuedTranscription {
                request,
                response_tx,
            })
            .await
            .map_err(|_| "Voice service queue full".to_string())?;

        response_rx
            .await
            .map_err(|_| "Transcription cancelled".to_string())?
    }

    #[cfg(feature = "voice")]
    async fn do_transcribe(&self, request: TranscribeRequest) -> Result<TranscribeResult, String> {
        let mut ctx_guard = self.ctx.write().await;

        if ctx_guard.is_none() {
            let model_name = self.model_name.read().await.clone();
            let whisper_model = WhisperModel::from_name(&model_name)?;

            if let Some(path) = models::model_exists(whisper_model) {
                info!("Loading model from {:?}", path);
                let ctx = transcribe::load_context(&path)?;
                *ctx_guard = Some(ctx);
                self.status_changed();
            } else {
                drop(ctx_guard);
                self.download_model(&model_name).await?;
                ctx_guard = self.ctx.write().await;
            }
        }

        let ctx = ctx_guard.as_ref().ok_or("Model not loaded")?;
        transcribe::transcribe(ctx, &request)
    }

    #[cfg(not(feature = "voice"))]
    async fn do_transcribe(&self, request: TranscribeRequest) -> Result<TranscribeResult, String> {
        let _ = (&request.audio_data, &request.mime_type, &request.language);
        Err("Voice feature not enabled. Rebuild with --features voice".to_string())
    }

    #[cfg(feature = "voice")]
    pub async fn download_model(&self, model_name: &str) -> Result<(), String> {
        let whisper_model = WhisperModel::from_name(model_name)?;

        if !self.begin_download() {
            return Err("Already downloading".to_string());
        }

        let result = models::download_model(whisper_model, |p| {
            self.report_download_progress(p);
        })
        .await;

        self.finish_download();

        match result {
            Ok(path) => {
                info!("Model downloaded to {:?}", path);
                let ctx = transcribe::load_context(&path)?;
                *self.ctx.write().await = Some(ctx);
                *self.model_name.write().await = model_name.to_string();
                self.status_changed();
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    pub fn is_downloading(&self) -> bool {
        self.is_downloading.load(Ordering::SeqCst)
    }

    pub fn download_progress(&self) -> u8 {
        self.download_progress.load(Ordering::SeqCst)
    }

    pub async fn model_name(&self) -> String {
        self.model_name.read().await.clone()
    }

    #[cfg(feature = "voice")]
    pub async fn is_model_loaded(&self) -> bool {
        self.ctx.read().await.is_some()
    }

    #[cfg(not(feature = "voice"))]
    pub async fn is_model_loaded(&self) -> bool {
        false
    }

    pub fn is_enabled() -> bool {
        cfg!(feature = "voice")
    }
}

pub type SharedVoiceService = Arc<VoiceService>;

#[cfg(test)]
mod tests {
    use super::*;

    async fn changed(projection: &mut watch::Receiver<TranscriptProjection>) -> bool {
        tokio::time::timeout(Duration::from_secs(30), projection.changed())
            .await
            .expect("projection did not change")
            .is_ok()
    }

    async fn request_final(service: &Arc<VoiceService>, id: &str) {
        let session = service.session(id).await.expect("session exists");
        let mut guard = session.lock().await;
        guard.final_requested = true;
        guard.notify_update();
    }

    #[tokio::test]
    async fn status_revision_moves_on_download_progress_and_finish_only_when_state_changes() {
        let service = VoiceService::new();
        let mut revisions = service.subscribe_status();
        assert!(!revisions.has_changed().unwrap());

        assert!(service.begin_download());
        assert!(revisions.has_changed().unwrap());
        revisions.borrow_and_update();
        assert!(!service.begin_download());
        assert!(!revisions.has_changed().unwrap());

        service.report_download_progress(37);
        assert!(revisions.has_changed().unwrap());
        revisions.borrow_and_update();
        service.report_download_progress(37);
        assert!(!revisions.has_changed().unwrap());

        let status = service.status().await;
        assert!(status.is_downloading);
        assert_eq!(status.download_progress, 37);

        service.finish_download();
        assert!(revisions.has_changed().unwrap());
        assert!(!service.status().await.is_downloading);
    }

    #[tokio::test]
    async fn start_is_idempotent_and_lookup_never_creates() {
        let service = VoiceService::new();
        assert!(service.session("missing").await.is_none());
        assert!(!service.has_session("missing").await);
        assert!(service.session_projection("missing").await.is_none());
        assert!(!service.has_session("missing").await);

        let first = service.start_session("s1", Some("en".into())).await;
        let second = service.start_session("s1", Some("de".into())).await;
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(first.lock().await.language.as_deref(), Some("en"));
        assert!(service.has_session("s1").await);
    }

    #[tokio::test(start_paused = true)]
    async fn an_empty_final_chunk_ends_the_session_and_the_final_projection_outlives_it() {
        let service = VoiceService::new();
        drop(service.start_session("s1", None).await);
        let mut projection = service.session_projection("s1").await.unwrap();
        assert_eq!(
            *projection.borrow_and_update(),
            TranscriptProjection::default()
        );

        request_final(&service, "s1").await;
        assert!(changed(&mut projection).await);
        assert_eq!(
            *projection.borrow_and_update(),
            TranscriptProjection {
                state: TranscriptState::Ended,
                text: String::new(),
                is_final: true,
                duration_ms: 0,
                error: None,
            }
        );
        assert!(!changed(&mut projection).await);
        assert!(!service.has_session("s1").await);
        assert_eq!(projection.borrow().state, TranscriptState::Ended);
    }

    #[cfg(not(feature = "voice"))]
    #[tokio::test(start_paused = true)]
    async fn a_failed_final_transcription_is_a_terminal_error_that_keeps_the_last_text() {
        let service = VoiceService::new();
        let session = service.start_session("s1", None).await;
        let mut projection = service.session_projection("s1").await.unwrap();
        {
            let mut guard = session.lock().await;
            guard.audio_buffer = vec![0.1; 16000];
            guard.publish_transcript("live".into(), false, 1000);
        }
        drop(session);
        assert_eq!(projection.borrow_and_update().text, "live");

        request_final(&service, "s1").await;
        assert!(changed(&mut projection).await);
        let last = projection.borrow_and_update().clone();
        assert_eq!(last.state, TranscriptState::Error);
        assert_eq!(last.text, "live");
        assert!(!last.is_final);
        assert!(last.error.is_some());
        assert!(!changed(&mut projection).await);
        assert!(!service.has_session("s1").await);
    }
}
