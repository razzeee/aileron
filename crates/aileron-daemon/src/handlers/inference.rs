use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::Read;
use std::path::PathBuf;
use std::sync::{
    Arc, MutexGuard, TryLockError,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::time::Duration;
use uuid::Uuid;
mod audio;
mod generation;
mod schema;
use aileron_varlink::aileron_Inference::{Call_GetReasoningCapabilities, GenerationOptions};

use crate::container::{
    AudioChunk as RuntimeAudioChunk, Container, ContainerHandle, InputMessage, InputPart,
    MAX_SYNTHESIS_LANGUAGE_HINT_BYTES, MAX_SYNTHESIS_TEXT_BYTES, MAX_SYNTHESIS_VOICE_ID_BYTES,
};
use crate::observability::{self, ObservabilityFailure};
use crate::profiles::{ArtifactHash, RuntimeCandidate};
use crate::request_execution::{self, ActiveContainerRequest, RequestCancellation};
use crate::state::{AdmissionError, ParentRequest, PromptInput, SharedState};
// VarlinkCallError is a supertrait; its methods reach us via Call_* dyn objects.
use aileron_varlink::aileron_Inference::{
    AudioChunk, Call_CancelActiveRequest, Call_CreateSession, Call_EndSession,
    Call_GetUseCaseAvailability, Call_Prewarm, Call_StreamDepth, Call_StreamDescribe,
    Call_StreamDetect, Call_StreamEmbed, Call_StreamOcr, Call_StreamRespondGuided,
    Call_StreamResponse, Call_StreamSegment, Call_StreamSubmitToolResultsGuided,
    Call_StreamSynthesize, Call_StreamTranscribe, EmbedOptions, GuidedField, ModelAvailability,
    SpeechOptions, SynthesisOptions, ToolCall, ToolDefinition, ToolResult, VarlinkCallError,
    VarlinkInterface, VisionDepthMap, VisionDetection, VisionMask, VisionOptions,
    VisionSegmentOptions,
};

pub struct InferenceHandler {
    state: SharedState,
    rt: tokio::runtime::Handle,
}

type ProfileRuntime = (
    String,
    u64,
    String,
    String,
    Vec<ArtifactHash>,
    String,
    Vec<RuntimeCandidate>,
    PathBuf,
    Vec<crate::container::RuntimeSpawnAttempt>,
);

const STREAM_RESPONSE_MEDIA_MAX_BYTES: u64 = 64 * 1024 * 1024;
const IN_FLIGHT_MEDIA_MAX_BYTES: usize = 512 * 1024 * 1024;
static IN_FLIGHT_MEDIA_BYTES: AtomicUsize = AtomicUsize::new(0);

struct MediaBudget<'a> {
    used: &'a AtomicUsize,
    reserved: usize,
}

impl Default for MediaBudget<'_> {
    fn default() -> Self {
        Self {
            used: &IN_FLIGHT_MEDIA_BYTES,
            reserved: 0,
        }
    }
}

impl MediaBudget<'_> {
    fn reserve_media_payload(&mut self, raw_bytes: usize) -> Result<(), String> {
        let base64_bytes = raw_bytes.div_ceil(3) * 4;
        let encoded_copies = 3;
        self.reserve(raw_bytes + encoded_copies * base64_bytes)
    }

    fn reserve(&mut self, bytes: usize) -> Result<(), String> {
        self.used
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(bytes)
                    .filter(|total| *total <= IN_FLIGHT_MEDIA_MAX_BYTES)
            })
            .map_err(|_| {
                format!(
                    "in-flight media exceeds memory budget of {IN_FLIGHT_MEDIA_MAX_BYTES} bytes"
                )
            })?;
        self.reserved += bytes;
        Ok(())
    }

    fn release(&mut self, bytes: usize) {
        self.reserved -= bytes;
        self.used.fetch_sub(bytes, Ordering::Relaxed);
    }
}

impl Drop for MediaBudget<'_> {
    fn drop(&mut self) {
        self.release(self.reserved);
    }
}

#[derive(Clone)]
struct ResolvedSessionRuntime {
    legacy_image_support: bool,
    prompt_grants: std::collections::HashSet<PromptInput>,
    request_id: Uuid,
    cancellation: RequestCancellation,
    app_id: String,
    use_case: String,
    profile_id: String,
    profile_epoch: u64,
    model_id: String,
    installed_at: String,
    artifact_hashes: Vec<ArtifactHash>,
    runtime_id: String,
    image_refs: Vec<RuntimeCandidate>,
    artifact_path: PathBuf,
    attempts: Vec<crate::container::RuntimeSpawnAttempt>,
    instructions: String,
}

struct EmbeddingResult {
    embedding: Vec<f64>,
    pipeline_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RequestExecutionMode {
    Interactive,
    Background,
}

impl RequestExecutionMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Interactive => "interactive",
            Self::Background => "background",
        }
    }
}

struct InteractiveExecution<'a> {
    state: &'a SharedState,
    profile_id: String,
    active: bool,
}

impl Drop for InteractiveExecution<'_> {
    fn drop(&mut self) {
        if self.active {
            self.state.end_interactive_execution(&self.profile_id);
        } else {
            self.state
                .cancel_pending_interactive_execution(&self.profile_id);
        }
    }
}

struct BackgroundExecution<'a> {
    state: &'a SharedState,
    profile_id: String,
    handle: ContainerHandle,
    preempted: Arc<AtomicBool>,
}

impl BackgroundExecution<'_> {
    fn was_preempted(&self) -> bool {
        self.preempted.load(Ordering::SeqCst)
    }
}

impl Drop for BackgroundExecution<'_> {
    fn drop(&mut self) {
        self.state
            .end_background_execution(&self.profile_id, &self.handle);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ResolveSessionError {
    Cancelled,
    SessionNotFound(String),
    ModelUnavailable(String),
    InvalidInput(String),
}

impl InferenceHandler {
    pub fn new(state: SharedState, rt: tokio::runtime::Handle) -> Self {
        Self { state, rt }
    }
}

impl VarlinkInterface for InferenceHandler {
    fn measure_request(
        &self,
        call: &mut dyn aileron_varlink::aileron_Inference::Call_MeasureRequest,
        session_id: String,
        input_json: String,
        media_paths: Vec<String>,
        guided: bool,
        fields: Vec<GuidedField>,
        tools: Vec<ToolDefinition>,
        options: GenerationOptions,
    ) -> varlink::Result<()> {
        if !guided && (!fields.is_empty() || !tools.is_empty()) {
            return call.reply_invalid_input("fields and tools require guided=true".into());
        }
        if !guided && options.response_schema.is_some() {
            return call.reply_invalid_generation_options(
                "response_schema requires guided generation".into(),
            );
        }
        match self.rt.block_on(generation::measure(
            &self.state,
            generation::Request {
                request_number: None,
                session_id,
                input: input_json,
                media_paths,
                fields: guided.then_some(fields),
                tools,
                results: None,
                options,
            },
        )) {
            Ok(measurement) => call.reply(measurement),
            Err(error) => generation::reply_error(call, error),
        }
    }

    fn get_reasoning_capabilities(
        &self,
        call: &mut dyn Call_GetReasoningCapabilities,
        session_id: String,
        request_number: Option<i64>,
    ) -> varlink::Result<()> {
        match self.rt.block_on(generation::capabilities(
            &self.state,
            &session_id,
            request_number,
        )) {
            Ok(capabilities) => call.reply(capabilities),
            Err(error) => generation::reply_error(call, error),
        }
    }

    fn stream_response(
        &self,
        call: &mut dyn Call_StreamResponse,
        session_id: String,
        input_json: String,
        media_paths: Vec<String>,
        options: GenerationOptions,
        request_number: Option<i64>,
    ) -> varlink::Result<()> {
        self.rt.block_on(generation::serve(
            &self.state,
            call,
            generation::Request {
                request_number,
                session_id,
                input: input_json,
                media_paths,
                fields: None,
                tools: Vec::new(),
                results: None,
                options,
            },
        ))
    }

    fn stream_respond_guided(
        &self,
        call: &mut dyn Call_StreamRespondGuided,
        session_id: String,
        prompt: String,
        media_paths: Vec<String>,
        fields: Vec<GuidedField>,
        tools: Vec<ToolDefinition>,
        options: GenerationOptions,
        request_number: Option<i64>,
    ) -> varlink::Result<()> {
        self.rt.block_on(generation::serve(
            &self.state,
            call,
            generation::Request {
                request_number,
                session_id,
                input: prompt,
                media_paths,
                fields: Some(fields),
                tools,
                results: None,
                options,
            },
        ))
    }

    fn stream_submit_tool_results_guided(
        &self,
        call: &mut dyn Call_StreamSubmitToolResultsGuided,
        session_id: String,
        prompt: String,
        media_paths: Vec<String>,
        results: Vec<ToolResult>,
        fields: Vec<GuidedField>,
        tools: Vec<ToolDefinition>,
        options: GenerationOptions,
        request_number: Option<i64>,
    ) -> varlink::Result<()> {
        self.rt.block_on(generation::serve(
            &self.state,
            call,
            generation::Request {
                request_number,
                session_id,
                input: prompt,
                media_paths,
                fields: Some(fields),
                tools,
                results: Some(results),
                options,
            },
        ))
    }

    fn get_use_case_availability(
        &self,
        call: &mut dyn Call_GetUseCaseAvailability,
        app_id: String,
        use_case: String,
    ) -> varlink::Result<()> {
        self.rt.block_on(async {
            let (candidates, artifact_path) = {
                let guard = self.state.0.lock().await;
                if !is_supported_use_case(&use_case) {
                    return call.reply(ModelAvailability {
                        is_available: false,
                        code: Some("unsupported_use_case".to_string()),
                        reason: format!("unsupported use-case: {use_case}"),
                    });
                }
                if !guard.config.allow_all
                    && guard
                        .permissions
                        .check(&app_id, crate::permissions::capability(&use_case))
                        == Some(false)
                {
                    return call.reply(ModelAvailability {
                        is_available: false,
                        code: Some("permission_denied".to_string()),
                        reason: format!("{app_id} is denied permission for {use_case}"),
                    });
                }
                let profile_id = match assigned_profile_id_for_use_case(&guard, &use_case) {
                    Some(profile_id) => profile_id,
                    None => {
                        return call.reply(ModelAvailability {
                            is_available: false,
                            code: Some("no_profile_assigned".to_string()),
                            reason: format!("no profile assigned for {use_case}"),
                        });
                    }
                };
                let profile = match guard.profiles.get(&profile_id) {
                    Some(profile) => profile,
                    None => {
                        return call.reply(ModelAvailability {
                            is_available: false,
                            code: Some("profile_not_installed".to_string()),
                            reason: format!("assigned profile {profile_id} is not installed"),
                        });
                    }
                };
                if let Err(reason) = validate_runtime_profile_compatibility(&use_case, profile) {
                    return call.reply(ModelAvailability {
                        is_available: false,
                        code: Some("artifact_missing".to_string()),
                        reason,
                    });
                }
                let candidates = guard
                    .runtimes
                    .local_candidates_for_profile(profile, guard.variant);
                if candidates.is_empty() {
                    return call.reply(ModelAvailability {
                        is_available: false,
                        code: Some("runtime_unsupported".to_string()),
                        reason: format!(
                            "runtime {} does not support {}",
                            profile.runtime_id,
                            guard.variant.as_tag()
                        ),
                    });
                }
                (candidates, profile.artifact_path.clone())
            };
            let (oci_store, system_oci_store) = {
                let containers = self.state.2.lock().await;
                (
                    containers.oci_store.clone(),
                    containers.system_oci_store.clone(),
                )
            };

            if !artifact_path.exists() {
                return call.reply(ModelAvailability {
                    is_available: false,
                    code: Some("artifact_missing".to_string()),
                    reason: format!("artifact path {} is missing", artifact_path.display()),
                });
            }

            let runtime_exists = candidates.iter().any(|candidate| {
                crate::container::runtime_rootfs_path_in_stores(
                    &oci_store,
                    &system_oci_store,
                    &candidate.image_ref,
                )
                .is_some()
            });

            call.reply(ModelAvailability {
                is_available: runtime_exists,
                code: Some(if runtime_exists {
                    "available".to_string()
                } else {
                    "runtime_missing".to_string()
                }),
                reason: if runtime_exists {
                    "available".to_string()
                } else {
                    runtime_missing_reason(&candidates)
                },
            })
        })
    }

    fn create_session(
        &self,
        call: &mut dyn Call_CreateSession,
        app_id: String,
        use_case: String,
        instructions: String,
    ) -> varlink::Result<()> {
        self.rt.block_on(async {
            match create_session_record(&self.state, app_id, use_case, instructions, None).await {
                Ok((session_id, profile_id)) => {
                    let result = call.reply(session_id.clone(), profile_id, Some(true));
                    if result.is_err() {
                        self.state.0.lock().await.remove_session(&session_id);
                    }
                    result
                }
                Err(error) => error.reply(call),
            }
        })
    }

    fn create_spoken_reply(
        &self,
        call: &mut dyn aileron_varlink::inference::Call_CreateSpokenReply,
        app_id: String,
        language_session_id: String,
        request_number: i64,
    ) -> varlink::Result<()> {
        self.rt.block_on(async {
            match create_session_record(
                &self.state,
                app_id,
                "speech.synthesize".into(),
                String::new(),
                Some(ParentRequest {
                    session_id: language_session_id,
                    request_number,
                }),
            )
            .await
            {
                Ok((id, _)) => {
                    let result = call.reply(id.clone());
                    if result.is_err() {
                        self.state.0.lock().await.remove_session(&id);
                    }
                    result
                }
                Err(error) => error.reply(call),
            }
        })
    }

    fn enable_image_input(
        &self,
        call: &mut dyn aileron_varlink::inference::Call_EnableImageInput,
        session_id: String,
        input_json: String,
        media_count: i64,
    ) -> varlink::Result<()> {
        self.rt.block_on(async {
            match enable_prompt_input(
                &self.state,
                session_id,
                &input_json,
                media_count,
                PromptInput::Image,
            )
            .await
            {
                Ok(()) => call.reply(),
                Err(error) => error.reply(call),
            }
        })
    }

    fn enable_audio_input(
        &self,
        call: &mut dyn aileron_varlink::inference::Call_EnableAudioInput,
        session_id: String,
        input_json: String,
        media_count: i64,
    ) -> varlink::Result<()> {
        self.rt.block_on(async {
            match enable_prompt_input(
                &self.state,
                session_id,
                &input_json,
                media_count,
                PromptInput::Audio,
            )
            .await
            {
                Ok(()) => call.reply(),
                Err(error) => error.reply(call),
            }
        })
    }

    fn prewarm(&self, call: &mut dyn Call_Prewarm, session_id: String) -> varlink::Result<()> {
        self.rt.block_on(async {
            let resolved =
                match resolve_session_runtime(&self.state, &session_id, None, |_| Ok(())).await {
                    Ok(resolved) => resolved,
                    Err(ResolveSessionError::Cancelled) => {
                        return call
                            .reply_request_cancelled(request_execution::request_cancelled_reason());
                    }
                    Err(ResolveSessionError::SessionNotFound(id)) => {
                        return call.reply_session_not_found(id);
                    }
                    Err(ResolveSessionError::ModelUnavailable(reason)) => {
                        return call.reply_model_unavailable(reason);
                    }
                    Err(ResolveSessionError::InvalidInput(reason)) => {
                        return call.reply_invalid_input(reason);
                    }
                };

            if let Err(e) = with_locked_container(
                "Prewarm",
                &self.state,
                &session_id,
                resolved.clone(),
                RequestExecutionMode::Interactive,
                std::convert::identity,
                |_container, _handle, _spawned| Ok(()),
            )
            .await
            {
                return reply_generation_failure(call, e);
            }

            call.reply()
        })
    }

    fn stream_transcribe(
        &self,
        call: &mut dyn Call_StreamTranscribe,
        session_id: String,
        audio_path: String,
        options: SpeechOptions,
        request_number: Option<i64>,
    ) -> varlink::Result<()> {
        self.rt.block_on(async {
            let result = stream_transcription(
                &self.state,
                session_id,
                request_number,
                TranscriptionInput::Single(audio_path),
                options,
                call.wants_more(),
                |_, token, event| {
                    call.set_continues(event != ClipEvent::BatchComplete);
                    call.reply(token)
                },
            )
            .await;
            call.set_continues(false);
            result.or_else(|error| error.reply(call))
        })
    }

    fn stream_transcribe_clips(
        &self,
        call: &mut dyn aileron_varlink::inference::Call_StreamTranscribeClips,
        session_id: String,
        media_paths: Vec<String>,
        options: SpeechOptions,
        request_number: Option<i64>,
    ) -> varlink::Result<()> {
        if !call.wants_more() {
            return call.reply_invalid_input("clip batches require a streaming call".into());
        }
        let result = self.rt.block_on(stream_transcription(
            &self.state,
            session_id,
            request_number,
            TranscriptionInput::Clips(media_paths),
            options,
            true,
            |index, token, event| {
                call.set_continues(event != ClipEvent::BatchComplete);
                call.reply(index as i64, token, event != ClipEvent::Fragment)
            },
        ));
        call.set_continues(false);
        result.or_else(|error| error.reply(call))
    }

    fn stream_synthesize(
        &self,
        call: &mut dyn Call_StreamSynthesize,
        session_id: String,
        text: String,
        options: SynthesisOptions,
        request_number: Option<i64>,
    ) -> varlink::Result<()> {
        self.rt.block_on(async {
            stream_synthesis(&self.state, call, session_id, request_number, text, options)
                .await
                .or_else(|error| error.reply(call))
        })
    }

    fn stream_describe(
        &self,
        call: &mut dyn Call_StreamDescribe,
        session_id: String,
        image_path: String,
        instructions: String,
        options: VisionOptions,
        request_number: Option<i64>,
    ) -> varlink::Result<()> {
        self.rt.block_on(async {
            match stream_vision_text(
                &self.state,
                call,
                session_id,
                request_number,
                image_path,
                instructions,
                options,
            )
            .await
            {
                Ok(()) => Ok(()),
                Err(VisionError::SessionNotFound(id)) => call.reply_session_not_found(id),
                Err(VisionError::ModelUnavailable(reason)) => call.reply_model_unavailable(reason),
                Err(VisionError::InvalidInput(reason)) => call.reply_invalid_input(reason),
                Err(VisionError::Failed(reason)) => reply_generation_failure(call, reason),
                Err(VisionError::Reply(e)) => Err(e),
            }
        })
    }

    fn stream_ocr(
        &self,
        call: &mut dyn Call_StreamOcr,
        session_id: String,
        image_path: String,
        instructions: String,
        options: VisionOptions,
        request_number: Option<i64>,
    ) -> varlink::Result<()> {
        self.rt.block_on(async {
            match stream_vision_text(
                &self.state,
                call,
                session_id,
                request_number,
                image_path,
                instructions,
                options,
            )
            .await
            {
                Ok(()) => Ok(()),
                Err(VisionError::SessionNotFound(id)) => call.reply_session_not_found(id),
                Err(VisionError::ModelUnavailable(reason)) => call.reply_model_unavailable(reason),
                Err(VisionError::InvalidInput(reason)) => call.reply_invalid_input(reason),
                Err(VisionError::Failed(reason)) => reply_generation_failure(call, reason),
                Err(VisionError::Reply(e)) => Err(e),
            }
        })
    }

    fn stream_detect(
        &self,
        call: &mut dyn Call_StreamDetect,
        session_id: String,
        image_path: String,
        instructions: String,
        options: VisionOptions,
        request_number: Option<i64>,
    ) -> varlink::Result<()> {
        self.rt.block_on(async {
            match vision_detections(
                &self.state,
                session_id,
                request_number,
                image_path,
                instructions,
                options,
            )
            .await
            {
                Ok(detections) => call.reply(detections),
                Err(VisionError::SessionNotFound(id)) => call.reply_session_not_found(id),
                Err(VisionError::ModelUnavailable(reason)) => call.reply_model_unavailable(reason),
                Err(VisionError::InvalidInput(reason)) => call.reply_invalid_input(reason),
                Err(VisionError::Failed(reason)) => reply_generation_failure(call, reason),
                Err(VisionError::Reply(e)) => Err(e),
            }
        })
    }

    fn stream_segment(
        &self,
        call: &mut dyn Call_StreamSegment,
        session_id: String,
        image_path: String,
        instructions: String,
        options: VisionSegmentOptions,
        request_number: Option<i64>,
    ) -> varlink::Result<()> {
        self.rt.block_on(async {
            match vision_masks(
                &self.state,
                session_id,
                request_number,
                image_path,
                instructions,
                options,
            )
            .await
            {
                Ok(masks) => call.reply(masks),
                Err(VisionError::SessionNotFound(id)) => call.reply_session_not_found(id),
                Err(VisionError::ModelUnavailable(reason)) => call.reply_model_unavailable(reason),
                Err(VisionError::InvalidInput(reason)) => call.reply_invalid_input(reason),
                Err(VisionError::Failed(reason)) => reply_generation_failure(call, reason),
                Err(VisionError::Reply(e)) => Err(e),
            }
        })
    }

    fn stream_depth(
        &self,
        call: &mut dyn Call_StreamDepth,
        session_id: String,
        image_path: String,
        instructions: String,
        options: VisionOptions,
        request_number: Option<i64>,
    ) -> varlink::Result<()> {
        self.rt.block_on(async {
            match vision_depth(
                &self.state,
                session_id,
                request_number,
                image_path,
                instructions,
                options,
            )
            .await
            {
                Ok(depth) => call.reply(depth),
                Err(VisionError::SessionNotFound(id)) => call.reply_session_not_found(id),
                Err(VisionError::ModelUnavailable(reason)) => call.reply_model_unavailable(reason),
                Err(VisionError::InvalidInput(reason)) => call.reply_invalid_input(reason),
                Err(VisionError::Failed(reason)) => reply_generation_failure(call, reason),
                Err(VisionError::Reply(e)) => Err(e),
            }
        })
    }

    fn stream_classify(
        &self,
        call: &mut dyn aileron_varlink::aileron_Inference::Call_StreamClassify,
        session_id: String,
        text: String,
        questions_json: String,
        options: aileron_varlink::aileron_Inference::ClassifyOptions,
        request_number: Option<i64>,
    ) -> varlink::Result<()> {
        let execution_mode = match parse_execution_mode(&options.execution_mode) {
            Ok(mode) => mode,
            Err(reason) => return call.reply_invalid_input(reason),
        };
        let questions = match classification_questions(&text, &questions_json) {
            Ok(value) => value,
            Err(reason) => return call.reply_invalid_input(reason),
        };
        let result = self.rt.block_on(async {
            let resolved =
                resolve_session_runtime(&self.state, &session_id, request_number, |token| {
                    ensure_exact_use_case(token, "language.classify", "StreamClassify")
                })
                .await
                .map_err(GenerationError::from)?;
            let cancellation = resolved.cancellation.clone();
            with_locked_container(
                "StreamClassify",
                &self.state,
                &session_id,
                resolved,
                execution_mode,
                GenerationError::Failed,
                |container, handle, spawned| {
                    let answers = container.classify(text, questions, execution_mode.as_str());
                    cancellation
                        .ensure_not_cancelled_or_terminate_spawned(handle, spawned)
                        .map_err(GenerationError::Failed)?;
                    answers.map_err(|error| GenerationError::Failed(error.to_string()))
                },
            )
            .await
        });
        match result {
            Ok(answers) => call.reply(answers),
            Err(error) => generation::reply_error(call, error),
        }
    }

    fn stream_embed(
        &self,
        call: &mut dyn Call_StreamEmbed,
        session_id: String,
        text: String,
        options: EmbedOptions,
        request_number: Option<i64>,
    ) -> varlink::Result<()> {
        self.rt.block_on(async {
            match embedding_vector(&self.state, session_id, request_number, text, options).await {
                Ok(result) => call.reply(result.embedding, result.pipeline_id),
                Err(error) => generation::reply_error(call, error),
            }
        })
    }

    fn cancel_request(
        &self,
        call: &mut dyn aileron_varlink::aileron_Inference::Call_CancelRequest,
        session_id: String,
        request_number: i64,
    ) -> varlink::Result<()> {
        if request_number <= 0 {
            return call.reply_invalid_input("request_number must be positive".into());
        }
        self.rt.block_on(async {
            let mut guard = self.state.0.lock().await;
            if !guard.cancel_request(&session_id, request_number) {
                return call.reply_session_not_found(session_id);
            }
            drop(guard);
            call.reply()
        })
    }

    fn end_session(
        &self,
        call: &mut dyn Call_EndSession,
        session_id: String,
    ) -> varlink::Result<()> {
        self.rt.block_on(async {
            let (profile_id, app_id, use_case) = {
                let mut guard = self.state.0.lock().await;
                let Some(session) = guard.remove_session(&session_id) else {
                    return call.reply_session_not_found(session_id);
                };

                session.tools.lock().unwrap().cancel();
                (session.profile_id, session.app_id, session.use_case)
            };
            request_execution::terminate_active_container_handles_for_session(
                &self.state,
                &profile_id,
                &session_id,
            )
            .await;
            observability::log_session_ended(observability::SessionFields {
                session_id: &session_id,
                app_id: &app_id,
                use_case: &use_case,
                profile_id: &profile_id,
            });
            call.reply()
        })
    }

    fn cancel_active_request(
        &self,
        call: &mut dyn Call_CancelActiveRequest,
        session_id: String,
    ) -> varlink::Result<()> {
        self.rt.block_on(async {
            let (profile_id, handles) = {
                let guard = self.state.0.lock().await;
                let Some(session) = guard.sessions.get(&session_id) else {
                    return call.reply_session_not_found(session_id);
                };
                let handles = self
                    .state
                    .cancel_active_requests(&session_id, &session.cancellation);
                session.tools.lock().unwrap().cancel();
                (session.profile_id.clone(), handles)
            };
            request_execution::finish_terminating_container_handles(
                &self.state,
                &profile_id,
                handles,
            )
            .await;
            call.reply()
        })
    }
}

enum SessionAdmissionError {
    SessionNotFound(String),
    PermissionPromptRequired(String, String),
    PermissionDenied(String, String),
    ModelUnavailable(String),
    InvalidInput(String),
}

impl SessionAdmissionError {
    fn reply(self, call: &mut dyn VarlinkCallError) -> varlink::Result<()> {
        match self {
            Self::SessionNotFound(id) => call.reply_session_not_found(id),
            Self::PermissionPromptRequired(app, capability) => {
                call.reply_permission_prompt_required(app, capability)
            }
            Self::PermissionDenied(app, capability) => {
                call.reply_permission_denied(app, capability)
            }
            Self::ModelUnavailable(reason) => call.reply_model_unavailable(reason),
            Self::InvalidInput(reason) => call.reply_invalid_input(reason),
        }
    }
}

async fn enable_prompt_input(
    state: &SharedState,
    session_id: String,
    input: &str,
    media_count: i64,
    kind: PromptInput,
) -> Result<(), SessionAdmissionError> {
    match kind {
        PromptInput::Image => {
            check_image_references(input, media_count)
                .map_err(SessionAdmissionError::InvalidInput)?;
        }
        PromptInput::Audio
            if media_references(input, media_count)
                .map_err(SessionAdmissionError::InvalidInput)?
                .audio => {}
        _ => {
            return Err(SessionAdmissionError::InvalidInput(
                "prompt lacks the requested input modality".into(),
            ));
        }
    };
    let mut guard = state.0.lock().await;
    let session = guard
        .sessions
        .get(&session_id)
        .ok_or_else(|| SessionAdmissionError::SessionNotFound(session_id.clone()))?;
    ensure_language_generation_use_case(&session.use_case)
        .map_err(SessionAdmissionError::InvalidInput)?;
    let app_id = session.app_id.clone();
    authorize_capability(&mut guard, &app_id, kind.capability())?;
    let session = guard.sessions.get_mut(&session_id).unwrap();
    session.prompt_grants.insert(kind);
    Ok(())
}

async fn create_session_record(
    state: &SharedState,
    app_id: String,
    use_case: String,
    instructions: String,
    spoken_parent: Option<ParentRequest>,
) -> Result<(String, String), SessionAdmissionError> {
    let mut guard = state.0.lock().await;
    if let Some(link) = &spoken_parent {
        let parent = guard
            .sessions
            .get(&link.session_id)
            .filter(|s| s.app_id == app_id)
            .ok_or_else(|| SessionAdmissionError::SessionNotFound(link.session_id.clone()))?;
        if !is_language_generation_use_case(&parent.use_case)
            || !parent.numbered_requests.can_link(link.request_number)
            || guard
                .sessions
                .values()
                .any(|s| s.spoken_parent == spoken_parent)
        {
            return Err(SessionAdmissionError::InvalidInput(
                "invalid spoken reply request".into(),
            ));
        }
    }

    if app_id.trim().is_empty() {
        return Err(SessionAdmissionError::InvalidInput(
            "app id is required".to_string(),
        ));
    }

    if !is_supported_use_case(&use_case) {
        return Err(SessionAdmissionError::InvalidInput(format!(
            "unsupported use-case: {use_case}"
        )));
    }

    let profile_id = assigned_profile_id_for_use_case(&guard, &use_case).ok_or_else(|| {
        SessionAdmissionError::ModelUnavailable(format!("no profile assigned for {use_case}"))
    })?;
    let profile = guard.profiles.get(&profile_id).ok_or_else(|| {
        SessionAdmissionError::ModelUnavailable(format!(
            "assigned profile {profile_id} is not installed"
        ))
    })?;
    validate_runtime_profile_compatibility(&use_case, profile)
        .map_err(SessionAdmissionError::ModelUnavailable)?;

    authorize_capability(
        &mut guard,
        &app_id,
        crate::permissions::capability(&use_case),
    )?;

    let session_id = Uuid::new_v4().to_string();
    let session = crate::state::Session {
        spoken_parent,
        prompt_grants: Default::default(),
        numbered_requests: Default::default(),
        cancellation: Default::default(),
        tools: Default::default(),
        session_id: session_id.clone(),
        app_id,
        use_case,
        profile_id: profile_id.clone(),
        instructions,
        started_at: chrono::Utc::now(),
    };
    observability::log_session_created(observability::SessionFields {
        session_id: &session.session_id,
        app_id: &session.app_id,
        use_case: &session.use_case,
        profile_id: &session.profile_id,
    });
    guard.sessions.insert(session_id.clone(), session);
    Ok((session_id, profile_id))
}

fn is_supported_use_case(use_case: &str) -> bool {
    crate::manifests::SUPPORTED_USE_CASES.contains(&use_case)
}

fn authorize_capability(
    guard: &mut crate::state::Inner,
    app: &str,
    capability: &str,
) -> Result<(), SessionAdmissionError> {
    if guard.config.allow_all {
        return Ok(());
    }
    match guard.permissions.check(app, capability) {
        Some(true) => Ok(()),
        Some(false) => Err(SessionAdmissionError::PermissionDenied(
            app.into(),
            capability.into(),
        )),
        None if guard.config.auto_grant => {
            tracing::info!("auto-granting {app} / {capability} (AILERON_AUTO_GRANT)");
            guard
                .permissions
                .set(app.into(), capability.into(), true)
                .map_err(|e| SessionAdmissionError::ModelUnavailable(e.to_string()))
        }
        None => Err(SessionAdmissionError::PermissionPromptRequired(
            app.into(),
            capability.into(),
        )),
    }
}

fn assigned_profile_id_for_use_case(guard: &crate::state::Inner, use_case: &str) -> Option<String> {
    if let Some(profile_id) = guard.assignments.get(use_case) {
        if use_case == "language.classify"
            && !guard
                .profiles
                .get(profile_id)
                .is_some_and(|profile| profile.supports_use_case(use_case))
        {
            return None;
        }
        return Some(profile_id.to_string());
    }

    if use_case == "speech.translate" {
        let profile_id = guard.assignments.get("speech.transcribe")?;
        let profile = guard.profiles.get(profile_id)?;
        if profile.supports_use_case("speech.translate") {
            return Some(profile_id.to_string());
        }
    }

    None
}

enum TranscriptionInput {
    Single(String),
    Clips(Vec<String>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ClipEvent {
    Fragment,
    ClipComplete,
    BatchComplete,
}

async fn stream_transcription(
    state: &SharedState,
    session_id: String,
    request_number: Option<i64>,
    input: TranscriptionInput,
    options: SpeechOptions,
    wants_more: bool,
    mut emit: impl FnMut(usize, String, ClipEvent) -> varlink::Result<()>,
) -> Result<(), SpeechError> {
    let execution_mode =
        parse_execution_mode(&options.execution_mode).map_err(SpeechError::InvalidInput)?;
    let resolved = resolve_session_runtime(state, &session_id, request_number, |use_case| {
        ensure_speech_use_case(use_case).map(|_| ())
    })
    .await
    .map_err(SpeechError::from)?;
    let task = ensure_speech_use_case(&resolved.use_case).map_err(SpeechError::InvalidInput)?;
    let mut media_budget = MediaBudget::default();
    let batch = matches!(&input, TranscriptionInput::Clips(_));
    let paths = match input {
        TranscriptionInput::Single(path) => vec![path],
        TranscriptionInput::Clips(paths) => paths,
    };
    if !(1..=8).contains(&paths.len()) {
        return Err(SpeechError::InvalidInput(
            "expected one to eight audio clips".into(),
        ));
    }
    let mut remaining = STREAM_RESPONSE_MEDIA_MAX_BYTES;
    let mut clips = Vec::new();
    for (index, path) in paths.iter().enumerate() {
        let bytes =
            read_media_path_with_limit(path, &mut media_budget, remaining).map_err(|error| {
                tracing::debug!(index, %error, "could not read audio input");
                SpeechError::InvalidInput(format!(
                    "clip {index}: could not read audio within the input limit"
                ))
            })?;
        remaining -= bytes.len() as u64;
        let mut silent = batch;
        if batch {
            let (samples, trailing) = bytes.as_chunks::<4>();
            if samples.is_empty() || !trailing.is_empty() {
                return Err(SpeechError::InvalidInput(format!(
                    "clip {index}: expected nonempty, complete f32le samples"
                )));
            }
            for sample in samples {
                let sample = f32::from_le_bytes(*sample);
                if !sample.is_finite() {
                    return Err(SpeechError::InvalidInput(format!(
                        "clip {index}: invalid PCM sample"
                    )));
                }
                silent &= sample == 0.0;
            }
        }
        clips.push((bytes, silent));
    }
    let validate_silent_hint =
        !options.source_language_hint.is_empty() && clips.iter().all(|(_, silent)| *silent);
    with_locked_container(
        if batch {
            "StreamTranscribeClips"
        } else {
            "StreamTranscribe"
        },
        state,
        &session_id,
        resolved.clone(),
        execution_mode,
        SpeechError::Failed,
        |container, _handle, _spawned| {
            for (index, (audio_bytes, silent)) in clips.into_iter().enumerate() {
                if resolved.cancellation.is_cancelled() {
                    return Err(SpeechError::Failed(
                        request_execution::request_cancelled_reason(),
                    ));
                }
                let completion = if index + 1 == paths.len() {
                    ClipEvent::BatchComplete
                } else {
                    ClipEvent::ClipComplete
                };
                if silent && !(index == 0 && validate_silent_hint) {
                    emit(index, String::new(), completion).map_err(SpeechError::Reply)?;
                    continue;
                }
                let mut pending_token: Option<String> = None;
                let mut reply_error: Option<varlink::Error> = None;
                let mut cancelled = false;

                let result = container.stream_transcribe(
                    audio_bytes,
                    Some(&options.source_language_hint),
                    task,
                    execution_mode.as_str(),
                    |token| {
                        if cancelled || resolved.cancellation.is_cancelled() {
                            cancelled = true;
                            return;
                        }
                        if silent {
                            return;
                        }

                        if !wants_more {
                            pending_token = Some(token);
                            return;
                        }

                        if reply_error.is_some() {
                            return;
                        }

                        if let Some(previous) = pending_token.replace(token)
                            && let Err(e) = emit(index, previous, ClipEvent::Fragment)
                        {
                            reply_error = Some(e);
                        }
                    },
                );

                if let Some(e) = reply_error {
                    return Err(SpeechError::Reply(e));
                }
                if cancelled || resolved.cancellation.is_cancelled() {
                    return Err(SpeechError::Failed(
                        request_execution::request_cancelled_reason(),
                    ));
                }

                if let Err(e) = result {
                    return Err(if batch {
                        SpeechError::ClipFailed(index, e.to_string())
                    } else {
                        SpeechError::Failed(e.to_string())
                    });
                }

                emit(index, pending_token.unwrap_or_default(), completion)
                    .map_err(SpeechError::Reply)?;
            }
            Ok(())
        },
    )
    .await
}

async fn stream_synthesis(
    state: &SharedState,
    call: &mut dyn Call_StreamSynthesize,
    session_id: String,
    request_number: Option<i64>,
    text: String,
    options: SynthesisOptions,
) -> Result<(), SpeechError> {
    let execution_mode =
        parse_execution_mode(&options.execution_mode).map_err(SpeechError::InvalidInput)?;
    validate_synthesis_input(&text, &options).map_err(SpeechError::InvalidInput)?;
    let resolved = resolve_session_runtime(state, &session_id, request_number, |use_case| {
        ensure_exact_use_case(use_case, "speech.synthesize", "StreamSynthesize")
    })
    .await
    .map_err(SpeechError::from)?;

    let terminal = with_locked_container(
        "StreamSynthesize",
        state,
        &session_id,
        resolved.clone(),
        execution_mode,
        SpeechError::Failed,
        |container, _handle, _spawned| {
            let wants_more = call.wants_more();
            let mut pending_chunk: Option<AudioChunk> = None;
            let mut terminal_metadata: Option<(i64, i64, String)> = None;
            let mut reply_error: Option<varlink::Error> = None;
            let mut cancelled = false;
            let result = container.stream_synthesize(
                &text,
                &options.voice_id,
                &options.language_hint,
                execution_mode.as_str(),
                |chunk: RuntimeAudioChunk| {
                    if resolved.cancellation.is_cancelled() {
                        cancelled = true;
                        anyhow::bail!(request_execution::request_cancelled_reason());
                    }
                    terminal_metadata = Some((
                        chunk.sample_rate,
                        chunk.channels,
                        chunk.sample_format.clone(),
                    ));
                    let chunk = AudioChunk {
                        audio_base64: chunk.audio_base64,
                        sample_rate: chunk.sample_rate,
                        channels: chunk.channels,
                        sample_format: chunk.sample_format,
                    };
                    if wants_more {
                        call.set_continues(true);
                        if let Err(error) = call.reply(chunk) {
                            reply_error = Some(error);
                            anyhow::bail!("failed to send synthesis stream reply");
                        }
                    } else {
                        pending_chunk = Some(chunk);
                    }
                    Ok(())
                },
            );

            if let Some(error) = reply_error {
                return Err(SpeechError::Reply(error));
            }
            if cancelled || resolved.cancellation.is_cancelled() {
                if wants_more {
                    call.set_continues(false);
                }
                return Err(SpeechError::Failed(
                    request_execution::request_cancelled_reason(),
                ));
            }
            if let Err(error) = result {
                if wants_more {
                    call.set_continues(false);
                }
                return Err(SpeechError::Failed(error.to_string()));
            }

            if wants_more {
                let (sample_rate, channels, sample_format) = terminal_metadata
                    .expect("validated synthesis stream has at least one audio chunk");
                call.set_continues(false);
                Ok(AudioChunk {
                    audio_base64: String::new(),
                    sample_rate,
                    channels,
                    sample_format,
                })
            } else {
                Ok(pending_chunk.expect("validated synthesis stream has audio"))
            }
        },
    )
    .await?;
    call.reply(terminal).map_err(SpeechError::Reply)
}

fn validate_synthesis_input(text: &str, options: &SynthesisOptions) -> Result<(), String> {
    if text.trim().is_empty() {
        return Err("synthesis text must not be empty".to_string());
    }
    if text.len() > MAX_SYNTHESIS_TEXT_BYTES {
        return Err(format!(
            "synthesis text exceeds maximum size of {MAX_SYNTHESIS_TEXT_BYTES} UTF-8 bytes"
        ));
    }
    if text.contains('\0') {
        return Err("synthesis text must not contain NUL characters".to_string());
    }
    validate_synthesis_option("voice_id", &options.voice_id, MAX_SYNTHESIS_VOICE_ID_BYTES)?;
    validate_synthesis_option(
        "language_hint",
        &options.language_hint,
        MAX_SYNTHESIS_LANGUAGE_HINT_BYTES,
    )
}

fn validate_synthesis_option(name: &str, value: &str, max_bytes: usize) -> Result<(), String> {
    if value.len() > max_bytes {
        return Err(format!(
            "{name} exceeds maximum size of {max_bytes} UTF-8 bytes"
        ));
    }
    if value.chars().any(char::is_control) {
        return Err(format!("{name} must not contain control characters"));
    }
    Ok(())
}

async fn stream_vision_text<C: TextStreamCall + ?Sized>(
    state: &SharedState,
    call: &mut C,
    session_id: String,
    request_number: Option<i64>,
    image_path: String,
    instructions: String,
    options: VisionOptions,
) -> Result<(), VisionError> {
    let expected_use_case = C::USE_CASE;
    let execution_mode =
        parse_execution_mode(&options.execution_mode).map_err(VisionError::InvalidInput)?;
    let method = if expected_use_case == "vision.describe" {
        "StreamDescribe"
    } else {
        "StreamOcr"
    };
    let resolved = resolve_session_runtime(state, &session_id, request_number, |use_case| {
        ensure_exact_use_case(use_case, expected_use_case, method)
    })
    .await
    .map_err(VisionError::from)?;
    let mut media_budget = MediaBudget::default();
    let image_bytes =
        read_media_path(&image_path, &mut media_budget).map_err(VisionError::InvalidInput)?;
    let terminal = with_locked_container(
        method,
        state,
        &session_id,
        resolved.clone(),
        execution_mode,
        VisionError::Failed,
        |container, _handle, _spawned| {
            let wants_more = call.wants_more();
            let mut pending_token: Option<String> = None;
            let mut reply_error: Option<varlink::Error> = None;
            let mut saw_token = false;
            let mut cancelled = false;

            let result = if expected_use_case == "vision.describe" {
                container.stream_describe(
                    image_bytes,
                    &instructions,
                    execution_mode.as_str(),
                    |token| {
                        if cancelled || resolved.cancellation.is_cancelled() {
                            cancelled = true;
                            return;
                        }
                        forward_text_stream_token(
                            call,
                            wants_more,
                            token,
                            &mut pending_token,
                            &mut saw_token,
                            &mut reply_error,
                        );
                    },
                )
            } else {
                container.stream_ocr(
                    image_bytes,
                    &instructions,
                    execution_mode.as_str(),
                    |token| {
                        if cancelled || resolved.cancellation.is_cancelled() {
                            cancelled = true;
                            return;
                        }
                        forward_text_stream_token(
                            call,
                            wants_more,
                            token,
                            &mut pending_token,
                            &mut saw_token,
                            &mut reply_error,
                        );
                    },
                )
            };

            if let Some(e) = reply_error {
                return Err(VisionError::Reply(e));
            }
            if cancelled || resolved.cancellation.is_cancelled() {
                if wants_more {
                    call.set_continues(false);
                }
                return Err(VisionError::Failed(
                    request_execution::request_cancelled_reason(),
                ));
            }
            if let Err(e) = result {
                if wants_more {
                    call.set_continues(false);
                }
                return Err(VisionError::Failed(e.to_string()));
            }
            if !saw_token && !vision_text_allows_empty_output(expected_use_case) {
                return Err(VisionError::Failed("model returned no output".to_string()));
            }

            if wants_more {
                call.set_continues(false);
            }
            Ok(pending_token.unwrap_or_default())
        },
    )
    .await?;
    call.reply_token(terminal).map_err(VisionError::Reply)
}

fn forward_text_stream_token<C: TextStreamCall + ?Sized>(
    call: &mut C,
    wants_more: bool,
    token: String,
    pending_token: &mut Option<String>,
    saw_token: &mut bool,
    reply_error: &mut Option<varlink::Error>,
) {
    if !token.is_empty() {
        *saw_token = true;
    }
    if !wants_more {
        *pending_token = Some(token);
        return;
    }

    if reply_error.is_some() {
        return;
    }

    if let Some(previous) = pending_token.replace(token) {
        call.set_continues(true);
        if let Err(e) = call.reply_token(previous) {
            *reply_error = Some(e);
        }
    }
}

fn vision_text_allows_empty_output(expected_use_case: &str) -> bool {
    expected_use_case == "vision.ocr"
}

async fn vision_detections(
    state: &SharedState,
    session_id: String,
    request_number: Option<i64>,
    image_path: String,
    instructions: String,
    options: VisionOptions,
) -> Result<Vec<VisionDetection>, VisionError> {
    let execution_mode =
        parse_execution_mode(&options.execution_mode).map_err(VisionError::InvalidInput)?;
    let resolved = resolve_session_runtime(state, &session_id, request_number, |use_case| {
        ensure_exact_use_case(use_case, "vision.detect", "StreamDetect")
    })
    .await
    .map_err(VisionError::from)?;
    let mut media_budget = MediaBudget::default();
    let image_bytes =
        read_media_path(&image_path, &mut media_budget).map_err(VisionError::InvalidInput)?;
    with_locked_container(
        "StreamDetect",
        state,
        &session_id,
        resolved.clone(),
        execution_mode,
        VisionError::Failed,
        |container, handle, spawned| {
            let result = container
                .detect(image_bytes, &instructions, execution_mode.as_str())
                .map(|detections| {
                    detections
                        .into_iter()
                        .map(|detection| VisionDetection {
                            label: detection.label,
                            confidence: detection.confidence,
                            x: detection.x,
                            y: detection.y,
                            width: detection.width,
                            height: detection.height,
                        })
                        .collect()
                })
                .map_err(|e| VisionError::Failed(e.to_string()));
            resolved
                .cancellation
                .ensure_not_cancelled_or_terminate_spawned(handle, spawned)
                .map_err(VisionError::Failed)?;
            result
        },
    )
    .await
}

async fn vision_masks(
    state: &SharedState,
    session_id: String,
    request_number: Option<i64>,
    image_path: String,
    instructions: String,
    options: VisionSegmentOptions,
) -> Result<Vec<VisionMask>, VisionError> {
    let execution_mode =
        parse_execution_mode(&options.execution_mode).map_err(VisionError::InvalidInput)?;
    let resolved = resolve_session_runtime(state, &session_id, request_number, |use_case| {
        ensure_exact_use_case(use_case, "vision.segment", "StreamSegment")
    })
    .await
    .map_err(VisionError::from)?;
    let mut media_budget = MediaBudget::default();
    let image_bytes =
        read_media_path(&image_path, &mut media_budget).map_err(VisionError::InvalidInput)?;
    let points = options
        .points
        .into_iter()
        .map(|point| crate::container::VisionPointPrompt {
            x: point.x,
            y: point.y,
            positive: point.positive,
        })
        .collect::<Vec<_>>();
    let boxes = options
        .boxes
        .into_iter()
        .map(|bbox| crate::container::VisionBoxPrompt {
            x: bbox.x,
            y: bbox.y,
            width: bbox.width,
            height: bbox.height,
        })
        .collect::<Vec<_>>();
    with_locked_container(
        "StreamSegment",
        state,
        &session_id,
        resolved.clone(),
        execution_mode,
        VisionError::Failed,
        |container, handle, spawned| {
            let result = container
                .segment(
                    image_bytes,
                    &instructions,
                    execution_mode.as_str(),
                    points,
                    boxes,
                )
                .map(|masks| {
                    masks
                        .into_iter()
                        .map(|mask| VisionMask {
                            label: mask.label,
                            confidence: mask.confidence,
                            x: mask.x,
                            y: mask.y,
                            width: mask.width,
                            height: mask.height,
                            mask_base64: mask.mask_base64,
                            mask_width: mask.mask_width,
                            mask_height: mask.mask_height,
                        })
                        .collect()
                })
                .map_err(|e| VisionError::Failed(e.to_string()));
            resolved
                .cancellation
                .ensure_not_cancelled_or_terminate_spawned(handle, spawned)
                .map_err(VisionError::Failed)?;
            result
        },
    )
    .await
}

async fn vision_depth(
    state: &SharedState,
    session_id: String,
    request_number: Option<i64>,
    image_path: String,
    instructions: String,
    options: VisionOptions,
) -> Result<VisionDepthMap, VisionError> {
    let execution_mode =
        parse_execution_mode(&options.execution_mode).map_err(VisionError::InvalidInput)?;
    let resolved = resolve_session_runtime(state, &session_id, request_number, |use_case| {
        ensure_exact_use_case(use_case, "vision.depth", "StreamDepth")
    })
    .await
    .map_err(VisionError::from)?;
    let mut media_budget = MediaBudget::default();
    let image_bytes =
        read_media_path(&image_path, &mut media_budget).map_err(VisionError::InvalidInput)?;
    with_locked_container(
        "StreamDepth",
        state,
        &session_id,
        resolved.clone(),
        execution_mode,
        VisionError::Failed,
        |container, handle, spawned| {
            let result = container
                .depth(image_bytes, &instructions, execution_mode.as_str())
                .map(|depth| VisionDepthMap {
                    width: depth.width,
                    height: depth.height,
                    values: depth.values,
                    unit: depth.unit,
                    minimum: depth.minimum,
                    maximum: depth.maximum,
                })
                .map_err(|e| VisionError::Failed(e.to_string()));
            resolved
                .cancellation
                .ensure_not_cancelled_or_terminate_spawned(handle, spawned)
                .map_err(VisionError::Failed)?;
            result
        },
    )
    .await
}

async fn embedding_vector(
    state: &SharedState,
    session_id: String,
    request_number: Option<i64>,
    text: String,
    options: EmbedOptions,
) -> Result<EmbeddingResult, GenerationError> {
    let execution_mode =
        parse_execution_mode(&options.execution_mode).map_err(GenerationError::InvalidInput)?;
    let resolved = resolve_session_runtime(state, &session_id, request_number, |use_case| {
        ensure_exact_use_case(use_case, "language.embed", "StreamEmbed")
    })
    .await
    .map_err(GenerationError::from)?;
    let (embedding, pipeline_id): (Vec<f64>, String) = with_locked_container(
        "StreamEmbed",
        state,
        &session_id,
        resolved.clone(),
        execution_mode,
        GenerationError::Failed,
        |container, handle, spawned| {
            let pipeline_id = embedding_pipeline_id(&resolved, container);
            let result = container
                .embed(&text, execution_mode.as_str())
                .map(|embedding| (embedding.into_iter().map(f64::from).collect(), pipeline_id))
                .map_err(|e| GenerationError::Failed(e.to_string()));
            resolved
                .cancellation
                .ensure_not_cancelled_or_terminate_spawned(handle, spawned)
                .map_err(GenerationError::Failed)?;
            result
        },
    )
    .await?;
    Ok(EmbeddingResult {
        embedding,
        pipeline_id,
    })
}

fn normalize_stream_input(
    input_json: &str,
    media_paths: &[String],
    budget: &mut MediaBudget<'_>,
) -> Result<Vec<InputMessage>, String> {
    let mut samples = 0;
    parse_generation_input(input_json, &mut |fd_index, format| {
        let path = media_paths
            .get(fd_index)
            .ok_or_else(|| format!("media fd_index {fd_index} is out of range"))?;
        let data = read_media_path(path, budget).map_err(|error| {
            tracing::debug!(fd_index, %error, "could not read prompt media");
            format!("media fd_index {fd_index}: could not read media within the input limit")
        })?;
        match format {
            PromptMedia::Wav => {
                samples += audio::wav_samples(&data)?;
                if samples > audio::MAX_SAMPLES {
                    return Err("audio parts exceed 30 seconds combined".into());
                }
            }
            PromptMedia::Image(signature) if !data.starts_with(signature) => {
                return Err(format!(
                    "media fd_index {fd_index} does not match its declared image format"
                ));
            }
            PromptMedia::Image(_) => (),
        }
        Ok(STANDARD.encode(data))
    })
}

fn check_image_references(input_json: &str, media_count: i64) -> Result<(), String> {
    if !media_references(input_json, media_count)?.image {
        return Err("expected input_image".into());
    }
    Ok(())
}

#[derive(Default)]
struct MediaKinds {
    image: bool,
    audio: bool,
}

enum PromptMedia {
    Wav,
    Image(&'static [u8]),
}

fn media_references(input_json: &str, media_count: i64) -> Result<MediaKinds, String> {
    let mut references = std::collections::HashSet::new();
    let mut kinds = MediaKinds::default();
    let mut clips = 0;
    parse_generation_input(input_json, &mut |index, format| {
        if matches!(format, PromptMedia::Wav) {
            clips += 1;
            if clips > audio::MAX_PARTS {
                return Err("at most eight audio parts are allowed".into());
            }
            kinds.audio = true;
        } else {
            kinds.image = true;
        }
        if media_count <= 0 || index as u64 >= media_count as u64 {
            return Err(format!("media fd_index {index} is out of range"));
        }
        references.insert(index);
        Ok(String::new())
    })?;
    if references.is_empty() || references.len() as i64 != media_count {
        return Err("each media descriptor must be referenced by a content part".into());
    }
    Ok(kinds)
}

fn parse_generation_input(
    input_json: &str,
    media_data: &mut impl FnMut(usize, PromptMedia) -> Result<String, String>,
) -> Result<Vec<InputMessage>, String> {
    let value: Value =
        serde_json::from_str(input_json).map_err(|e| format!("invalid input_json: {e}"))?;
    let items = value
        .as_array()
        .ok_or_else(|| "input_json must be a JSON array".to_string())?;
    if items.is_empty() {
        return Err("input_json must not be empty".to_string());
    }

    let first = items[0]
        .as_object()
        .ok_or_else(|| "top-level entries must be objects".to_string())?;
    let is_message_array = first.contains_key("role") || first.contains_key("content");

    if is_message_array {
        items
            .iter()
            .enumerate()
            .map(|(index, item)| normalize_message(item, index, media_data))
            .collect()
    } else {
        Ok(vec![InputMessage {
            role: "user".to_string(),
            content: items
                .iter()
                .enumerate()
                .map(|(index, item)| normalize_part(item, index, media_data))
                .collect::<Result<Vec<_>, _>>()?,
        }])
    }
}

fn normalize_guided_input(
    prompt: &str,
    media_paths: &[String],
    budget: &mut MediaBudget<'_>,
) -> Result<Option<Vec<InputMessage>>, String> {
    if !prompt.trim_start().starts_with('[') {
        if media_paths.is_empty() {
            return Ok(None);
        }
        return Err(
            "guided media requires prompt to be content-part or role-message JSON".to_string(),
        );
    }

    match normalize_stream_input(prompt, media_paths, budget) {
        Ok(input) => Ok(Some(input)),
        Err(error) if media_paths.is_empty() => {
            let is_media =
                |part: &Value| matches!(part["type"].as_str(), Some("input_image" | "input_audio"));
            let references_media = serde_json::from_str::<Vec<Value>>(prompt).is_ok_and(|items| {
                items.iter().any(|item| {
                    is_media(item)
                        || item["content"]
                            .as_array()
                            .is_some_and(|parts| parts.iter().any(is_media))
                })
            });
            if references_media {
                Err(error)
            } else {
                Ok(None)
            }
        }
        Err(error) => Err(error),
    }
}

fn normalize_message(
    value: &Value,
    index: usize,
    media_data: &mut impl FnMut(usize, PromptMedia) -> Result<String, String>,
) -> Result<InputMessage, String> {
    let object = value
        .as_object()
        .ok_or_else(|| format!("message {index} must be an object"))?;
    let role = object
        .get("role")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("message {index} is missing role"))?;
    if !matches!(role, "system" | "user" | "assistant" | "tool") {
        return Err(format!("message {index} has unsupported role {role}"));
    }
    let content = object
        .get("content")
        .and_then(Value::as_array)
        .ok_or_else(|| format!("message {index} content must be an array"))?;
    if content.is_empty() {
        return Err(format!("message {index} content must not be empty"));
    }

    Ok(InputMessage {
        role: role.to_string(),
        content: content
            .iter()
            .enumerate()
            .map(|(part_index, part)| normalize_part(part, part_index, media_data))
            .collect::<Result<Vec<_>, _>>()?,
    })
}

fn normalize_part(
    value: &Value,
    index: usize,
    media_data: &mut impl FnMut(usize, PromptMedia) -> Result<String, String>,
) -> Result<InputPart, String> {
    let object = value
        .as_object()
        .ok_or_else(|| format!("content part {index} must be an object"))?;
    if object.contains_key("role") || object.contains_key("content") {
        return Err("top-level input must not mix messages and content parts".to_string());
    }
    let part_type = object
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("content part {index} is missing type"))?;

    match part_type {
        "input_text" => Ok(InputPart::InputText {
            text: non_empty_string(object, "text", index)?,
        }),
        "output_text" => Ok(InputPart::OutputText {
            text: non_empty_string(object, "text", index)?,
        }),
        "input_image" | "input_audio" => {
            let fd_index = object
                .get("fd_index")
                .and_then(Value::as_u64)
                .and_then(|n| usize::try_from(n).ok())
                .ok_or_else(|| format!("content part {index} is missing a valid fd_index"))?;
            let mime_type = non_empty_string(object, "mime_type", index)?;
            if part_type == "input_audio" {
                if !mime_type.eq_ignore_ascii_case("audio/wav") {
                    return Err(format!("content part {index} requires audio/wav"));
                }
                return Ok(InputPart::InputAudio {
                    audio: media_data(fd_index, PromptMedia::Wav)?,
                    mime_type,
                });
            }
            let signature: &[u8] = if mime_type.eq_ignore_ascii_case("image/png") {
                b"\x89PNG\r\n\x1a\n"
            } else if mime_type.eq_ignore_ascii_case("image/jpeg") {
                b"\xff\xd8\xff"
            } else {
                return Err(format!(
                    "content part {index} has unsupported MIME type {mime_type}"
                ));
            };
            Ok(InputPart::InputImage {
                image: media_data(fd_index, PromptMedia::Image(signature))?,
                mime_type,
            })
        }
        other => Err(format!("content part {index} has unsupported type {other}")),
    }
}

fn non_empty_string(
    object: &Map<String, Value>,
    key: &str,
    index: usize,
) -> Result<String, String> {
    let value = object
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("content part {index} is missing {key}"))?;
    if value.is_empty() {
        return Err(format!("content part {index} {key} must not be empty"));
    }
    Ok(value.to_string())
}

fn render_text_prompt(input: &[InputMessage]) -> String {
    if input.len() == 1 && input[0].role == "user" {
        return render_text_content(&input[0]);
    }

    let mut out = String::new();
    for (index, message) in input.iter().enumerate() {
        if index > 0 {
            out.push('\n');
        }
        out.push_str(&message.role);
        out.push_str(": ");
        push_text_content(&mut out, message);
    }
    out
}

fn render_text_content(message: &InputMessage) -> String {
    let mut out = String::new();
    push_text_content(&mut out, message);
    out
}

fn push_text_content(out: &mut String, message: &InputMessage) {
    let mut wrote_text = false;
    for part in &message.content {
        let text = match part {
            InputPart::InputText { text } | InputPart::OutputText { text } => text,
            InputPart::InputImage { .. } | InputPart::InputAudio { .. } => continue,
        };
        if wrote_text {
            out.push('\n');
        }
        out.push_str(text);
        wrote_text = true;
    }
}

enum GenerationError {
    UnsupportedInput(String),
    SessionNotFound(String),
    ModelUnavailable(String),
    InvalidOptions(String),
    InvalidInput(String),
    Failed(String),
    Reply(varlink::Error),
}

enum SpeechError {
    ClipFailed(usize, String),
    SessionNotFound(String),
    ModelUnavailable(String),
    InvalidInput(String),
    Failed(String),
    Reply(varlink::Error),
}

impl SpeechError {
    fn reply(self, call: &mut dyn VarlinkCallError) -> varlink::Result<()> {
        match self {
            Self::ClipFailed(index, reason) => {
                tracing::debug!(index, %reason, "transcription failed");
                generation_failure_reply(&reason)
                    .reply(call, format!("clip {index}: transcription failed"))
            }
            Self::SessionNotFound(id) => call.reply_session_not_found(id),
            Self::ModelUnavailable(reason) => call.reply_model_unavailable(reason),
            Self::InvalidInput(reason) => call.reply_invalid_input(reason),
            Self::Failed(reason) => reply_generation_failure(call, reason),
            Self::Reply(error) => Err(error),
        }
    }
}

enum VisionError {
    SessionNotFound(String),
    ModelUnavailable(String),
    InvalidInput(String),
    Failed(String),
    Reply(varlink::Error),
}

impl From<ResolveSessionError> for GenerationError {
    fn from(error: ResolveSessionError) -> Self {
        match error {
            ResolveSessionError::Cancelled => {
                Self::Failed(request_execution::request_cancelled_reason())
            }
            ResolveSessionError::SessionNotFound(id) => Self::SessionNotFound(id),
            ResolveSessionError::ModelUnavailable(reason) => Self::ModelUnavailable(reason),
            ResolveSessionError::InvalidInput(reason) => Self::InvalidInput(reason),
        }
    }
}

impl From<ResolveSessionError> for SpeechError {
    fn from(error: ResolveSessionError) -> Self {
        match error {
            ResolveSessionError::Cancelled => {
                Self::Failed(request_execution::request_cancelled_reason())
            }
            ResolveSessionError::SessionNotFound(id) => Self::SessionNotFound(id),
            ResolveSessionError::ModelUnavailable(reason) => Self::ModelUnavailable(reason),
            ResolveSessionError::InvalidInput(reason) => Self::InvalidInput(reason),
        }
    }
}

impl From<ResolveSessionError> for VisionError {
    fn from(error: ResolveSessionError) -> Self {
        match error {
            ResolveSessionError::Cancelled => {
                Self::Failed(request_execution::request_cancelled_reason())
            }
            ResolveSessionError::SessionNotFound(id) => Self::SessionNotFound(id),
            ResolveSessionError::ModelUnavailable(reason) => Self::ModelUnavailable(reason),
            ResolveSessionError::InvalidInput(reason) => Self::InvalidInput(reason),
        }
    }
}

enum LockContainerError {
    Retry,
    Failed(String),
}

impl ObservabilityFailure for String {
    fn observability_summary(&self) -> observability::FailureSummary {
        observability::FailureSummary {
            code: observability::inference_failure_code(self),
            reason_len: self.len(),
        }
    }
}

impl ObservabilityFailure for GenerationError {
    fn observability_summary(&self) -> observability::FailureSummary {
        let code = match self {
            Self::UnsupportedInput(_) => "unsupported_input",
            Self::SessionNotFound(_) => "session_not_found",
            Self::ModelUnavailable(_) => "model_unavailable",
            Self::InvalidOptions(_) => "invalid_generation_options",
            Self::InvalidInput(_) => "invalid_input",
            Self::Failed(reason) => observability::inference_failure_code(reason),
            Self::Reply(_) => "reply_failed",
        };
        let reason_len = match self {
            Self::UnsupportedInput(reason)
            | Self::SessionNotFound(reason)
            | Self::ModelUnavailable(reason)
            | Self::InvalidOptions(reason)
            | Self::InvalidInput(reason)
            | Self::Failed(reason) => reason.len(),
            Self::Reply(_) => 0,
        };
        observability::FailureSummary { code, reason_len }
    }
}

impl ObservabilityFailure for SpeechError {
    fn observability_summary(&self) -> observability::FailureSummary {
        let code = match self {
            Self::SessionNotFound(_) => "session_not_found",
            Self::ModelUnavailable(_) => "model_unavailable",
            Self::InvalidInput(_) => "invalid_input",
            Self::ClipFailed(_, reason) | Self::Failed(reason) => {
                observability::inference_failure_code(reason)
            }
            Self::Reply(_) => "reply_failed",
        };
        let reason_len = match self {
            Self::ClipFailed(_, reason)
            | Self::SessionNotFound(reason)
            | Self::ModelUnavailable(reason)
            | Self::InvalidInput(reason)
            | Self::Failed(reason) => reason.len(),
            Self::Reply(_) => 0,
        };
        observability::FailureSummary { code, reason_len }
    }
}

impl ObservabilityFailure for VisionError {
    fn observability_summary(&self) -> observability::FailureSummary {
        let code = match self {
            Self::SessionNotFound(_) => "session_not_found",
            Self::ModelUnavailable(_) => "model_unavailable",
            Self::InvalidInput(_) => "invalid_input",
            Self::Failed(reason) => observability::inference_failure_code(reason),
            Self::Reply(_) => "reply_failed",
        };
        let reason_len = match self {
            Self::SessionNotFound(reason)
            | Self::ModelUnavailable(reason)
            | Self::InvalidInput(reason)
            | Self::Failed(reason) => reason.len(),
            Self::Reply(_) => 0,
        };
        observability::FailureSummary { code, reason_len }
    }
}

fn inference_request_fields<'a>(
    method: &'static str,
    session_id: &'a str,
    resolved: &'a ResolvedSessionRuntime,
) -> observability::InferenceRequestFields<'a> {
    observability::InferenceRequestFields {
        method,
        session_id,
        app_id: &resolved.app_id,
        use_case: &resolved.use_case,
        profile_id: &resolved.profile_id,
        runtime_id: &resolved.runtime_id,
        candidate_count: resolved.image_refs.len(),
    }
}

fn map_observed_failure<E, F>(
    method: &'static str,
    session_id: &str,
    resolved: &ResolvedSessionRuntime,
    started_at: std::time::Instant,
    container_source: &'static str,
    map_failed: &F,
    reason: String,
) -> E
where
    E: ObservabilityFailure,
    F: Fn(String) -> E,
{
    let error = map_failed(reason);
    observability::log_inference_request_failed(
        inference_request_fields(method, session_id, resolved),
        started_at,
        container_source,
        error.observability_summary(),
    );
    error
}

async fn resolve_session_runtime(
    state: &SharedState,
    session_id: &str,
    request_number: Option<i64>,
    validate_use_case: impl FnOnce(&str) -> Result<(), String>,
) -> Result<ResolvedSessionRuntime, ResolveSessionError> {
    resolve_request_runtime(
        state,
        session_id,
        Uuid::new_v4(),
        request_number,
        validate_use_case,
    )
    .await
}

async fn resolve_request_runtime(
    state: &SharedState,
    session_id: &str,
    request_id: Uuid,
    request_number: Option<i64>,
    validate_use_case: impl FnOnce(&str) -> Result<(), String>,
) -> Result<ResolvedSessionRuntime, ResolveSessionError> {
    let started_at = std::time::Instant::now();
    let mut guard = state.0.lock().await;
    let scoped_cancel = match request_number {
        Some(number) => {
            let session = guard
                .sessions
                .get_mut(session_id)
                .ok_or_else(|| ResolveSessionError::SessionNotFound(session_id.into()))?;
            Some(
                session
                    .numbered_requests
                    .admit(number)
                    .map_err(|error| match error {
                        AdmissionError::Cancelled => ResolveSessionError::Cancelled,
                        AdmissionError::Invalid(reason) => {
                            ResolveSessionError::InvalidInput(reason.into())
                        }
                    })?,
            )
        }
        None => None,
    };
    let resolved = match guard.sessions.get(session_id) {
        Some(session) => {
            validate_use_case(&session.use_case).map_err(ResolveSessionError::InvalidInput)?;
            let (
                profile_id,
                profile_epoch,
                model_id,
                installed_at,
                artifact_hashes,
                runtime_id,
                image_refs,
                artifact_path,
                attempts,
            ) = profile_runtime(&guard, &session.profile_id, &session.use_case)
                .map_err(ResolveSessionError::ModelUnavailable)?;
            ResolvedSessionRuntime {
                legacy_image_support: guard.profiles.get(&profile_id).is_some_and(|p| {
                    p.supports_use_case("vision.describe")
                        || p.supports_use_case("vision.ocr")
                        || p.artifact_hashes.iter().any(|a| a.role == "mmproj")
                }),
                prompt_grants: session.prompt_grants.clone(),
                request_id,
                cancellation: RequestCancellation::new(&session.cancellation, scoped_cancel),
                app_id: session.app_id.clone(),
                use_case: session.use_case.clone(),
                profile_id,
                profile_epoch,
                model_id,
                installed_at,
                artifact_hashes,
                runtime_id,
                image_refs,
                artifact_path,
                attempts,
                instructions: session.instructions.clone(),
            }
        }
        None => return Err(ResolveSessionError::SessionNotFound(session_id.to_string())),
    };
    let _ = guard.permissions.touch(
        &resolved.app_id,
        crate::permissions::capability(&resolved.use_case),
    );
    drop(guard);
    tracing::info!(event = "inference_resolved", session_id, request_id = %resolved.request_id, profile_id = %resolved.profile_id,
        resolve_ms = observability::elapsed_ms(started_at), "resolved inference session");
    Ok(resolved)
}

async fn model_container(
    state: &SharedState,
    session_id: &str,
    resolved: &ResolvedSessionRuntime,
    execution_mode: RequestExecutionMode,
) -> Result<(ContainerHandle, bool), String> {
    let deadline = std::time::Instant::now() + crate::container::STARTUP_TIMEOUT;
    tokio::time::timeout_at(
        tokio::time::Instant::from_std(deadline),
        model_container_before_deadline(state, session_id, resolved, execution_mode, deadline),
    )
    .await
    .map_err(|_| "container startup timed out".to_string())?
}

async fn model_container_before_deadline(
    state: &SharedState,
    session_id: &str,
    resolved: &ResolvedSessionRuntime,
    execution_mode: RequestExecutionMode,
    deadline: std::time::Instant,
) -> Result<(ContainerHandle, bool), String> {
    ensure_resolved_session_active(state, session_id, resolved).await?;
    let prepared = loop {
        resolved.cancellation.ensure_not_cancelled()?;
        ensure_background_start_still_allowed(state, resolved, execution_mode)?;
        ensure_profile_epoch_current(state, resolved)?;
        if std::time::Instant::now() >= deadline {
            return Err("container startup timed out".to_string());
        }
        let result = state.2.lock().await.prepare_startup(
            &resolved.profile_id,
            resolved.profile_epoch,
            &resolved.runtime_id,
            &resolved.image_refs,
            &resolved.artifact_path,
            &resolved.attempts,
        );
        match result {
            Ok(prepared) => break prepared,
            Err(error) if is_startup_finalizing_retry(&error.to_string()) => {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(error) => return Err(error.to_string()),
        }
    };
    let (container, plan) = match prepared {
        crate::container::PreparedStartup::Warm(handle) => (handle, None),
        crate::container::PreparedStartup::Cold(plan) => {
            // spawn_blocking outlives a dropped future; explicitly cancel its startup.
            let abandoned = StartupCancellation(Arc::new(AtomicBool::new(false)));
            let cancelled = abandoned.0.clone();
            let state = state.clone();
            let resolved = resolved.clone();
            tokio::task::spawn_blocking(move || {
                let handle = plan
                    .spawn(
                        |_| {},
                        || {
                            if cancelled.load(Ordering::SeqCst) {
                                return Err(
                                    "container startup cancelled; retry request".to_string()
                                );
                            }
                            resolved
                                .cancellation
                                .ensure_not_cancelled()
                                .and_then(|_| {
                                    ensure_background_start_still_allowed(
                                        &state,
                                        &resolved,
                                        execution_mode,
                                    )
                                })
                                .and_then(|_| ensure_profile_epoch_current(&state, &resolved))
                        },
                        deadline,
                    )
                    .map_err(|error| error.to_string())?;
                Ok::<_, String>((handle, Some(plan)))
            })
            .await
            .map_err(|error| error.to_string())??
        }
    };
    let spawned = plan.is_some();
    if let Err(e) = ensure_resolved_session_active(state, session_id, resolved).await {
        if !spawned && profile_is_missing(state, &resolved.profile_id).await {
            let mut containers = state.2.lock().await;
            containers.kill_handle(&resolved.profile_id, &container);
        }
        return Err(e);
    }
    if let Some(plan) = plan {
        let mut pool = state.2.lock().await;
        resolved.cancellation.ensure_not_cancelled()?;
        ensure_background_start_still_allowed(state, resolved, execution_mode)?;
        ensure_profile_epoch_current(state, resolved)?;
        if std::time::Instant::now() >= deadline {
            return Err("container startup timed out".to_string());
        }
        pool.publish_startup(&plan, &container)
            .map_err(|error| error.to_string())?;
    }
    Ok((container, spawned))
}

struct StartupCancellation(Arc<AtomicBool>);

impl Drop for StartupCancellation {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

fn lock_container_for_session<'a>(
    cancellation: &RequestCancellation,
    handle: &'a ContainerHandle,
    spawned: bool,
) -> Result<MutexGuard<'a, Container>, LockContainerError> {
    loop {
        cancellation
            .ensure_not_cancelled_or_terminate_spawned(handle, spawned)
            .map_err(LockContainerError::Failed)?;
        ensure_handle_ready_for_request(handle, spawned)?;
        match handle.try_lock() {
            Ok(container) => return Ok(container),
            Err(TryLockError::WouldBlock) => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(TryLockError::Poisoned(_)) => {
                return Err(LockContainerError::Failed(
                    "container mutex poisoned".to_string(),
                ));
            }
        }
    }
}

async fn with_locked_container<T, E: ObservabilityFailure>(
    method: &'static str,
    state: &SharedState,
    session_id: &str,
    mut resolved: ResolvedSessionRuntime,
    execution_mode: RequestExecutionMode,
    map_failed: impl Fn(String) -> E,
    op: impl FnOnce(&mut Container, &ContainerHandle, bool) -> Result<T, E>,
) -> Result<T, E> {
    let cancellation = resolved.cancellation.clone();
    let mut op = Some(op);
    let mut prepare_time = Duration::ZERO;
    let mut lock_time = Duration::ZERO;
    let started_at = observability::log_inference_request_started(inference_request_fields(
        method, session_id, &resolved,
    ));
    let mut interactive_execution = match execution_mode {
        RequestExecutionMode::Interactive => {
            state.begin_interactive_execution(&resolved.profile_id);
            Some(InteractiveExecution {
                state,
                profile_id: resolved.profile_id.clone(),
                active: false,
            })
        }
        RequestExecutionMode::Background => None,
    };
    loop {
        cancellation.ensure_not_cancelled().map_err(&map_failed)?;
        if let Some(execution) = interactive_execution.as_mut()
            && !execution.active
            && execution.profile_id != resolved.profile_id
        {
            state.cancel_pending_interactive_execution(&execution.profile_id);
            state.begin_interactive_execution(&resolved.profile_id);
            execution.profile_id = resolved.profile_id.clone();
        }
        if execution_mode == RequestExecutionMode::Background
            && !state.background_execution_can_start(&resolved.profile_id)
        {
            cancellation.ensure_not_cancelled().map_err(|reason| {
                map_observed_failure(
                    method,
                    session_id,
                    &resolved,
                    started_at,
                    "unavailable",
                    &map_failed,
                    reason,
                )
            })?;
            tokio::time::sleep(Duration::from_millis(25)).await;
            continue;
        }
        let preparing = std::time::Instant::now();
        let prepared = model_container(state, session_id, &resolved, execution_mode).await;
        prepare_time += preparing.elapsed();
        let (handle, spawned) = match prepared {
            Ok(container) => container,
            Err(reason) if is_startup_finalizing_retry(&reason) => {
                tokio::time::sleep(Duration::from_millis(10)).await;
                continue;
            }
            Err(reason) if is_wait_retry(&reason) => {
                resolved =
                    match refresh_resolved_session_runtime(state, session_id, &resolved).await {
                        Ok(resolved) => resolved,
                        Err(reason) => {
                            return Err(map_observed_failure(
                                method,
                                session_id,
                                &resolved,
                                started_at,
                                "unavailable",
                                &map_failed,
                                reason,
                            ));
                        }
                    };
                continue;
            }
            Err(reason) => {
                return Err(map_observed_failure(
                    method,
                    session_id,
                    &resolved,
                    started_at,
                    "unavailable",
                    &map_failed,
                    reason,
                ));
            }
        };
        {
            let locking = std::time::Instant::now();
            let locked = lock_container_for_session(&cancellation, &handle, spawned);
            lock_time += locking.elapsed();
            let mut container = match locked {
                Ok(container) => container,
                Err(LockContainerError::Retry) => continue,
                Err(LockContainerError::Failed(reason)) => {
                    return Err(map_observed_failure(
                        method,
                        session_id,
                        &resolved,
                        started_at,
                        observability::container_source(spawned),
                        &map_failed,
                        reason,
                    ));
                }
            };

            cancellation
                .ensure_not_cancelled_or_terminate_spawned(&handle, spawned)
                .map_err(|reason| {
                    map_observed_failure(
                        method,
                        session_id,
                        &resolved,
                        started_at,
                        observability::container_source(spawned),
                        &map_failed,
                        reason,
                    )
                })?;
            match ensure_handle_ready_for_request(&handle, spawned) {
                Ok(()) => {}
                Err(LockContainerError::Retry) => continue,
                Err(LockContainerError::Failed(reason)) => {
                    return Err(map_observed_failure(
                        method,
                        session_id,
                        &resolved,
                        started_at,
                        observability::container_source(spawned),
                        &map_failed,
                        reason,
                    ));
                }
            }
            if let Err(reason) = ensure_profile_epoch_current(state, &resolved) {
                if !is_wait_retry(&reason) {
                    return Err(map_observed_failure(
                        method,
                        session_id,
                        &resolved,
                        started_at,
                        observability::container_source(spawned),
                        &map_failed,
                        reason,
                    ));
                }
            } else if let Err(reason) = ensure_container_matches_resolved(&container, &resolved) {
                if !is_wait_retry(&reason) {
                    return Err(map_observed_failure(
                        method,
                        session_id,
                        &resolved,
                        started_at,
                        observability::container_source(spawned),
                        &map_failed,
                        reason,
                    ));
                }
            } else {
                let _active = ActiveContainerRequest::new(
                    state,
                    &resolved.profile_id,
                    session_id,
                    handle.clone(),
                );
                cancellation
                    .ensure_not_cancelled_or_terminate_spawned(&handle, spawned)
                    .map_err(|reason| {
                        map_observed_failure(
                            method,
                            session_id,
                            &resolved,
                            started_at,
                            observability::container_source(spawned),
                            &map_failed,
                            reason,
                        )
                    })?;
                if spawned {
                    handle.publish();
                }

                let _background_execution = if execution_mode == RequestExecutionMode::Background {
                    if let Some(preempted) =
                        state.begin_background_execution(&resolved.profile_id, handle.clone())
                    {
                        Some(BackgroundExecution {
                            state,
                            profile_id: resolved.profile_id.clone(),
                            handle: handle.clone(),
                            preempted,
                        })
                    } else {
                        drop(container);
                        continue;
                    }
                } else {
                    if let Some(execution) = interactive_execution.as_mut()
                        && !execution.active
                    {
                        state.activate_interactive_execution(&resolved.profile_id);
                        execution.active = true;
                    }
                    None
                };

                let op = op.take().expect("container operation called once");
                let cancel_watcher = cancellation.spawn_watcher(&handle);
                tracing::info!(event = "inference_dispatched", method, session_id, request_id = %resolved.request_id,
                    profile_id = %resolved.profile_id,
                    container_source = observability::container_source(spawned),
                    prepare_ms = prepare_time.as_millis() as u64,
                    lock_wait_ms = lock_time.as_millis() as u64,
                    before_execution_ms = observability::elapsed_ms(started_at),
                    "inference ready to execute");
                let mut result = op(&mut container, &handle, spawned);
                cancel_watcher.stop();
                if result.is_err()
                    && let Err(reason) = cancellation.ensure_not_cancelled()
                {
                    result = Err(map_failed(reason));
                }
                if result.is_err()
                    && _background_execution
                        .as_ref()
                        .is_some_and(BackgroundExecution::was_preempted)
                {
                    result = Err(map_failed(request_execution::background_preempted_reason()));
                }
                match &result {
                    Ok(_) => observability::log_inference_request_succeeded(
                        inference_request_fields(method, session_id, &resolved),
                        started_at,
                        observability::container_source(spawned),
                    ),
                    Err(error) => observability::log_inference_request_failed(
                        inference_request_fields(method, session_id, &resolved),
                        started_at,
                        observability::container_source(spawned),
                        error.observability_summary(),
                    ),
                }
                return result;
            }
        }

        terminate_stale_handle(state, &resolved.profile_id, &handle).await;
        resolved = match refresh_resolved_session_runtime(state, session_id, &resolved).await {
            Ok(resolved) => resolved,
            Err(reason) => {
                return Err(map_observed_failure(
                    method,
                    session_id,
                    &resolved,
                    started_at,
                    observability::container_source(spawned),
                    &map_failed,
                    reason,
                ));
            }
        };
        continue;
    }
}

fn is_startup_finalizing_retry(reason: &str) -> bool {
    reason.starts_with("container startup is being finalized for profile ")
        && reason.ends_with("; retry request")
}

fn is_wait_retry(reason: &str) -> bool {
    reason.ends_with("; retry request")
}

async fn terminate_stale_handle(state: &SharedState, profile_id: &str, handle: &ContainerHandle) {
    handle.terminate();
    {
        let mut containers = state.2.lock().await;
        containers.kill_handle(profile_id, handle);
    }
    handle.wait_terminated().await;
}

async fn refresh_resolved_session_runtime(
    state: &SharedState,
    session_id: &str,
    previous: &ResolvedSessionRuntime,
) -> Result<ResolvedSessionRuntime, String> {
    let mut refreshed =
        resolve_request_runtime(state, session_id, previous.request_id, None, |use_case| {
            if use_case == previous.use_case {
                Ok(())
            } else {
                Err("session use-case changed while request was waiting; retry request".to_string())
            }
        })
        .await
        .map_err(resolve_session_wait_error)?;
    refreshed.cancellation = previous.cancellation.clone();
    Ok(refreshed)
}

fn resolve_session_wait_error(error: ResolveSessionError) -> String {
    match error {
        ResolveSessionError::Cancelled | ResolveSessionError::SessionNotFound(_) => {
            request_execution::request_cancelled_reason()
        }
        ResolveSessionError::ModelUnavailable(reason)
        | ResolveSessionError::InvalidInput(reason) => reason,
    }
}

fn ensure_container_matches_resolved(
    container: &Container,
    resolved: &ResolvedSessionRuntime,
) -> Result<(), String> {
    if container.matches_any_runtime(
        &resolved.runtime_id,
        resolved.profile_epoch,
        &resolved.artifact_path,
        &resolved.attempts,
    ) {
        Ok(())
    } else {
        Err("container runtime changed while request was waiting; retry request".to_string())
    }
}

fn ensure_profile_epoch_current(
    state: &SharedState,
    resolved: &ResolvedSessionRuntime,
) -> Result<(), String> {
    if state.current_profile_epoch(&resolved.profile_id) == resolved.profile_epoch {
        Ok(())
    } else {
        Err("container profile changed while request was waiting; retry request".to_string())
    }
}

fn ensure_background_start_still_allowed(
    state: &SharedState,
    resolved: &ResolvedSessionRuntime,
    execution_mode: RequestExecutionMode,
) -> Result<(), String> {
    if execution_mode == RequestExecutionMode::Background
        && !state.background_execution_can_start(&resolved.profile_id)
    {
        return Err(request_execution::background_preempted_reason());
    }
    Ok(())
}

fn ensure_handle_ready_for_request(
    handle: &ContainerHandle,
    spawned: bool,
) -> Result<(), LockContainerError> {
    if !handle.is_terminating() {
        return Ok(());
    }
    if spawned {
        Err(LockContainerError::Failed(
            "container was terminated before request started".to_string(),
        ))
    } else {
        Err(LockContainerError::Retry)
    }
}

async fn ensure_resolved_session_active(
    state: &SharedState,
    session_id: &str,
    resolved: &ResolvedSessionRuntime,
) -> Result<(), String> {
    resolved.cancellation.ensure_not_cancelled()?;
    let guard = state.0.lock().await;
    match guard.sessions.get(session_id) {
        Some(session) if session.profile_id == resolved.profile_id => {
            let current_epoch = guard
                .profile_epochs
                .get(&resolved.profile_id)
                .copied()
                .unwrap_or_default();
            if current_epoch == resolved.profile_epoch {
                Ok(())
            } else {
                Err(
                    "container profile changed while request was waiting; retry request"
                        .to_string(),
                )
            }
        }
        _ => Err(request_execution::request_cancelled_reason()),
    }
}

async fn profile_is_missing(state: &SharedState, profile_id: &str) -> bool {
    let guard = state.0.lock().await;
    guard.profiles.get(profile_id).is_none()
}

trait TextStreamCall {
    const USE_CASE: &'static str;
    fn wants_more(&self) -> bool;
    fn set_continues(&mut self, continues: bool);
    fn reply_token(&mut self, token: String) -> varlink::Result<()>;
}

impl TextStreamCall for dyn Call_StreamDescribe + '_ {
    const USE_CASE: &'static str = "vision.describe";
    fn wants_more(&self) -> bool {
        let call: &dyn Call_StreamDescribe = self;
        call.wants_more()
    }

    fn set_continues(&mut self, continues: bool) {
        let call: &mut dyn Call_StreamDescribe = self;
        call.set_continues(continues);
    }

    fn reply_token(&mut self, token: String) -> varlink::Result<()> {
        self.reply(token)
    }
}

impl TextStreamCall for dyn Call_StreamOcr + '_ {
    const USE_CASE: &'static str = "vision.ocr";
    fn wants_more(&self) -> bool {
        let call: &dyn Call_StreamOcr = self;
        call.wants_more()
    }

    fn set_continues(&mut self, continues: bool) {
        let call: &mut dyn Call_StreamOcr = self;
        call.set_continues(continues);
    }

    fn reply_token(&mut self, token: String) -> varlink::Result<()> {
        self.reply(token)
    }
}

fn reply_generation_failure(
    call: &mut dyn VarlinkCallError,
    reason: String,
) -> varlink::Result<()> {
    generation_failure_reply(&reason).reply(call, reason)
}

impl FailureReply {
    fn reply(self, call: &mut dyn VarlinkCallError, reason: String) -> varlink::Result<()> {
        match self {
            FailureReply::ContextWindowExceeded => call.reply_context_window_exceeded(reason),
            FailureReply::UnsupportedLanguage => call.reply_unsupported_language(reason),
            FailureReply::SafetyRefusal => call.reply_safety_refusal(reason),
            FailureReply::RequestCancelled => call.reply_request_cancelled(reason),
            FailureReply::InvalidInput => call.reply_invalid_input(reason),
            FailureReply::GenerationFailed => call.reply_generation_failed(reason),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FailureReply {
    ContextWindowExceeded,
    UnsupportedLanguage,
    SafetyRefusal,
    RequestCancelled,
    InvalidInput,
    GenerationFailed,
}

fn generation_failure_reply(reason: &str) -> FailureReply {
    if request_execution::is_request_cancelled_failure(reason) {
        return FailureReply::RequestCancelled;
    }
    match observability::runtime_error_code(reason) {
        Some("context_window_exceeded") => FailureReply::ContextWindowExceeded,
        Some("unsupported_language") => FailureReply::UnsupportedLanguage,
        Some("safety_refusal") => FailureReply::SafetyRefusal,
        Some("invalid_input") => FailureReply::InvalidInput,
        _ => FailureReply::GenerationFailed,
    }
}

fn varlink_tool_definition(tool: ToolDefinition) -> crate::container::ToolDefinition {
    crate::container::ToolDefinition {
        name: tool.name,
        description: tool.description,
        schema_json: tool.schema_json,
    }
}

fn varlink_tool_result(result: ToolResult) -> crate::container::ToolResult {
    crate::container::ToolResult {
        id: result.id,
        content: result.content,
        content_json: result.content_json,
    }
}

fn varlink_tool_calls(calls: Vec<crate::container::ToolCall>) -> Vec<ToolCall> {
    calls
        .into_iter()
        .map(|call| ToolCall {
            id: call.id,
            name: call.name,
            arguments_json: call.arguments_json,
        })
        .collect()
}

fn apply_translation_hints(
    use_case: &str,
    instructions: String,
    source_language_hint: &str,
    target_language_hint: &str,
) -> String {
    if use_case != "language.translate" {
        return instructions;
    }

    let source = source_language_hint.trim();
    let target = target_language_hint.trim();
    match (source.is_empty(), target.is_empty()) {
        (true, true) => instructions,
        (false, true) => format!("{instructions}\nSource language hint: {source}."),
        (true, false) => format!("{instructions}\nTarget language hint: {target}."),
        (false, false) => format!(
            "{instructions}\nSource language hint: {source}. Target language hint: {target}."
        ),
    }
}

fn profile_runtime(
    guard: &crate::state::Inner,
    profile_id: &str,
    use_case: &str,
) -> Result<ProfileRuntime, String> {
    let profile = guard
        .profiles
        .get(profile_id)
        .ok_or_else(|| format!("assigned profile {profile_id} is not installed"))?;
    let candidates = guard
        .runtimes
        .local_candidates_for_profile(profile, guard.variant);
    if candidates.is_empty() {
        return Err(format!(
            "runtime {} does not support {}",
            profile.runtime_id,
            guard.variant.as_tag()
        ));
    }
    if !profile.artifact_path.exists() {
        return Err(format!(
            "artifact path {} is missing",
            profile.artifact_path.display()
        ));
    }
    validate_runtime_profile_compatibility(use_case, profile)?;
    let attempts = profile_spawn_attempts(profile, use_case, &candidates);
    Ok((
        profile.profile_id.clone(),
        guard
            .profile_epochs
            .get(profile_id)
            .copied()
            .unwrap_or_default(),
        profile.model_id.clone(),
        profile.installed_at.clone(),
        profile.artifact_hashes.clone(),
        profile.runtime_id.clone(),
        candidates,
        profile.artifact_path.clone(),
        attempts,
    ))
}

fn validate_runtime_profile_compatibility(
    use_case: &str,
    profile: &crate::profiles::Profile,
) -> Result<(), String> {
    if use_case == "speech.translate" && !profile.supports_use_case(use_case) {
        return Err(format!(
            "profile {} cannot translate speech into English; assign a translation-capable model",
            profile.profile_id
        ));
    }
    if !super::models::runtime_can_handle_use_case(&profile.runtime_id, use_case) {
        return Err(format!(
            "runtime {} cannot serve {use_case}",
            profile.runtime_id
        ));
    }
    if profile.runtime_id != "vision-foundation" {
        return Ok(());
    }

    if matches!(
        use_case,
        "vision.detect" | "vision.segment" | "vision.depth"
    ) && (profile.artifact_hashes.len() != 1
        || profile.artifact_hashes[0].role != "model"
        || profile.artifact_hashes[0].filename != "model.pt")
    {
        return Err(format!(
            "profile {} is incompatible with vision-foundation {use_case}: exactly one model artifact named model.pt is required",
            profile.profile_id
        ));
    }

    Ok(())
}

fn embedding_pipeline_id(resolved: &ResolvedSessionRuntime, container: &Container) -> String {
    let mut hasher = Sha256::new();
    update_hash_field(&mut hasher, "profile_id", &resolved.profile_id);
    update_hash_field(&mut hasher, "model_id", &resolved.model_id);
    update_hash_field(&mut hasher, "runtime_id", &resolved.runtime_id);
    update_hash_field(
        &mut hasher,
        "artifact_path",
        &resolved.artifact_path.display().to_string(),
    );
    update_hash_field(&mut hasher, "installed_at", &resolved.installed_at);

    let mut artifact_hashes = resolved.artifact_hashes.clone();
    artifact_hashes
        .sort_by(|a, b| (&a.role, &a.filename, &a.sha256).cmp(&(&b.role, &b.filename, &b.sha256)));
    for artifact in artifact_hashes {
        update_hash_field(&mut hasher, "artifact_role", &artifact.role);
        update_hash_field(&mut hasher, "artifact_filename", &artifact.filename);
        update_hash_field(&mut hasher, "artifact_sha256", &artifact.sha256);
    }

    update_hash_field(&mut hasher, "runtime_variant", container.variant.as_tag());
    update_hash_field(&mut hasher, "runtime_image", &container.image_ref);
    update_hash_field(
        &mut hasher,
        "runtime_image_identity",
        &container.image_identity,
    );
    if let Some(metadata) = &container.runtime_metadata {
        update_hash_field(&mut hasher, "runtime_metadata", &metadata.to_string());
    }

    let mut runtime_options = container.runtime_options().iter().collect::<Vec<_>>();
    runtime_options.sort_by_key(|(key, _)| *key);
    for (key, value) in runtime_options {
        update_hash_field(&mut hasher, key, value);
    }

    format!(
        "{}:{}",
        resolved.profile_id,
        hex_lower(hasher.finalize().as_slice())
    )
}

fn update_hash_field(hasher: &mut Sha256, name: &str, value: &str) {
    hasher.update(name.as_bytes());
    hasher.update([0]);
    hasher.update(value.as_bytes());
    hasher.update([0xff]);
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(HEX[(byte >> 4) as usize] as char);
        output.push(HEX[(byte & 0x0f) as usize] as char);
    }
    output
}

fn profile_spawn_attempts(
    profile: &crate::profiles::Profile,
    use_case: &str,
    candidates: &[RuntimeCandidate],
) -> Vec<crate::container::RuntimeSpawnAttempt> {
    let options = profile_runtime_options(profile, use_case);
    let mut attempts =
        crate::container::runtime_spawn_attempts(&profile.runtime_id, candidates, &options);
    if crate::container::runtime_supports_llama_runtime_options(&profile.runtime_id) {
        let profile = Arc::new(profile.clone());
        for attempt in &mut attempts {
            attempt.fit_profile = Some(profile.clone());
        }
    }
    attempts
}

fn profile_runtime_options(
    profile: &crate::profiles::Profile,
    use_case: &str,
) -> HashMap<String, String> {
    let mut runtime_options = profile.runtime_options.clone();
    if profile.runtime_id == crate::manifests::SYSTEMONE_RUNTIME_ID {
        runtime_options.insert("AILERON_SYSTEMONE".into(), "1".into());
    }
    if profile.runtime_id == crate::manifests::PHONON_RUNTIME_ID {
        // xn and Rayon both size their pools from this setting. Leave room
        // for the decoder and other threads under the container's PID limit.
        let max_threads = std::thread::available_parallelism()
            .map_or(1, usize::from)
            .min(8);
        let threads = runtime_options
            .get("RAYON_NUM_THREADS")
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(max_threads)
            .clamp(1, max_threads);
        runtime_options.insert("RAYON_NUM_THREADS".into(), threads.to_string());
        let voice_ids: Vec<_> = profile
            .artifact_hashes
            .iter()
            .filter_map(|artifact| {
                artifact
                    .filename
                    .strip_prefix("voice-")?
                    .strip_suffix(".safetensors")
            })
            .collect();
        runtime_options.insert(
            "AILERON_PHONON_VOICES".into(),
            serde_json::json!(voice_ids).to_string(),
        );
    }
    if !crate::container::runtime_supports_llama_runtime_options(&profile.runtime_id) {
        return runtime_options;
    }
    if is_language_generation_use_case(use_case)
        && !profile.use_cases.is_empty()
        && profile
            .use_cases
            .iter()
            .all(|use_case| is_language_generation_use_case(use_case))
    {
        runtime_options.insert("AILERON_TEXT_GENERATION_ONLY".into(), "1".into());
    } else {
        runtime_options.remove("AILERON_TEXT_GENERATION_ONLY");
    }
    runtime_options
}

fn runtime_missing_reason(candidates: &[RuntimeCandidate]) -> String {
    match candidates {
        [] => "no runtime image candidates resolved".to_string(),
        [candidate] => {
            format!(
                "runtime rootfs for {} ({}) is not present in the user or system OCI store",
                candidate.image_ref,
                candidate.variant.as_tag()
            )
        }
        _ => format!(
            "none of the runtime rootfs candidates are present in the user or system OCI store: {}",
            candidates
                .iter()
                .map(|candidate| format!(
                    "{} ({})",
                    candidate.image_ref,
                    candidate.variant.as_tag()
                ))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn validate_token_options(
    maximum_response_tokens: i64,
    temperature: f64,
    execution_mode: &str,
) -> Result<(u32, RequestExecutionMode), String> {
    if maximum_response_tokens <= 0 {
        return Err("maximum_response_tokens must be greater than zero".to_string());
    }
    if maximum_response_tokens > u32::MAX as i64 {
        return Err("maximum_response_tokens is too large".to_string());
    }
    if !temperature.is_finite() || temperature < 0.0 {
        return Err("temperature must be a finite non-negative number".to_string());
    }
    let execution_mode = parse_execution_mode(execution_mode)?;
    Ok((maximum_response_tokens as u32, execution_mode))
}

fn parse_execution_mode(value: &str) -> Result<RequestExecutionMode, String> {
    match value {
        "" | "interactive" => Ok(RequestExecutionMode::Interactive),
        "background" => Ok(RequestExecutionMode::Background),
        other => Err(format!(
            "execution_mode must be interactive or background, got {other}"
        )),
    }
}

fn is_language_generation_use_case(use_case: &str) -> bool {
    use_case != "language.classify"
        && is_supported_use_case(use_case)
        && crate::permissions::capability(use_case) == "language.generate"
}

fn classification_questions(text: &str, questions_json: &str) -> Result<Value, String> {
    if text.trim().is_empty() {
        return Err("classification text must not be empty".into());
    }
    let questions: Value =
        serde_json::from_str(questions_json).map_err(|e| format!("invalid questions_json: {e}"))?;
    let named = questions
        .as_object()
        .filter(|q| !q.is_empty())
        .ok_or("questions_json must be a non-empty object")?;
    for (name, question) in named {
        if name.trim().is_empty()
            || question["instructions"]
                .as_str()
                .is_none_or(|s| s.trim().is_empty())
        {
            return Err("each question requires a name and instructions".into());
        }
        let criteria = &question["criteria"];
        let valid = match question["type"].as_str() {
            Some("choice") => criteria.as_object().is_some_and(|options| {
                (2..=52).contains(&options.len())
                    && options.iter().all(|(label, description)| {
                        !label.trim().is_empty()
                            && (description.is_null() || description.is_string())
                    })
            }),
            Some("noul") => {
                criteria.is_null()
                    || criteria.as_object().is_some_and(|options| {
                        options.len() == 2
                            && ["true", "false"]
                                .iter()
                                .all(|label| options.get(*label).is_some_and(Value::is_string))
                    })
            }
            Some("score") => criteria.as_array().is_some_and(|levels| {
                (2..=10).contains(&levels.len()) && levels.iter().all(Value::is_string)
            }),
            _ => false,
        };
        if !valid {
            return Err(format!("invalid question type or criteria for {name}"));
        }
    }
    Ok(questions)
}

fn ensure_language_generation_use_case(use_case: &str) -> Result<(), String> {
    if is_language_generation_use_case(use_case) {
        Ok(())
    } else {
        Err(format!(
            "full text generation requires a language generation use-case, got {use_case}"
        ))
    }
}

fn ensure_exact_use_case(use_case: &str, expected: &str, method: &str) -> Result<(), String> {
    if use_case == expected {
        Ok(())
    } else {
        Err(format!(
            "{method} requires use-case {expected}, got {use_case}"
        ))
    }
}

fn ensure_speech_use_case(use_case: &str) -> Result<&'static str, String> {
    match use_case {
        "speech.transcribe" => Ok("transcribe"),
        "speech.translate" => Ok("translate"),
        other => Err(format!(
            "StreamTranscribe requires use-case speech.transcribe or speech.translate, got {other}"
        )),
    }
}

fn guided_fields_schema(fields: &[GuidedField]) -> Result<Value, String> {
    if fields.is_empty() {
        return Err("at least one guided field is required".to_string());
    }

    let mut properties = Map::new();
    let mut required = Vec::new();

    for field in fields {
        if field.name.trim().is_empty() {
            return Err("guided field name must not be empty".to_string());
        }
        if properties.contains_key(&field.name) {
            return Err(format!("duplicate guided field '{}'", field.name));
        }

        let mut schema = match field.kind.as_str() {
            "string" => json!({ "type": "string" }),
            "number" => json!({ "type": "number" }),
            "integer" => json!({ "type": "integer" }),
            "boolean" => json!({ "type": "boolean" }),
            "string_array" => json!({ "type": "array", "items": { "type": "string" } }),
            other => return Err(format!("unsupported guided field kind '{other}'")),
        };

        if !field.description.trim().is_empty()
            && let Some(obj) = schema.as_object_mut()
        {
            obj.insert(
                "description".to_string(),
                Value::String(field.description.clone()),
            );
        }
        if field.required {
            required.push(Value::String(field.name.clone()));
        }
        properties.insert(field.name.clone(), schema);
    }

    Ok(json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false
    }))
}

fn read_media_path(path: &str, budget: &mut MediaBudget<'_>) -> Result<Vec<u8>, String> {
    read_media_path_with_limit(path, budget, STREAM_RESPONSE_MEDIA_MAX_BYTES)
}

fn read_media_path_with_limit(
    path: &str,
    budget: &mut MediaBudget<'_>,
    limit: u64,
) -> Result<Vec<u8>, String> {
    if path.trim().is_empty() {
        return Err("media path must not be empty".to_string());
    }

    let file =
        std::fs::File::open(path).map_err(|e| format!("failed to read media path {path}: {e}"))?;
    let metadata = file
        .metadata()
        .map_err(|e| format!("failed to stat media path {path}: {e}"))?;
    if metadata.len() > limit {
        return Err(format!(
            "media path {path} exceeds maximum size of {limit} bytes"
        ));
    }
    read_media_file(file, metadata.len(), path, budget)
}

fn read_media_file(
    mut file: std::fs::File,
    size: u64,
    path: &str,
    budget: &mut MediaBudget<'_>,
) -> Result<Vec<u8>, String> {
    let size = size as usize;
    budget.reserve_media_payload(size)?;
    let mut data = vec![0; size];
    file.read_exact(&mut data)
        .map_err(|e| format!("failed to read media path {path}: {e}"))?;
    verify_media_eof(file, path)?;
    Ok(data)
}

fn verify_media_eof(mut file: std::fs::File, path: &str) -> Result<(), String> {
    match file.read_exact(&mut [0; 1]) {
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => Ok(()),
        Err(e) => Err(format!("failed to read media path {path}: {e}")),
        Ok(()) => Err(format!("media path {path} changed size while reading")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_tool_calls_do_not_expose_internal_reasoning() {
        let calls = varlink_tool_calls(vec![crate::container::ToolCall {
            id: "call".into(),
            name: "lookup".into(),
            arguments_json: "{}".into(),
            reasoning: Some("private continuation context".into()),
        }]);
        let value = serde_json::to_value(calls).unwrap();
        assert_eq!(value[0]["name"], "lookup");
        assert!(value[0].get("reasoning").is_none());
    }
    use hegel::TestCase;
    use hegel::generators as gs;

    fn token_options() -> (i64, f64, String) {
        (128, 0.7, "interactive".to_string())
    }

    #[test]
    fn validate_options_accepts_normal_generation_options() {
        assert_eq!(
            validate_token_options(128, 0.7, "interactive"),
            Ok((128, RequestExecutionMode::Interactive))
        );
    }

    #[test]
    fn validate_options_accepts_background_execution_mode() {
        assert_eq!(
            validate_token_options(128, 0.7, "background"),
            Ok((128, RequestExecutionMode::Background))
        );
    }

    #[test]
    fn generation_failure_reply_maps_request_cancelled() {
        assert_eq!(
            generation_failure_reply(&request_execution::request_cancelled_reason()),
            FailureReply::RequestCancelled
        );
        assert_eq!(
            generation_failure_reply(&request_execution::background_preempted_reason()),
            FailureReply::RequestCancelled
        );
    }

    #[test]
    fn stream_input_normalizes_text_shorthand() {
        let input = normalize_stream_input(
            r#"[{"type":"input_text","text":"hello"}]"#,
            &[],
            &mut MediaBudget::default(),
        )
        .unwrap();

        assert_eq!(input.len(), 1);
        assert_eq!(input[0].role, "user");
        assert_eq!(
            input[0].content,
            vec![InputPart::InputText {
                text: "hello".to_string()
            }]
        );
        assert_eq!(render_text_prompt(&input), "hello");
    }

    const PIXEL_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNgYGAAAAAEAAH2FzhVAAAAAElFTkSuQmCC";

    #[test]
    fn stream_input_embeds_media_fd_parts() {
        let dir = tempfile::tempdir().unwrap();
        let media_path = dir.path().join("image.png");
        std::fs::write(&media_path, STANDARD.decode(PIXEL_PNG).unwrap()).unwrap();
        let media_paths = vec![media_path.display().to_string()];

        let input = normalize_stream_input(
            r#"[{"role":"user","content":[{"type":"input_image","fd_index":0,"mime_type":"image/png"}]}]"#,
            &media_paths,
            &mut MediaBudget::default(),
        )
        .unwrap();

        assert_eq!(
            input[0].content,
            vec![InputPart::InputImage {
                image: PIXEL_PNG.to_string(),
                mime_type: "image/png".to_string()
            }]
        );
    }

    #[test]
    fn stream_input_rejects_mislabeled_images() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let paths = [file.path().display().to_string()];
        for bytes in [
            b"not an image".to_vec(),
            STANDARD.decode(PIXEL_PNG).unwrap(),
        ] {
            std::fs::write(file.path(), bytes).unwrap();
            let error = normalize_stream_input(
                r#"[{"type":"input_image","fd_index":0,"mime_type":"image/jpeg"}]"#,
                &paths,
                &mut MediaBudget::default(),
            )
            .unwrap_err();
            assert!(error.contains("does not match its declared image format"));
        }
    }

    #[test]
    fn repeated_audio_parts_count_towards_both_limits() {
        let audio = json!({"type":"input_audio","fd_index":0,"mime_type":"audio/wav"});
        let prompt = |n| Value::Array(vec![audio.clone(); n]).to_string();
        assert!(media_references(&prompt(8), 1).unwrap().audio);
        assert!(media_references(&prompt(9), 1).is_err());
        let mut wav =
            b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x80\x3e\0\0\0\x7d\0\0\x02\0\x10\0data"
                .to_vec();
        let data_len = 15 * 16_000 * 2u32;
        wav.extend(data_len.to_le_bytes());
        wav.resize(wav.len() + data_len as usize, 0);
        let riff_len = (wav.len() - 8) as u32;
        wav[4..8].copy_from_slice(&riff_len.to_le_bytes());
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), &wav).unwrap();
        let paths = [file.path().display().to_string()];
        assert!(normalize_stream_input(&prompt(2), &paths, &mut MediaBudget::default()).is_ok());
        assert!(normalize_stream_input(&prompt(3), &paths, &mut MediaBudget::default()).is_err());
        let part =
            json!({"type":"input_audio","mime_type":"audio/wav","audio":STANDARD.encode(&wav)});
        let turn = json!({"input":[{"role":"user","content":[part]}]});
        let mut context = turn.clone();
        context["rounds"] = json!([{"followup":turn}]);
        assert!(audio::validated_replay_media(&context).unwrap().audio);
        let used = AtomicUsize::new(IN_FLIGHT_MEDIA_MAX_BYTES);
        let mut budget = MediaBudget {
            used: &used,
            reserved: 0,
        };
        assert!(audio::reserve_replay_media(&context, &mut budget).is_err());
        used.store(0, Ordering::Relaxed);
        audio::reserve_replay_media(&turn, &mut budget).unwrap();
        let single_reservation = budget.reserved;
        assert!(single_reservation >= wav.len());
        budget.release(single_reservation);
        audio::reserve_replay_media(&context, &mut budget).unwrap();
        assert_eq!(budget.reserved, 2 * single_reservation);
        let mut extended = wav.clone();
        extended[16..20].copy_from_slice(&18_u32.to_le_bytes());
        extended.splice(36..36, [1, 0]);
        extended[4..8].copy_from_slice(&(riff_len + 2).to_le_bytes());
        assert!(audio::wav_samples(&extended).is_err());
        extended[36] = 0;
        assert!(audio::wav_samples(&extended).is_ok());
        context["rounds"]
            .as_array_mut()
            .unwrap()
            .push(json!({"followup":turn}));
        assert!(audio::validated_replay_media(&context).is_err());
        wav[22] = 2;
        assert!(audio::wav_samples(&wav).is_err());
        assert!(audio::wav_samples(&wav[..40]).is_err());
    }

    #[test]
    fn image_preflight_rejects_audio_and_unreferenced_descriptors() {
        let audio = r#"[{"role":"user","content":[{"type":"input_audio","mime_type":"audio/wav","fd_index":0}]}]"#;
        let image = r#"[{"role":"user","content":[{"type":"input_image","mime_type":"image/png","fd_index":0}]}]"#;
        assert!(check_image_references(audio, 1).is_err());
        assert!(check_image_references(&image.replace("image/png", "image/gif"), 1).is_err());
        assert!(check_image_references(&image.replace("image/png", "image/jpeg"), 1).is_ok());
        assert!(check_image_references(&image.replace("image/png", "Image/PnG"), 1).is_ok());
        assert!(check_image_references(&image.replace("image/png", "image/JPEG"), 1).is_ok());
        assert!(check_image_references(image, 2).is_err());
        assert!(check_image_references(image, 0).is_err());
        assert!(check_image_references(image, 1).is_ok());
    }

    #[test]
    fn stream_input_rejects_out_of_range_fd_index() {
        let error = normalize_stream_input(
            r#"[{"type":"input_image","fd_index":1,"mime_type":"image/png"}]"#,
            &[],
            &mut MediaBudget::default(),
        )
        .unwrap_err();

        assert!(error.contains("fd_index 1 is out of range"));
    }

    #[test]
    fn stream_input_rejects_oversized_media() {
        let file = tempfile::NamedTempFile::new().unwrap();
        file.as_file()
            .set_len(STREAM_RESPONSE_MEDIA_MAX_BYTES + 1)
            .unwrap();
        let media_paths = vec![file.path().display().to_string()];

        for input in [
            r#"[{"type":"input_image","fd_index":0,"mime_type":"image/png"}]"#,
            r#"[{"type":"input_audio","fd_index":0,"mime_type":"audio/wav"}]"#,
        ] {
            let error = normalize_stream_input(input, &media_paths, &mut MediaBudget::default())
                .unwrap_err();
            assert_eq!(
                error,
                "media fd_index 0: could not read media within the input limit"
            );
        }
    }

    #[test]
    fn guided_input_keeps_bracketed_text_plain_without_media() {
        let input =
            normalize_guided_input("[draft] summarize this", &[], &mut MediaBudget::default())
                .unwrap();

        assert!(input.is_none());
    }

    #[test]
    fn guided_media_requires_its_referenced_descriptor() {
        let part = json!({"type":"input_audio","mime_type":"audio/wav","fd_index":0});
        for input in [json!([part]), json!([{"role":"user","content":[part]}])] {
            let error =
                normalize_guided_input(&input.to_string(), &[], &mut MediaBudget::default())
                    .unwrap_err();
            assert!(error.contains("fd_index 0 is out of range"));
        }
    }

    #[test]
    fn guided_input_parses_valid_json_without_media() {
        let input = normalize_guided_input(
            r#"[{"role":"user","content":[{"type":"input_text","text":"hi"}]}]"#,
            &[],
            &mut MediaBudget::default(),
        )
        .unwrap()
        .unwrap();

        assert_eq!(input.len(), 1);
        assert_eq!(input[0].role, "user");
        assert_eq!(render_text_prompt(&input), "hi");
    }

    #[test]
    fn guided_input_requires_json_when_media_is_attached() {
        let media_paths = vec!["/tmp/image.png".to_string()];
        let error = normalize_guided_input(
            "describe this image",
            &media_paths,
            &mut MediaBudget::default(),
        )
        .unwrap_err();

        assert!(error.contains("guided media requires prompt"));
    }

    #[hegel::test]
    fn validate_options_accepts_generated_valid_options(tc: TestCase) {
        let maximum_response_tokens = tc.draw(gs::integers::<i64>().min_value(1).max_value(4096));
        let temperature_tenths = tc.draw(gs::integers::<i64>().min_value(0).max_value(20));
        assert_eq!(
            validate_token_options(
                maximum_response_tokens,
                temperature_tenths as f64 / 10.0,
                "interactive",
            ),
            Ok((
                maximum_response_tokens as u32,
                RequestExecutionMode::Interactive
            ))
        );
    }

    #[test]
    fn validate_options_rejects_zero_tokens() {
        let (_, temperature, execution_mode) = token_options();

        assert_eq!(
            validate_token_options(0, temperature, &execution_mode),
            Err("maximum_response_tokens must be greater than zero".to_string())
        );
    }

    #[test]
    fn validate_options_rejects_invalid_temperature() {
        let (maximum_response_tokens, _, execution_mode) = token_options();

        assert_eq!(
            validate_token_options(maximum_response_tokens, f64::NAN, &execution_mode),
            Err("temperature must be a finite non-negative number".to_string())
        );
    }

    #[test]
    fn validate_options_rejects_unknown_execution_mode() {
        let (maximum_response_tokens, temperature, _) = token_options();

        assert_eq!(
            validate_token_options(maximum_response_tokens, temperature, "urgent"),
            Err("execution_mode must be interactive or background, got urgent".to_string())
        );
    }

    #[test]
    fn supported_use_case_catalog_accepts_public_tokens() {
        assert!(is_supported_use_case("language.summarize"));
        assert!(is_supported_use_case("speech.translate"));
        assert!(is_supported_use_case("speech.synthesize"));
        assert!(is_supported_use_case("vision.detect"));
        assert!(is_supported_use_case("vision.segment"));
        assert!(is_supported_use_case("vision.depth"));
    }

    #[test]
    fn supported_use_case_catalog_rejects_unknown_same_prefix_tokens() {
        assert!(!is_supported_use_case("language.typo"));
        assert!(!is_supported_use_case("speech.listen"));
        assert!(!is_supported_use_case("vision.caption"));
    }

    #[test]
    fn language_generation_is_limited_to_language_use_cases() {
        assert!(ensure_language_generation_use_case("language.classify").is_err());
        assert!(ensure_language_generation_use_case("language.extract").is_ok());
        assert_eq!(
            ensure_language_generation_use_case("vision.describe"),
            Err(
                "full text generation requires a language generation use-case, got vision.describe"
                    .to_string()
            )
        );
    }

    #[test]
    fn classify_requires_named_decisions() {
        let questions = json!({
            "route": {"type":"choice","instructions":"Which team?", "criteria":{"billing":null,"support":"Technical help"}},
            "urgent": {"type":"noul","instructions":"Is this urgent?"},
            "priority": {"type":"score","instructions":"How urgent?", "criteria":["later","now"]}
        });
        assert_eq!(
            classification_questions("charged twice", &questions.to_string()).unwrap(),
            questions
        );
        for count in [52, 53] {
            let labels: serde_json::Map<_, _> =
                (0..count).map(|i| (i.to_string(), Value::Null)).collect();
            let question =
                json!({"route":{"type":"choice","instructions":"Pick a label","criteria":labels}});
            assert_eq!(
                classification_questions("text", &question.to_string()).is_ok(),
                count == 52
            );
        }
        for invalid in [
            json!({}),
            json!({"tag":{"type":"choice","instructions":"Pick a label"}}),
            json!({"priority":{"type":"score","instructions":"How urgent?", "criteria":["now"]}}),
        ] {
            assert!(classification_questions("charged twice", &invalid.to_string()).is_err());
        }
    }

    #[hegel::test]
    fn language_generation_accepts_generated_text_language_use_cases(tc: TestCase) {
        let use_case = tc.draw(gs::sampled_from(vec![
            "language.summarize".to_string(),
            "language.translate".to_string(),
            "language.rephrase".to_string(),
            "language.extract".to_string(),
            "language.analyze".to_string(),
        ]));

        assert!(ensure_language_generation_use_case(&use_case).is_ok());
    }

    #[test]
    fn language_generation_excludes_embed_use_case() {
        assert_eq!(
            ensure_language_generation_use_case("language.embed"),
            Err(
                "full text generation requires a language generation use-case, got language.embed"
                    .to_string()
            )
        );
    }

    #[test]
    fn speech_use_case_maps_to_whisper_task() {
        assert_eq!(
            ensure_speech_use_case("speech.transcribe"),
            Ok("transcribe")
        );
        assert_eq!(ensure_speech_use_case("speech.translate"), Ok("translate"));
        assert!(ensure_speech_use_case("language.extract").is_err());
    }

    #[test]
    fn synthesis_requires_exact_use_case() {
        assert!(
            ensure_exact_use_case("speech.synthesize", "speech.synthesize", "StreamSynthesize")
                .is_ok()
        );
        assert_eq!(
            ensure_exact_use_case("speech.transcribe", "speech.synthesize", "StreamSynthesize"),
            Err(
                "StreamSynthesize requires use-case speech.synthesize, got speech.transcribe"
                    .to_string()
            )
        );
    }

    #[test]
    fn synthesis_input_accepts_phrase_and_default_options() {
        let options = SynthesisOptions {
            voice_id: String::new(),
            language_hint: "en".to_string(),
            execution_mode: "interactive".to_string(),
        };

        assert!(validate_synthesis_input("Hello there.", &options).is_ok());
    }

    #[test]
    fn synthesis_input_rejects_empty_oversized_and_control_values() {
        let mut options = SynthesisOptions {
            voice_id: String::new(),
            language_hint: String::new(),
            execution_mode: "interactive".to_string(),
        };

        assert!(
            validate_synthesis_input(" \n", &options)
                .unwrap_err()
                .contains("not be empty")
        );
        assert!(
            validate_synthesis_input(&"a".repeat(MAX_SYNTHESIS_TEXT_BYTES + 1), &options)
                .unwrap_err()
                .contains("maximum size")
        );
        options.voice_id = "bad\nvoice".to_string();
        assert!(
            validate_synthesis_input("hello", &options)
                .unwrap_err()
                .contains("control characters")
        );
    }

    #[test]
    fn vision_ocr_allows_empty_output() {
        assert!(vision_text_allows_empty_output("vision.ocr"));
        assert!(!vision_text_allows_empty_output("vision.describe"));
    }

    #[test]
    fn phonon_worker_pools_stay_within_the_container_task_limit() {
        let mut profile = test_vision_profile("phonon", "phonon");
        profile.runtime_id = crate::manifests::PHONON_RUNTIME_ID.into();
        profile
            .runtime_options
            .insert("RAYON_NUM_THREADS".into(), "256".into());
        let options = profile_runtime_options(&profile, "speech.synthesize");
        let threads: usize = options["RAYON_NUM_THREADS"].parse().unwrap();
        assert!((1..=8).contains(&threads));
    }

    #[test]
    fn phonon_profile_advertises_only_installed_named_voices() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../manifests/models/phonon-31m-en-q8.json");
        let manifest = crate::manifests::read_model_manifest_path(&path).unwrap();
        let data: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let mut advertised: Vec<_> = data["voices"]
            .as_array()
            .unwrap()
            .iter()
            .map(|voice| voice["id"].as_str().unwrap())
            .collect();
        assert!(!advertised.is_empty());
        let profile = manifest.into_profile(PathBuf::from("/model"));
        let options = profile_runtime_options(&profile, "speech.synthesize");
        let mut installed =
            serde_json::from_str::<Vec<String>>(&options["AILERON_PHONON_VOICES"]).unwrap();
        installed.sort();
        advertised.sort_unstable();
        assert_eq!(installed, advertised);
    }

    #[test]
    fn profile_runtime_options_do_not_apply_llama_options_to_other_runtimes() {
        let profile = crate::profiles::Profile {
            gguf_quantization: None,
            profile_id: "test-profile".to_string(),
            model_id: "test-model".to_string(),
            llmfit_model_id: "tinyllama-1.1b-chat-v1.0.Q4_K_M.gguf".to_string(),
            runtime_id: "not-a-llama-runtime".to_string(),
            runtime_options: std::collections::HashMap::new(),
            artifact_path: PathBuf::from("/tmp/test-model.gguf"),
            runtime_images: Vec::new(),
            runtime_images_resolved: false,
            use_cases: vec!["language.generate".to_string()],
            specializations: Vec::new(),
            artifact_hashes: Vec::new(),
            installed_at: "2026-01-01T00:00:00Z".to_string(),
            source: "test".to_string(),
        };

        let runtime_options = profile_runtime_options(&profile, "vision.segment");

        assert!(!runtime_options.contains_key("N_CTX"));
        assert!(!runtime_options.contains_key("N_GPU_LAYERS"));
    }

    #[test]
    fn only_text_generation_profiles_opt_in_to_smaller_vulkan_batches() {
        let mut profile = test_vision_profile("bench", "model");
        profile.runtime_id = "llm-vision-whisper".into();
        profile.runtime_options = HashMap::from([
            ("N_CTX".into(), "4096".into()),
            ("N_GPU_LAYERS".into(), "-1".into()),
        ]);
        let marker = "AILERON_TEXT_GENERATION_ONLY";
        profile.use_cases = vec!["language.summarize".into(), "language.translate".into()];
        assert_eq!(
            profile_runtime_options(&profile, "language.summarize",)
                .get(marker)
                .map(String::as_str),
            Some("1")
        );
        assert!(!profile_runtime_options(&profile, "language.embed",).contains_key(marker));
        profile.runtime_options.insert(marker.into(), "1".into());
        for other in [
            "language.embed",
            "vision.describe",
            "speech.transcribe",
            "unknown",
        ] {
            profile.use_cases.push(other.into());
            assert!(!profile_runtime_options(&profile, "language.summarize",).contains_key(marker));
            profile.use_cases.pop();
        }
        profile.use_cases.clear();
        assert!(!profile_runtime_options(&profile, "language.summarize",).contains_key(marker));
    }

    #[test]
    #[ignore = "benchmark using the host's real hardware detection"]
    fn benchmark_profile_runtime_options() {
        let vision = test_vision_profile("sam2.1-hiera-tiny", "facebook/sam2.1-hiera-tiny");
        let mut language =
            test_vision_profile("benchmark", "deepseek-ai/DeepSeek-R1-0528-Qwen3-8B");
        language.llmfit_model_id = language.model_id.clone();
        language.runtime_id = "llm-vision-whisper".into();
        language.use_cases = vec!["language.summarize".into()];
        let mut configured = language.clone();
        configured
            .runtime_options
            .insert("N_CTX".into(), "2048".into());
        configured
            .runtime_options
            .insert("N_GPU_LAYERS".into(), "0".into());
        for (case, profile) in [
            ("vision", vision),
            ("language", language),
            ("configured", configured),
        ] {
            for request in 1..=6 {
                let start = std::time::Instant::now();
                let attempts = std::hint::black_box(profile_spawn_attempts(
                    &profile,
                    "language.summarize",
                    &[RuntimeCandidate {
                        variant: crate::hardware::Variant::Cpu,
                        image_ref: String::new(),
                    }],
                ));
                let attempts_ns = start.elapsed().as_nanos();
                let start = std::time::Instant::now();
                let fit_inputs = std::cell::OnceCell::new();
                for attempt in attempts {
                    std::hint::black_box(attempt.options_for_startup(&fit_inputs, "8g"));
                }
                println!(
                    "{case} request={request} attempts_ns={attempts_ns} cold_sizing_ns={}",
                    start.elapsed().as_nanos()
                );
            }
        }
    }

    #[test]
    fn vision_foundation_detect_requires_pytorch_yolo_artifact() {
        let mut profile = test_vision_profile("yolov9-c-onnx-q8", "Xenova/yolov9-c");
        profile.artifact_hashes = vec![ArtifactHash {
            role: "model".to_string(),
            filename: "model.onnx".to_string(),
            sha256: "hash".to_string(),
        }];
        profile.specializations = vec!["object-detection".to_string(), "ultralytics".to_string()];

        assert_eq!(
            validate_runtime_profile_compatibility("vision.detect", &profile),
            Err("profile yolov9-c-onnx-q8 is incompatible with vision-foundation vision.detect: exactly one model artifact named model.pt is required".to_string())
        );
    }

    #[test]
    fn vision_foundation_segment_rejects_legacy_sam2_profile() {
        let mut profile = test_vision_profile("sam2-hiera-tiny", "facebook/sam2-hiera-tiny");
        profile.specializations = vec!["sam2".to_string()];
        profile.artifact_hashes = vec![
            ArtifactHash {
                role: "model".to_string(),
                filename: "model.pt".to_string(),
                sha256: "hash".to_string(),
            },
            ArtifactHash {
                role: "config".to_string(),
                filename: "config.yaml".to_string(),
                sha256: "hash".to_string(),
            },
        ];

        assert_eq!(
            validate_runtime_profile_compatibility("vision.segment", &profile),
            Err("profile sam2-hiera-tiny is incompatible with vision-foundation vision.segment: exactly one model artifact named model.pt is required".to_string())
        );
    }

    #[test]
    fn vision_foundation_segment_accepts_curated_sam21_profile() {
        let mut profile = test_vision_profile("sam2.1-hiera-tiny", "facebook/sam2.1-hiera-tiny");
        profile.specializations = vec![
            "sam2.1".to_string(),
            "promptable-segmentation".to_string(),
            "ultralytics".to_string(),
        ];
        profile.artifact_hashes = vec![ArtifactHash {
            role: "model".to_string(),
            filename: "model.pt".to_string(),
            sha256: "hash".to_string(),
        }];

        assert!(validate_runtime_profile_compatibility("vision.segment", &profile).is_ok());
    }

    fn test_vision_profile(profile_id: &str, model_id: &str) -> crate::profiles::Profile {
        crate::profiles::Profile {
            gguf_quantization: None,
            profile_id: profile_id.to_string(),
            model_id: model_id.to_string(),
            llmfit_model_id: String::new(),
            runtime_id: "vision-foundation".to_string(),
            runtime_options: std::collections::HashMap::new(),
            artifact_path: PathBuf::from("/tmp/test-model"),
            runtime_images: Vec::new(),
            runtime_images_resolved: false,
            use_cases: Vec::new(),
            specializations: Vec::new(),
            artifact_hashes: Vec::new(),
            installed_at: "2026-01-01T00:00:00Z".to_string(),
            source: "test".to_string(),
        }
    }

    #[hegel::test]
    fn speech_use_case_maps_generated_supported_cases_to_tasks(tc: TestCase) {
        let (use_case, task) = tc.draw(gs::sampled_from(vec![
            ("speech.transcribe".to_string(), "transcribe"),
            ("speech.translate".to_string(), "translate"),
        ]));

        assert_eq!(ensure_speech_use_case(&use_case), Ok(task));
    }

    #[hegel::test]
    fn guided_fields_schema_accepts_generated_supported_kinds(tc: TestCase) {
        let kind = tc.draw(gs::sampled_from(vec![
            "string".to_string(),
            "number".to_string(),
            "integer".to_string(),
            "boolean".to_string(),
            "string_array".to_string(),
        ]));
        let required = tc.draw(gs::booleans());
        let field = GuidedField {
            name: "field".to_string(),
            kind: kind.clone(),
            description: "generated field".to_string(),
            required,
        };

        let schema = guided_fields_schema(&[field]).expect("supported kind should build schema");

        assert_eq!(schema["type"], "object");
        assert!(schema["properties"].get("field").is_some());
        assert_eq!(
            schema["required"].as_array().unwrap().len(),
            usize::from(required)
        );
    }

    #[test]
    fn guided_fields_schema_rejects_duplicate_names() {
        let fields = vec![
            GuidedField {
                name: "answer".to_string(),
                kind: "string".to_string(),
                description: String::new(),
                required: true,
            },
            GuidedField {
                name: "answer".to_string(),
                kind: "string".to_string(),
                description: String::new(),
                required: false,
            },
        ];

        assert_eq!(
            guided_fields_schema(&fields),
            Err("duplicate guided field 'answer'".to_string())
        );
    }

    #[test]
    fn read_media_path_reads_file_bytes() {
        let file = tempfile::NamedTempFile::new().expect("temp file should be created");
        std::fs::write(file.path(), b"media").expect("temp media should be written");

        assert_eq!(
            read_media_path(
                file.path().to_str().expect("path should be utf-8"),
                &mut MediaBudget::default()
            ),
            Ok(b"media".to_vec())
        );
    }

    #[test]
    fn read_media_path_rejects_empty_path() {
        assert_eq!(
            read_media_path("  ", &mut MediaBudget::default()),
            Err("media path must not be empty".to_string())
        );
    }

    #[test]
    fn read_media_path_rejects_huge_sparse_file_before_reserving() {
        let file = tempfile::NamedTempFile::new().unwrap();
        file.as_file().set_len(1_u64 << 40).unwrap();
        let used = AtomicUsize::new(0);
        let mut budget = MediaBudget {
            used: &used,
            reserved: 0,
        };
        let error = read_media_path(file.path().to_str().unwrap(), &mut budget).unwrap_err();
        assert!(error.contains("exceeds maximum size"));
        assert_eq!(used.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn read_media_path_rejects_growth_after_stat() {
        for original_size in [0, 3] {
            for grown_size in [4, STREAM_RESPONSE_MEDIA_MAX_BYTES + 1] {
                let file = tempfile::NamedTempFile::new().unwrap();
                file.as_file().set_len(original_size).unwrap();
                let reader = std::fs::File::open(file.path()).unwrap();
                let size = reader.metadata().unwrap().len();
                file.as_file().set_len(grown_size).unwrap();
                let used = AtomicUsize::new(0);
                let mut budget = MediaBudget {
                    used: &used,
                    reserved: 0,
                };
                let error =
                    read_media_file(reader, size, file.path().to_str().unwrap(), &mut budget)
                        .unwrap_err();
                assert!(error.contains("changed size while reading"));
                let size = size as usize;
                assert_eq!(budget.reserved, size + 3 * size.div_ceil(3) * 4);
                drop(budget);
                assert_eq!(used.load(Ordering::Relaxed), 0);
            }
        }
    }

    #[test]
    fn read_media_path_rejects_shrink_after_stat() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), b"media").unwrap();
        let reader = std::fs::File::open(file.path()).unwrap();
        let size = reader.metadata().unwrap().len();
        file.as_file().set_len(2).unwrap();
        let used = AtomicUsize::new(0);
        let mut budget = MediaBudget {
            used: &used,
            reserved: 0,
        };
        let error =
            read_media_file(reader, size, file.path().to_str().unwrap(), &mut budget).unwrap_err();
        assert!(error.contains("failed to read media path"));
        drop(budget);
        assert_eq!(used.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn read_media_path_accepts_size_boundaries() {
        for size in [0, STREAM_RESPONSE_MEDIA_MAX_BYTES] {
            let file = tempfile::NamedTempFile::new().unwrap();
            file.as_file().set_len(size).unwrap();
            let used = AtomicUsize::new(0);
            let mut budget = MediaBudget {
                used: &used,
                reserved: 0,
            };
            let data = read_media_path(file.path().to_str().unwrap(), &mut budget).unwrap();
            assert_eq!(data.len(), size as usize);
            assert_eq!(data.capacity(), size as usize);
            assert_eq!(
                budget.reserved,
                data.capacity() + 3 * data.len().div_ceil(3) * 4
            );
            drop(data);
            drop(budget);
            assert_eq!(used.load(Ordering::Relaxed), 0);
        }
    }

    #[test]
    fn media_budget_is_shared_and_released_on_drop() {
        let used = AtomicUsize::new(0);
        let mut first = MediaBudget {
            used: &used,
            reserved: 0,
        };
        let mut second = MediaBudget {
            used: &used,
            reserved: 0,
        };
        first.reserve(IN_FLIGHT_MEDIA_MAX_BYTES - 1).unwrap();
        second.reserve(1).unwrap();
        assert!(second.reserve(1).is_err());
        assert!(second.reserve(usize::MAX).is_err());
        assert_eq!(used.load(Ordering::Relaxed), IN_FLIGHT_MEDIA_MAX_BYTES);
        drop(first);
        second.reserve(IN_FLIGHT_MEDIA_MAX_BYTES - 1).unwrap();
        drop(second);
        assert_eq!(used.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn media_budget_retains_normalized_media_until_request_drop() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let png = STANDARD.decode(PIXEL_PNG).unwrap();
        std::fs::write(file.path(), &png).unwrap();
        let used = AtomicUsize::new(0);
        let mut budget = MediaBudget {
            used: &used,
            reserved: 0,
        };
        let paths = vec![file.path().display().to_string()];
        let input = normalize_stream_input(
            r#"[{"type":"input_image","fd_index":0,"mime_type":"image/png"},{"type":"input_image","fd_index":0,"mime_type":"image/png"}]"#,
            &paths,
            &mut budget,
        ).unwrap();
        assert!(used.load(Ordering::Relaxed) >= 2 * (png.len() + 3 * PIXEL_PNG.len()));
        drop(input);
        assert!(used.load(Ordering::Relaxed) > 0);
        drop(budget);
        assert_eq!(used.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn media_budget_releases_after_partial_normalization_error() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let png = STANDARD.decode(PIXEL_PNG).unwrap();
        std::fs::write(file.path(), &png).unwrap();
        let used = AtomicUsize::new(0);
        {
            let mut budget = MediaBudget {
                used: &used,
                reserved: 0,
            };
            let result = normalize_guided_input(
                r#"[{"type":"input_image","fd_index":0,"mime_type":"image/png"},{"type":"invalid"}]"#,
                &[file.path().display().to_string()],
                &mut budget,
            );
            assert!(result.is_err());
            assert!(used.load(Ordering::Relaxed) > 0);
        }
        assert_eq!(used.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn read_media_path_small_concurrent_reads_fit_remaining_budget() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), b"abc").unwrap();
        let used = AtomicUsize::new(0);
        let mut active = MediaBudget {
            used: &used,
            reserved: 0,
        };
        active.reserve(IN_FLIGHT_MEDIA_MAX_BYTES - 2 * 15).unwrap();
        std::thread::scope(|scope| {
            let requests = (0..2)
                .map(|_| {
                    scope.spawn(|| {
                        let mut budget = MediaBudget {
                            used: &used,
                            reserved: 0,
                        };
                        let data = read_media_path(file.path().to_str().unwrap(), &mut budget)
                            .expect("small media must fit the remaining budget");
                        (data, budget)
                    })
                })
                .collect::<Vec<_>>();
            let requests = requests
                .into_iter()
                .map(|request| request.join().unwrap())
                .collect::<Vec<_>>();
            for (data, budget) in &requests {
                assert_eq!(data, b"abc");
                assert_eq!(budget.reserved, 15);
            }
            assert_eq!(used.load(Ordering::Relaxed), IN_FLIGHT_MEDIA_MAX_BYTES);
            drop(requests);
        });
        assert_eq!(used.load(Ordering::Relaxed), IN_FLIGHT_MEDIA_MAX_BYTES - 30);
        drop(active);
        assert_eq!(used.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn read_media_path_rejects_exhausted_budget() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), b"media").unwrap();
        let used = AtomicUsize::new(0);
        let mut active = MediaBudget {
            used: &used,
            reserved: 0,
        };
        active.reserve(IN_FLIGHT_MEDIA_MAX_BYTES).unwrap();
        let mut queued = MediaBudget {
            used: &used,
            reserved: 0,
        };
        let error = read_media_path(file.path().to_str().unwrap(), &mut queued).unwrap_err();
        assert!(error.contains("in-flight media exceeds memory budget"));
        assert_eq!(queued.reserved, 0);
        active.release(5 + 3 * 8 - 1);
        let error = read_media_path(file.path().to_str().unwrap(), &mut queued).unwrap_err();
        assert!(error.contains("in-flight media exceeds memory budget"));
        assert_eq!(queued.reserved, 0);
        drop(active);
        assert_eq!(
            read_media_path(file.path().to_str().unwrap(), &mut queued).unwrap(),
            b"media"
        );
        drop(queued);
        assert_eq!(used.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn media_budget_releases_when_queued_request_is_dropped() {
        use std::future::Future;
        use std::task::{Context, Poll, Waker};

        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), b"media").unwrap();
        let used = AtomicUsize::new(0);
        let mut request = Box::pin(async {
            let mut budget = MediaBudget {
                used: &used,
                reserved: 0,
            };
            let data = read_media_path(file.path().to_str().unwrap(), &mut budget).unwrap();
            std::future::pending::<()>().await;
            drop(data);
        });
        assert_eq!(
            request
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop())),
            Poll::Pending
        );
        assert!(used.load(Ordering::Relaxed) >= 5 + 3 * 8);
        drop(request);
        assert_eq!(used.load(Ordering::Relaxed), 0);
    }
}
