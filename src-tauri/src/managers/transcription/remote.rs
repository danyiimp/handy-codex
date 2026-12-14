//! Remote providers (ChatGPT/Codex, the OpenAI API). One has no model file
//! and no transcribe-cpp worker: it is loaded once its client is built, and
//! then stands in for the model in `engine`, so a recording, a history retry
//! and a file job reach it through the same paths as a local model.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};

use anyhow::Result;
use log::{error, info, warn};
use tauri::Emitter;
use transcribe_cpp::{Capabilities, RunOptions, TimestampKind, Transcript};

use super::{
    drain_until_finalize, emit_stream_text, ModelStateEvent, PreviewScript, RunOutcome, RunSetup,
    StreamCmd, TranscriptionManager,
};
use crate::engine_supervisor::{EngineError, LoadedInfo};
use crate::language_detection::LanguageDecision;
use crate::managers::codex_asr::CodexAsrClient;
use crate::managers::model::{
    ModelInfo, CODEX_ASR_MODEL_ID, OPENAI_API_ASR_MODEL_ID, OPENAI_LIVE_ASR_MODEL_ID,
};
use crate::managers::openai_asr::{resolve_api_key, LiveEvent, OpenAiAsrClient, OpenAiLiveStream};
use crate::notices::{self, NoticeCode, NoticeSource};
use crate::settings::{get_settings, AppSettings};

pub(super) enum RemoteEngine {
    CodexAsr(CodexAsrClient),
    OpenAiApi(OpenAiAsrClient),
    /// Only the resolved API key: the WebSocket session is opened per
    /// recording by the stream worker.
    OpenAiLive(String),
}

impl RemoteEngine {
    fn for_model(model_id: &str, settings: &AppSettings) -> Result<Self> {
        match model_id {
            CODEX_ASR_MODEL_ID => {
                let auth_file = settings
                    .codex_auth_file
                    .as_deref()
                    .filter(|path| !path.trim().is_empty());
                Ok(Self::CodexAsr(
                    auth_file
                        .map(CodexAsrClient::with_auth_file)
                        .unwrap_or_default(),
                ))
            }
            OPENAI_API_ASR_MODEL_ID => Ok(Self::OpenAiApi(OpenAiAsrClient::new(resolve_api_key(
                settings,
            )?))),
            OPENAI_LIVE_ASR_MODEL_ID => Ok(Self::OpenAiLive(resolve_api_key(settings)?)),
            other => Err(anyhow::anyhow!("Not a remote provider: {other}")),
        }
    }

    fn name(&self) -> &'static str {
        match self {
            Self::CodexAsr(_) => "codex-asr",
            Self::OpenAiApi(_) => "openai-api",
            Self::OpenAiLive(_) => "openai-live",
        }
    }

    /// What the rest of the pipeline reads off a loaded model. A provider
    /// takes a whole recording in one request and publishes no language
    /// list; the live one is streamed by [`TranscriptionManager::run_remote_stream`],
    /// not by a transcribe-cpp stream.
    fn info(&self) -> LoadedInfo {
        LoadedInfo {
            arch: "remote".to_string(),
            variant: self.name().to_string(),
            backend: "remote".to_string(),
            device: "remote".to_string(),
            device_uuid: None,
            on_gpu: false,
            capabilities: Capabilities {
                native_sample_rate: 16_000,
                languages: Vec::new(),
                translate_target_languages: Vec::new(),
                max_timestamp_kind: TimestampKind::None,
                supports_language_detect: true,
                supports_translate: false,
                supports_streaming: false,
                supports_spec_decode: false,
                max_audio_ms: 0,
            },
            supports_initial_prompt: false,
            supports_long_form: true,
            supports_vocabulary: false,
        }
    }

    /// One request for `pcm`. The live model has no file endpoint, so it is
    /// only reached here when its WebSocket could not be used, and then the
    /// file model transcribes the recording.
    pub(super) fn transcribe(
        &self,
        pcm: &[f32],
        run_options: &RunOptions,
    ) -> Result<Transcript, EngineError> {
        let language = run_options.language.as_deref().unwrap_or("auto");
        let text = match self {
            Self::CodexAsr(client) => client
                .transcribe(pcm, language)
                .map_err(|e| format!("Codex transcription failed: {e}")),
            Self::OpenAiApi(client) => client
                .transcribe(pcm, language)
                .map_err(|e| format!("OpenAI API transcription failed: {e}")),
            Self::OpenAiLive(api_key) => OpenAiAsrClient::new(api_key.clone())
                .transcribe(pcm, language)
                .map_err(|e| format!("OpenAI API transcription failed: {e}")),
        }
        .map_err(EngineError::Failed)?;
        Ok(Transcript {
            text,
            ..Default::default()
        })
    }
}

/// A provider has no language list to gate the hint against, so every
/// explicit language reaches it and counts as applied.
pub(super) fn run_setup(language: LanguageDecision) -> RunSetup {
    let hint = language.language.clone();
    RunSetup {
        run_options: RunOptions {
            language: hint.clone(),
            ..Default::default()
        },
        language,
        languages: Vec::new(),
        applied_language_hint: hint,
        output_was_translated: false,
    }
}

impl TranscriptionManager {
    pub(super) fn remote(&self) -> Option<Arc<RemoteEngine>> {
        self.remote
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(super) fn clear_remote(&self) {
        *self.remote.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// The loaded model, or the loaded provider described as one.
    pub(super) fn loaded_info(&self) -> Option<LoadedInfo> {
        match self.remote() {
            Some(remote) => Some(remote.info()),
            None => self.engine.loaded(),
        }
    }

    pub(super) fn engine_error(&self, e: EngineError) -> anyhow::Error {
        super::engine_error(e, self.remote().is_some())
    }

    /// Loads a provider in place of a model: the worker and its model are
    /// let go, and the provider's client is built from the settings.
    pub(super) fn load_remote(&self, model_info: &ModelInfo) -> Result<()> {
        {
            let mut current_model = self.current_model_id.lock().unwrap();
            *current_model = None;
        }
        self.clear_remote();
        drop(self.engine.unload());
        self.language_detector.unload();

        let settings = get_settings(&self.app_handle);
        let remote = RemoteEngine::for_model(&model_info.id, &settings)?;
        info!("Loaded remote provider '{}'", model_info.id);
        *self.remote.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(remote));
        {
            let mut current_model = self.current_model_id.lock().unwrap();
            *current_model = Some(model_info.id.clone());
        }
        self.touch_activity();

        let _ = self.app_handle.emit(
            "model-state-changed",
            ModelStateEvent {
                event_type: "loading_completed".to_string(),
                model_id: Some(model_info.id.clone()),
                model_name: Some(model_info.name.clone()),
                error: None,
            },
        );
        for source in [NoticeSource::Dictation, NoticeSource::Model] {
            for code in [NoticeCode::ModelLoadFailed, NoticeCode::NoModelSelected] {
                notices::clear_matching(&self.app_handle, source, Some(code));
            }
        }
        Ok(())
    }

    /// A recording's live decode on a provider. Only the OpenAI live model
    /// has one: it feeds the realtime WebSocket from the router's frames. A
    /// provider without one, or a session that can't connect, reports no
    /// live result, so the recording is transcribed in one request when it
    /// stops.
    pub(super) fn run_remote_stream(
        &self,
        remote: &RemoteEngine,
        info: &LoadedInfo,
        model_id: &str,
        rx: mpsc::Receiver<StreamCmd>,
        cancelled: &AtomicBool,
    ) {
        let RemoteEngine::OpenAiLive(api_key) = remote else {
            self.router.clear();
            drain_until_finalize(rx);
            return;
        };

        let settings = get_settings(&self.app_handle);
        let plan = self.language_plan(&settings, model_id, info);
        let setup = self.setup_for(info, &settings, &plan, &[]);
        let preview_script = PreviewScript::new(
            settings.chinese_script,
            &setup.output_language(&settings, None),
        );

        let mut stream =
            match OpenAiLiveStream::connect(api_key, setup.run_options.language.as_deref()) {
                Ok(stream) => stream,
                Err(error) => {
                    error!(
                        "Live preview: OpenAI realtime session for '{}' could not start ({}); \
                         falling back to batch transcription",
                        model_id, error
                    );
                    self.router.clear();
                    drain_until_finalize(rx);
                    return;
                }
            };

        self.stream_active.store(true, Ordering::Release);
        self.touch_activity();
        info!(
            "Live streaming transcription started (model '{}', OpenAI realtime API)",
            model_id
        );

        let mut tentative = String::new();
        while let Ok(cmd) = rx.recv() {
            match cmd {
                StreamCmd::Feed(pcm) => {
                    // Audio queued ahead of a cancel is dropped, not sent.
                    if cancelled.load(Ordering::Acquire) {
                        continue;
                    }
                    self.touch_activity();
                    if let Err(error) = stream.feed(&pcm) {
                        warn!("OpenAI live feed failed: {}", error);
                    }
                    let mut changed = false;
                    for LiveEvent::Delta(delta) in stream.drain_events() {
                        tentative.push_str(&delta);
                        changed = true;
                    }
                    if changed {
                        let (committed, tentative) = preview_script.convert("", &tentative);
                        emit_stream_text(&self.app_handle, &committed, &tentative);
                    }
                }
                StreamCmd::Finalize { reply, .. } => {
                    // Fold in deltas that raced the finalize, then commit.
                    for LiveEvent::Delta(delta) in stream.drain_events() {
                        tentative.push_str(&delta);
                    }
                    let text = match stream.finalize() {
                        Ok(text) if !text.trim().is_empty() => Some(text),
                        // An empty completed transcript after live deltas:
                        // the deltas are what was said.
                        Ok(_) => Some(tentative),
                        Err(error) => {
                            error!(
                                "OpenAI live finalize failed: {}; falling back to batch transcription",
                                error
                            );
                            None
                        }
                    };
                    self.stream_active.store(false, Ordering::Release);
                    let _ = reply.send(Ok(text.map(|text| RunOutcome {
                        setup,
                        text,
                        model_detected_language: None,
                    })));
                    return;
                }
                StreamCmd::Cancel => {
                    stream.cancel();
                    break;
                }
            }
        }
        self.stream_active.store(false, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::super::{post_process_transcription_text, resolve_output_language_evidence};
    use super::*;
    use crate::audio_toolkit::OutputLanguageEvidence;
    use crate::language_detection::LanguageSource;

    #[test]
    fn remote_language_hint_controls_fillers_without_model_language_metadata() {
        let settings = AppSettings {
            selected_language: "en".to_string(),
            ..Default::default()
        };
        let setup = run_setup(LanguageDecision {
            language: Some("en".to_string()),
            source: LanguageSource::Selected,
        });
        let evidence = setup.output_language(&settings, None);
        let result =
            post_process_transcription_text("um ok".to_string(), &settings, false, &evidence, &[]);

        assert_eq!(
            evidence,
            OutputLanguageEvidence::UserSelected("en".to_string())
        );
        assert_eq!(result, "ok");
        assert_eq!(
            resolve_output_language_evidence(&settings, Some("auto"), false, &[], false),
            OutputLanguageEvidence::Unknown
        );
    }
}
