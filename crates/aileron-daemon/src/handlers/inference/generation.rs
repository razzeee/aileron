use super::*;
use crate::container::{ContainerRequest, ResponseFormat};
use aileron_varlink::aileron_Inference::{
    Call_StreamRespondGuided, Call_StreamResponse, Call_StreamSubmitToolResultsGuided,
    GenerationEvent, GenerationOptions, ReasoningCapabilities, ReplyImage,
};

pub(super) trait EventCall {
    fn wants_events(&self) -> bool;
    fn emit(&mut self, event: GenerationEvent, more: bool) -> varlink::Result<()>;
    fn fail(&mut self, error: GenerationError) -> varlink::Result<()>;
}

macro_rules! event_call {
    ($call:ident) => {
        impl EventCall for dyn $call + '_ {
            fn wants_events(&self) -> bool {
                let call: &dyn $call = self;
                call.wants_more()
            }
            fn emit(&mut self, event: GenerationEvent, more: bool) -> varlink::Result<()> {
                let call: &mut dyn $call = self;
                call.set_continues(more);
                call.reply(event)
            }
            fn fail(&mut self, error: GenerationError) -> varlink::Result<()> {
                let call: &mut dyn $call = self;
                call.set_continues(false);
                reply_error(call, error)
            }
        }
    };
}
event_call!(Call_StreamResponse);
event_call!(Call_StreamRespondGuided);
event_call!(Call_StreamSubmitToolResultsGuided);

pub(super) fn reply_error(
    call: &mut dyn VarlinkCallError,
    error: GenerationError,
) -> varlink::Result<()> {
    match error {
        GenerationError::UnsupportedInput(reason) => call.reply_unsupported_input(reason),
        GenerationError::SessionNotFound(id) => call.reply_session_not_found(id),
        GenerationError::ModelUnavailable(reason) => call.reply_model_unavailable(reason),
        GenerationError::InvalidOptions(reason) => call.reply_invalid_generation_options(reason),
        GenerationError::InvalidInput(reason) => call.reply_invalid_input(reason),
        GenerationError::Failed(reason) => reply_generation_failure(call, reason),
        GenerationError::Reply(error) => Err(error),
    }
}

pub(super) struct Request {
    pub request_number: Option<i64>,
    pub session_id: String,
    pub input: String,
    pub media_paths: Vec<String>,
    pub fields: Option<Vec<GuidedField>>,
    pub tools: Vec<ToolDefinition>,
    pub results: Option<Vec<ToolResult>>,
    pub options: GenerationOptions,
}

fn event(kind: &str) -> GenerationEvent {
    GenerationEvent {
        kind: kind.into(),
        text: None,
        image: None,
        snapshot_json: None,
        tool_calls: None,
        finish_reason: None,
        usage: None,
    }
}

pub(super) async fn capabilities(
    state: &SharedState,
    session_id: &str,
    request_number: Option<i64>,
) -> Result<ReasoningCapabilities, GenerationError> {
    let resolved = resolve_session_runtime(
        state,
        session_id,
        request_number,
        ensure_language_generation_use_case,
    )
    .await
    .map_err(GenerationError::from)?;
    with_locked_container(
        "GetReasoningCapabilities",
        state,
        session_id,
        resolved,
        RequestExecutionMode::Interactive,
        GenerationError::Failed,
        |container, _, _| {
            let value = container
                .runtime_metadata
                .as_ref()
                .and_then(|v| v.get("reasoning"))
                .cloned()
                .unwrap_or_else(
                    || json!({"thinking_modes":[],"reasoning_efforts":[],"reasoning_output":false}),
                );
            serde_json::from_value(value).map_err(|e| GenerationError::Failed(e.to_string()))
        },
    )
    .await
}

pub(super) async fn serve<C: EventCall + ?Sized>(
    state: &SharedState,
    call: &mut C,
    request: Request,
) -> varlink::Result<()> {
    let wants_events = call.wants_events();
    if !wants_events && request.options.include_reasoning == Some(true) {
        return call.fail(GenerationError::InvalidOptions(
            "reasoning output requires a streaming Varlink call".into(),
        ));
    }
    let mut aggregate = event("completed");
    let delivery = if wants_events {
        Delivery::Stream
    } else {
        Delivery::Aggregate
    };
    let result = generate(state, request, delivery, |incoming| {
        let done = incoming.kind == "completed";
        if wants_events {
            let visible = has_output(&incoming);
            if done {
                aggregate = incoming;
            } else {
                call.emit(incoming, true)?;
            }
            return Ok(visible);
        }
        if incoming.kind == "answer" {
            aggregate
                .text
                .get_or_insert_with(String::new)
                .push_str(incoming.text.as_deref().unwrap_or_default());
        }
        if incoming.snapshot_json.is_some() {
            aggregate.snapshot_json = incoming.snapshot_json;
        }
        if incoming.tool_calls.is_some() {
            aggregate.tool_calls = incoming.tool_calls;
        }
        if done {
            aggregate.finish_reason = incoming.finish_reason;
            aggregate.usage = incoming.usage;
            return Ok(has_output(&aggregate));
        }
        Ok(false)
    })
    .await;
    match result {
        Ok(_) => call.emit(aggregate, false),
        Err(error) => call.fail(error),
    }
}

fn has_output(event: &GenerationEvent) -> bool {
    event.image.is_some()
        || event.text.as_ref().is_some_and(|text| !text.is_empty())
        || event.snapshot_json.is_some()
        || event
            .tool_calls
            .as_ref()
            .is_some_and(|calls| !calls.is_empty())
}

pub(super) async fn measure(
    state: &SharedState,
    request: Request,
) -> Result<aileron_varlink::aileron_Inference::RequestMeasurement, GenerationError> {
    generate(state, request, Delivery::Measure, |_| Ok(false))
        .await?
        .ok_or_else(|| GenerationError::Failed("runtime omitted measurement".into()))
}

fn require_media_grants(
    media: &MediaKinds,
    resolved: &ResolvedSessionRuntime,
) -> Result<(), GenerationError> {
    if media.image && !resolved.prompt_grants.contains(&PromptInput::Image) {
        return Err(GenerationError::InvalidInput(
            "image input requires an authorized image-to-text session capability".into(),
        ));
    }
    if media.audio && !resolved.prompt_grants.contains(&PromptInput::Audio) {
        return Err(GenerationError::InvalidInput(
            "audio input requires an authorized audio-prompt session capability".into(),
        ));
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Delivery {
    Measure,
    Stream,
    Aggregate,
}

async fn generate(
    state: &SharedState,
    request: Request,
    delivery: Delivery,
    mut emit: impl FnMut(GenerationEvent) -> varlink::Result<bool>,
) -> Result<Option<aileron_varlink::aileron_Inference::RequestMeasurement>, GenerationError> {
    let options = request.options;
    let (max_tokens, mode) = validate_token_options(
        options.maximum_response_tokens.unwrap_or(512),
        options.temperature.unwrap_or(0.0),
        options.execution_mode.as_deref().unwrap_or("interactive"),
    )
    .map_err(GenerationError::InvalidOptions)?;
    if options
        .thinking
        .as_deref()
        .is_some_and(|s| !matches!(s, "auto" | "on" | "off"))
        || (options.thinking.as_deref() == Some("off") && options.reasoning_effort.is_some())
    {
        return Err(GenerationError::InvalidOptions(
            "invalid or conflicting reasoning options".into(),
        ));
    }
    let resolved = resolve_session_runtime(
        state,
        &request.session_id,
        request.request_number,
        ensure_language_generation_use_case,
    )
    .await
    .map_err(GenerationError::from)?;
    let guided = request.fields.is_some();
    let media = if request.media_paths.is_empty() {
        super::MediaKinds::default()
    } else {
        super::media_references(&request.input, request.media_paths.len() as i64)
            .map_err(GenerationError::InvalidInput)?
    };
    require_media_grants(&media, &resolved)?;
    let mut media_budget = MediaBudget::default();
    let input = if guided {
        normalize_guided_input(&request.input, &request.media_paths, &mut media_budget)
    } else {
        normalize_stream_input(&request.input, &request.media_paths, &mut media_budget).map(Some)
    }
    .map_err(GenerationError::InvalidInput)?;
    let prompt = input
        .as_deref()
        .map(render_text_prompt)
        .unwrap_or(request.input);
    let schema = super::schema::response_schema(
        request.fields.as_deref(),
        options.response_schema.as_deref(),
    )
    .map_err(GenerationError::InvalidOptions)?;
    let conversation = {
        let mut guard = state.0.lock().await;
        let session = guard
            .sessions
            .get(&request.session_id)
            .ok_or_else(|| GenerationError::SessionNotFound(request.session_id.clone()))?;
        let conversation = session.tools.clone();
        if media.image {
            let _ = guard
                .permissions
                .touch(&resolved.app_id, PromptInput::Image.capability());
        }
        if media.audio {
            let _ = guard
                .permissions
                .touch(&resolved.app_id, PromptInput::Audio.capability());
        }
        conversation
    };
    with_locked_container(
        "Generate2",
        state,
        &request.session_id,
        resolved.clone(),
        mode,
        GenerationError::Failed,
        |container, _, _| {
            let caps = container
                .runtime_metadata
                .as_ref()
                .and_then(|value| value.get("reasoning"));
            let supports = |key: &str, choice: &str| {
                caps.and_then(|caps| caps[key].as_array())
                    .is_some_and(|values| values.iter().any(|value| value == choice))
            };
            if options
                .thinking
                .as_deref()
                .is_some_and(|mode| mode != "auto" && !supports("thinking_modes", mode))
                || options
                    .reasoning_effort
                    .as_deref()
                    .is_some_and(|effort| !supports("reasoning_efforts", effort))
                || (options.include_reasoning == Some(true)
                    && !caps.is_some_and(|caps| caps["reasoning_output"] == true))
            {
                return Err(GenerationError::InvalidOptions(
                    "requested reasoning controls are unsupported by this runtime/model".into(),
                ));
            }
            let mut runtime = ContainerRequest::new(
                resolved.request_id.to_string(),
                if delivery == Delivery::Measure {
                    "measure_request"
                } else if guided {
                    "generate_structured_stream"
                } else {
                    "generate"
                },
            );
            runtime.prompt_cache_session = Some(request.session_id.clone());
            runtime.system = Some(apply_translation_hints(
                &resolved.use_case,
                resolved.instructions.clone(),
                options.source_language_hint.as_deref().unwrap_or_default(),
                options.target_language_hint.as_deref().unwrap_or_default(),
            ));
            runtime.prompt = Some(prompt);
            runtime.input = input;
            runtime.max_tokens = Some(max_tokens);
            runtime.temperature = options.temperature;
            runtime.thinking = options.thinking.clone();
            runtime.reasoning_effort = options.reasoning_effort.clone();
            runtime.include_reasoning = options.include_reasoning;
            runtime.execution_mode = Some(mode.as_str().into());
            runtime.response_format = schema.clone().map(|schema| ResponseFormat {
                schema,
            });
            runtime.tools = Some(
                request
                    .tools
                    .into_iter()
                    .map(varlink_tool_definition)
                    .collect(),
            );
            let check_support = |parts: &MediaKinds| {
                let metadata = container.runtime_metadata.as_ref();
                if parts.audio && !metadata.is_some_and(|m| m["audio_prompts"] == true) {
                    return Err(GenerationError::UnsupportedInput("loaded runtime does not support audio prompts".into()));
                }
                if parts.image && !metadata.and_then(|m| m["image_prompts"].as_bool()).unwrap_or(resolved.legacy_image_support) {
                    return Err(GenerationError::UnsupportedInput("loaded runtime does not support image prompts".into()));
                }
                Ok(())
            };
            check_support(&media)?;
            let mut epoch = 0;
            if guided && delivery != Delivery::Measure {
                let prompt = runtime.prompt.as_deref().unwrap_or_default();
                let input = runtime.input.as_deref();
                let (turn_epoch, context) = if let Some(results) = request.results {
                    let results: Vec<_> = results.into_iter().map(varlink_tool_result).collect();
                    let conversation = conversation.lock().unwrap();
                    if let Some(context) = conversation.pending_context() {
                        super::audio::reserve_replay_media(context, &mut media_budget).map_err(GenerationError::InvalidInput)?;
                    }
                    let (epoch, context) = conversation.continue_with(&results, prompt, input)
                        .map_err(|e| GenerationError::InvalidInput(e.to_string()))?;
                    drop(conversation);
                    let replay = super::audio::validated_replay_media(&context).map_err(GenerationError::InvalidInput)?;
                    require_media_grants(&replay, &resolved)?;
                    check_support(&replay)?;
                    runtime.tool_results = Some(results);
                    (epoch, context)
                } else {
                    conversation.lock().unwrap().start(prompt, input)
                };
                epoch = turn_epoch;
                runtime.tool_context = Some(context);
            }
            if delivery == Delivery::Measure {
                let mut measurement = None;
                container
                    .stream_generation(&runtime, |value| {
                        resolved.cancellation
                            .ensure_not_cancelled()
                            .map_err(anyhow::Error::msg)?;
                        anyhow::ensure!(
                            ["token", "reasoning", "image_base64", "snapshot", "tool_calls", "result"]
                                .iter().all(|key| value[*key].is_null()),
                            "unexpected generated output during measurement"
                        );
                        if value["done"] == true {
                            let measured: aileron_varlink::aileron_Inference::RequestMeasurement =
                                serde_json::from_value(value["measurement"].clone())?;
                            anyhow::ensure!(
                                measured.input_tokens >= 0
                                    && measured.context_window_tokens > 0
                                    && measured.requested_output_tokens == i64::from(max_tokens)
                                    && matches!(
                                        measured.measurement_kind.as_str(),
                                        "exact" | "estimate"
                                    ),
                                "invalid runtime measurement"
                            );
                            measurement = Some(measured);
                        }
                        Ok(())
                    })
                    .map_err(|e| GenerationError::Failed(e.to_string()))?;
                return measurement
                    .map(Some)
                    .ok_or_else(|| GenerationError::Failed("runtime omitted measurement".into()));
            }
            let mut reply_error = None;
            let execution_start = std::time::Instant::now();
            let mut first_visible_ms = None;
            let mut images = 0;
            let result = container.stream_generation(&runtime, |value| {
                resolved.cancellation
                    .ensure_not_cancelled()
                    .map_err(anyhow::Error::msg)?;
                let mut events = Vec::new();
                if let Some(image) = value["image_base64"].as_str() {
                    anyhow::ensure!(delivery == Delivery::Stream && !guided, "images require a streaming language response");
                    images += 1;
                    anyhow::ensure!(images <= aileron_runtime_wire::MAX_REPLY_IMAGES, "too many images in language response");
                    let mut e = event("image");
                    e.image = Some(ReplyImage {
                        data_base64: image.into(),
                        mime_type: value["mime_type"].as_str().ok_or_else(|| anyhow::anyhow!("missing image MIME type"))?.into(),
                    });
                    events.push(e);
                }
                if let Some(text) = value["token"].as_str() {
                    let mut e = event("answer");
                    e.text = Some(text.into());
                    events.push(e);
                }
                if options.include_reasoning == Some(true)
                    && let Some(text) = value["reasoning"].as_str()
                {
                    let mut e = event("reasoning");
                    e.text = Some(text.into());
                    events.push(e);
                }
                if let Some(snapshot) = value["snapshot"]
                    .as_str()
                    .or_else(|| value["result"].as_str())
                {
                    if let Some(schema) = &schema {
                        crate::container::validate_json_schema(snapshot, schema)?;
                    }
                    let mut e = event("snapshot");
                    e.snapshot_json = Some(snapshot.into());
                    events.push(e);
                }
                if let Some(calls) = value.get("tool_calls") {
                    let calls: Vec<crate::container::ToolCall> =
                        serde_json::from_value(calls.clone())?;
                    conversation.lock().unwrap().remember(
                        epoch,
                        runtime.tool_context.as_ref().unwrap_or(&Value::Null),
                        &calls,
                    )?;
                    let mut e = event("tool_calls");
                    e.tool_calls = Some(varlink_tool_calls(calls));
                    events.push(e);
                }
                if value["done"] == true {
                    if let Some(passes) = value["timing_passes"].as_array() {
                        for (i, pass) in passes.iter().take(2).enumerate() {
                            let engine = &pass["engine"];
                            tracing::info!(event = "generation_pass", session_id = %request.session_id,
                                request_id = %runtime.id, profile_id = %resolved.profile_id, pass = i + 1,
                                prompt_ms = engine["prompt_ms"].as_f64(), decode_ms = engine["decode_ms"].as_f64(),
                                evaluated_tokens = engine["prompt_evaluated_tokens"].as_u64(),
                                cached_tokens = engine["cached_tokens"].as_u64(), decoded_tokens = engine["decoded_tokens"].as_u64(),
                                first_reasoning_ms = pass["first_reasoning_ms"].as_u64(),
                                last_reasoning_ms = pass["last_reasoning_ms"].as_u64(),
                                first_content_ms = pass["first_content_ms"].as_u64(), elapsed_ms = pass["elapsed_ms"].as_u64(),
                                "model generation pass");
                        }
                    }
                    if guided && value.get("tool_calls").is_none() {
                        conversation.lock().unwrap().complete(epoch)?;
                    }
                    let mut e = event("completed");
                    e.finish_reason = value["finish_reason"]
                        .as_str()
                        .map(str::to_owned)
                        .or_else(|| value.get("tool_calls").map(|_| "tool_calls".to_owned()));
                    e.usage = value
                        .get("usage")
                        .filter(|v| !v.is_null())
                        .map(|v| serde_json::from_value(v.clone()))
                        .transpose()?;
                    events.push(e);
                }
                for event in events {
                    match emit(event) {
                        Ok(true) => {
                            first_visible_ms.get_or_insert_with(|| observability::elapsed_ms(execution_start));
                        }
                        Ok(false) => {}
                        Err(error) => {
                            reply_error = Some(error);
                            anyhow::bail!("generation reply failed");
                        }
                    }
                }
                Ok(())
            });
            tracing::info!(event = "generation_finished", session_id = %request.session_id,
                profile_id = %resolved.profile_id, request_id = %runtime.id, guided,
                first_visible_ms, execution_ms = observability::elapsed_ms(execution_start),
                success = result.is_ok(), "generation finished");
            if let Some(error) = reply_error {
                return Err(GenerationError::Reply(error));
            }
            result
                .map(|_| None)
                .map_err(|e| GenerationError::Failed(e.to_string()))
        },
    )
    .await
}
