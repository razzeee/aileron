mod classification;
mod embeddings;
mod gguf;
mod measurement;
mod process;
mod reasoning;
mod request;
mod response;
mod session_cache;
mod stream;
mod tools;
mod transport;
mod vision;

use crate::{ContextWindowExceeded, send};
use anyhow::Result;
use serde_json::{Value, json};

#[derive(Debug)]
struct RequestFailure {
    code: &'static str,
    reason: String,
}

impl std::fmt::Display for RequestFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason)
    }
}
impl std::error::Error for RequestFailure {}

fn request_failure(code: &'static str, reason: impl Into<String>) -> anyhow::Error {
    RequestFailure {
        code,
        reason: reason.into(),
    }
    .into()
}

fn server_error(value: &Value, max_tokens: Option<u32>) -> anyhow::Error {
    let error = value.get("error").unwrap_or(value);
    if error["type"] == "exceed_context_size_error"
        && let (Some(prompt), Some(context)) =
            (error["n_prompt_tokens"].as_u64(), error["n_ctx"].as_u64())
        && let (Ok(prompt), Ok(context)) = (usize::try_from(prompt), usize::try_from(context))
        && prompt > 0
        && context > 0
    {
        return match max_tokens {
            Some(max) => ContextWindowExceeded::generation(prompt, max, context),
            None => ContextWindowExceeded::embedding(prompt, context),
        }
        .into();
    }
    if error["type"] == "invalid_request_error" {
        return request_failure(
            "invalid_input",
            error["message"]
                .as_str()
                .unwrap_or("invalid server request"),
        );
    }
    if error["type"] == "not_supported_error" {
        return request_failure(
            "unsupported_request",
            error["message"]
                .as_str()
                .unwrap_or("unsupported server operation"),
        );
    }
    anyhow::anyhow!("llama-server error: {error}")
}

pub fn run() -> Result<()> {
    let mut server = process::Server::start()?;
    let properties = server.transport.get_json("/props")?;
    let capabilities = reasoning::Capabilities::from_props(&properties, &server.model_name);
    let mut provenance: Value = serde_json::from_slice(&std::fs::read(
        "/usr/share/aileron/runtime-provenance.json",
    )?)?;
    provenance["reasoning"] = capabilities.json();
    provenance["audio_prompts"] = (properties["modalities"]["audio"] == true).into();
    let supports_images = properties["modalities"]["vision"]
        .as_bool()
        .unwrap_or(server.has_vision);
    provenance["image_prompts"] = supports_images.into();
    eprintln!("[aileron-runtime-metadata] {provenance}");
    eprintln!("[llama-server-adapter] ready");
    let mut cache = session_cache::SessionCache::default();
    let socket = aileron_runtime_wire::endpoint()?;
    while let Some(mut req) = crate::next_request(socket)? {
        if req.request_type == "capabilities" {
            send(json!({"id":req.id,"capabilities":capabilities.json(),"done":true}))?;
            continue;
        }
        if vision::has_image(&req) && !supports_images {
            send(
                json!({"id":req.id,"error":"unsupported_modality","reason":"loaded model does not support images","done":true}),
            )?;
            continue;
        }
        if req.request_type == "classify" || req.request_type == "embed" {
            cache = session_cache::SessionCache::default();
            let result = if req.request_type == "classify" {
                classification::classify(&server.transport, &req)
            } else {
                embeddings::embed(&server.transport, &req)
            };
            match result {
                Ok(value) => send(value)?,
                Err(error) => {
                    if let Some(context) = error.downcast_ref::<ContextWindowExceeded>() {
                        send(context.response(&req.id))?;
                    } else if let Some(failure) = error.downcast_ref::<RequestFailure>() {
                        send(
                            json!({"id":req.id,"error":failure.code,"reason":failure.reason,"done":true}),
                        )?;
                    } else {
                        send(
                            json!({"id":req.id,"error":"inference_failed","reason":format!("{error:#}"),"done":true}),
                        )?;
                        return Err(error);
                    }
                }
            }
            continue;
        }
        let mut body = match request::convert(&req) {
            Ok(body) => body,
            Err(error) => {
                let code = error
                    .downcast_ref::<RequestFailure>()
                    .map_or("unsupported_request", |failure| failure.code);
                send(json!({"id":req.id,"error":code,"reason":error.to_string(),"done":true}))?;
                continue;
            }
        };
        if properties["modalities"]["audio"] != true
            && body["messages"].as_array().is_some_and(|messages| {
                messages.iter().any(|message| {
                    message["content"]
                        .as_array()
                        .is_some_and(|parts| parts.iter().any(|part| part["type"] == "input_audio"))
                })
            })
        {
            send(
                json!({"id":req.id,"error":"unsupported_modality","reason":"loaded model does not support audio","done":true}),
            )?;
            continue;
        }
        if let Err(error) = capabilities.apply(&req, &mut body) {
            send(
                json!({"id":req.id,"error":"invalid_input","reason":error.to_string(),"done":true}),
            )?;
            continue;
        }
        if req.request_type == "measure_request" {
            if let Err(error) = server.ensure_running() {
                send(
                    json!({"id":req.id,"error":"inference_failed","reason":error.to_string(),"done":true}),
                )?;
                return Err(error);
            }
            match measurement::measure(&server.transport, body, &properties) {
                Ok(measurement) => {
                    send(json!({"id":req.id,"measurement":measurement,"done":true}))?
                }
                Err(error) => {
                    let code = error
                        .downcast_ref::<RequestFailure>()
                        .map_or("measurement_failed", |failure| failure.code);
                    send(json!({"id":req.id,"error":code,"reason":error.to_string(),"done":true}))?;
                }
            }
            continue;
        }
        // Multimodal placeholder tokens alone cannot establish image identity.
        let session = req.prompt_cache_session.take().filter(|id| {
            !id.is_empty()
                && body["messages"].as_array().is_some_and(|messages| {
                    messages
                        .iter()
                        .all(|message| !message["content"].is_array())
                })
        });
        req.input = None;
        req.image = None;
        req.tool_context = None;
        req.prompt = None;
        req.system = None;
        let mut write_failed = false;
        let result = server.ensure_running().and_then(|_| {
            body["cache_prompt"] = json!(cache.prepare(
                session.as_deref(),
                server.snapshot_directory.as_ref(),
                &server.transport,
            ));
            tools::generate(&server.transport, &req, &body, |value| {
                let result = send(value);
                if result.is_err() {
                    write_failed = true;
                }
                result
            })
        });
        if write_failed {
            return result;
        }
        if let Err(error) = result {
            if let Some(failure) = error.downcast_ref::<RequestFailure>() {
                send(
                    json!({"id":req.id,"error":failure.code,"reason":failure.reason,"done":true}),
                )?;
                continue;
            }
            if let Some(context) = error.downcast_ref::<ContextWindowExceeded>() {
                // A rejected prompt leaves the server usable. Preserve the
                // daemon's existing context telemetry and allow a shorter retry.
                send(context.response(&req.id))?;
                continue;
            }
            send(
                json!({"id":req.id,"error":"inference_failed","reason":format!("{error:#}"),"done":true}),
            )?;
            return Err(error);
        }
        cache.live = session;
    }
    Ok(())
}
