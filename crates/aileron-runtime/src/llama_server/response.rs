use std::io::BufRead;
use std::time::Instant;

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

use super::stream::{MAX_EVENT_BYTES, inline_image, read_events};
use crate::Request;
use aileron_runtime_wire::{MAX_ENCODED_REPLY_IMAGE, MAX_REPLY_IMAGES};

const MAX_STRUCTURED_BYTES: usize = 16 * 1024 * 1024;

fn image_url(part: &Value) -> Result<Option<&str>> {
    if part["type"] != "image_url" {
        return Ok(None);
    }
    part["image_url"]["url"]
        .as_str()
        .map(Some)
        .context("missing reply image URL")
}

fn parse_chunk(data: &str) -> Result<Value> {
    let chunk: Value = serde_json::from_str(data).context("invalid JSON in server event")?;
    if data.len() > MAX_EVENT_BYTES {
        let parts = chunk["choices"][0]["delta"]["content"]
            .as_array()
            .context("oversized server event without images")?;
        let image_bytes = parts.iter().try_fold(0, |bytes, part| {
            anyhow::Ok(bytes + image_url(part)?.map_or(0, str::len))
        })?;
        ensure!(
            data.len() <= MAX_EVENT_BYTES + image_bytes,
            "server SSE event exceeds size limit"
        );
    }
    Ok(chunk)
}

fn image_event(id: &str, url: &str) -> Result<Value> {
    let (mime, data) = inline_image(url).context("expected an inline PNG or JPEG data URL")?;
    ensure!(
        data.len() <= MAX_ENCODED_REPLY_IMAGE,
        "oversized reply image"
    );
    Ok(json!({"id":id,"mime_type":mime,"image_base64":data}))
}

pub(super) fn translate(
    req: &Request,
    started: Instant,
    input: impl BufRead,
    mut send: impl FnMut(Value) -> Result<()>,
) -> Result<()> {
    let structured = matches!(
        req.request_type.as_str(),
        "generate_structured" | "generate_structured_stream" | "detect"
    );
    let mut answer = String::new();
    let mut finish = None;
    let mut usage = None;
    let mut engine = Value::Null;
    let mut first_reasoning_ms = None;
    let mut last_reasoning_ms = None;
    let mut first_content_ms = None;
    let mut tool_calls = super::tools::Calls::default();
    let mut tool_reasoning = String::new();
    let mut remaining_images =
        if req.request_type == "generate" && req.tools.as_ref().is_none_or(Vec::is_empty) {
            MAX_REPLY_IMAGES
        } else {
            0
        };
    read_events(input, remaining_images, |data| {
        let arrival_ms = started.elapsed().as_millis() as u64;
        let mut record_first_content = || {
            first_content_ms.get_or_insert(arrival_ms);
        };
        let chunk = parse_chunk(data)?;
        if let Some(error) = chunk.get("error") {
            return Err(super::server_error(
                error,
                Some(super::request::maximum_tokens(req)),
            ));
        }
        if let Some(value) = chunk.get("usage").filter(|v| v.is_object()) {
            usage = Some(value.clone());
        }
        if let Some(timings) = chunk.get("timings") {
            engine = json!({
                "prompt_ms": timings["prompt_ms"].as_f64(),
                "decode_ms": timings["predicted_ms"].as_f64(),
                "prompt_evaluated_tokens": timings["prompt_n"].as_u64(),
                "cached_tokens": timings["cache_n"].as_u64(),
                "decoded_tokens": timings["predicted_n"].as_u64(),
            });
        }
        let choices = chunk["choices"]
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("server event has no choices array"))?;
        ensure!(choices.len() <= 1, "server returned multiple choices");
        for choice in choices {
            ensure!(
                choice["index"].as_u64() == Some(0),
                "unexpected server choice index"
            );
            let delta = &choice["delta"];
            if delta["reasoning_content"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
            {
                first_reasoning_ms.get_or_insert(arrival_ms);
                last_reasoning_ms = Some(arrival_ms);
            }
            if delta["tool_calls"]
                .as_array()
                .is_some_and(|calls| !calls.is_empty())
            {
                record_first_content();
            }
            if req.tools.as_ref().is_some_and(|tools| !tools.is_empty())
                && let Some(text) = delta["reasoning_content"].as_str()
            {
                ensure!(
                    tool_reasoning.len() + text.len() <= 1024 * 1024,
                    "tool reasoning exceeds pending-history limit"
                );
                tool_reasoning.push_str(text);
            }
            if req.include_reasoning
                && let Some(text) = delta["reasoning_content"]
                    .as_str()
                    .filter(|text| !text.is_empty())
            {
                send(json!({"id":req.id,"reasoning":text}))?;
            }
            tool_calls.extend(delta)?;
            let content = &delta["content"];
            let parts = match content {
                Value::Null => &[][..],
                Value::String(_) => std::slice::from_ref(content),
                Value::Array(parts) if req.request_type == "generate" && finish.is_none() => {
                    parts.as_slice()
                }
                _ => anyhow::bail!("unexpected server content"),
            };
            for part in parts {
                if let Some(url) = image_url(part)? {
                    ensure!(remaining_images > 0, "unexpected or excess reply image");
                    let event = image_event(&req.id, url)?;
                    remaining_images -= 1;
                    record_first_content();
                    send(event)?;
                    continue;
                }
                let text = if part["type"] == "text" {
                    part["text"].as_str().context("missing reply text")?
                } else {
                    part.as_str().context("unsupported reply part")?
                };
                if text.is_empty() {
                    continue;
                }
                ensure!(finish.is_none(), "content after server finish reason");
                record_first_content();
                if structured {
                    ensure!(
                        answer.len() + text.len() <= MAX_STRUCTURED_BYTES,
                        "structured answer exceeds size limit"
                    );
                    answer.push_str(text);
                } else {
                    send(json!({"id":req.id,"token":text}))?;
                }
            }
            if let Some(reason) = choice.get("finish_reason").filter(|v| !v.is_null()) {
                let reason = reason
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("invalid finish reason"))?;
                ensure!(
                    matches!(reason, "stop" | "length" | "tool_calls"),
                    "unsupported finish reason: {reason}"
                );
                ensure!(finish.is_none(), "duplicate finish reason");
                finish = Some(reason.to_owned());
            }
        }
        Ok(())
    })?;
    let finish =
        finish.ok_or_else(|| anyhow::anyhow!("server completed without a finish reason"))?;
    let mut terminal = json!({"id":req.id,"done":true,"finish_reason":finish});
    terminal["timing_passes"] = json!([{
        "first_reasoning_ms":first_reasoning_ms, "last_reasoning_ms":last_reasoning_ms,
        "first_content_ms":first_content_ms, "engine":engine,
        "elapsed_ms":started.elapsed().as_millis() as u64
    }]);
    if let Some(usage) = usage {
        terminal["usage"] = usage;
    }
    if finish == "tool_calls" {
        terminal["tool_calls"] = tool_calls.finish(req)?;
        if !tool_reasoning.is_empty() {
            terminal["tool_calls"][0]["reasoning"] = json!(tool_reasoning);
        }
    } else if structured {
        let mut parsed: Value = serde_json::from_str(&answer).map_err(|err| {
            super::request_failure(
                "schema_validation_failed",
                format!("server final answer is not complete JSON: {err}"),
            )
        })?;
        if req.request_type == "detect" {
            terminal["detections"] = parsed
                .as_object_mut()
                .filter(|fields| fields.len() == 1)
                .and_then(|fields| fields.remove("detections"))
                .filter(|v| {
                    v.as_array()
                        .is_some_and(|items| items.iter().all(valid_detection))
                })
                .ok_or_else(|| {
                    super::request_failure(
                        "schema_validation_failed",
                        "expected an object containing only a valid detections array",
                    )
                })?;
        } else if req.request_type == "generate_structured_stream" {
            send(json!({"id":req.id,"snapshot":answer}))?;
            terminal["snapshot"] = json!(answer);
        } else {
            terminal["result"] = json!(answer);
        }
    }
    send(terminal)
}

fn valid_detection(item: &Value) -> bool {
    const NUMBERS: [&str; 5] = ["confidence", "x", "y", "width", "height"];
    item.as_object()
        .is_some_and(|fields| fields.len() == NUMBERS.len() + 1)
        && item["label"].is_string()
        && NUMBERS
            .iter()
            .all(|key| item[key].as_f64().is_some_and(|n| (0.0..=1.0).contains(&n)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn run(kind: &str, chunks: Vec<Value>, done: bool) -> (Result<()>, Vec<Value>) {
        let mut data = chunks
            .into_iter()
            .map(|v| format!("data: {v}\n\n"))
            .collect::<String>();
        if done {
            data.push_str("data: [DONE]\n\n");
        }
        let req: Request = serde_json::from_value(json!({"id":"test","type":kind})).unwrap();
        let mut output = Vec::new();
        let result = translate(&req, Instant::now(), Cursor::new(data), |v| {
            output.push(v);
            Ok(())
        });
        (result, output)
    }

    fn chunk(delta: Value, reason: Value) -> Value {
        json!({"choices":[{"index":0,"delta":delta,"finish_reason":reason}]})
    }

    #[test]
    fn detect_rejects_malformed_results_without_retiring_the_runtime() {
        let detect = |answer: &str| {
            run(
                "detect",
                vec![chunk(json!({"content":answer}), json!("stop"))],
                true,
            )
        };
        for answer in [
            "{}",
            r#"{"detections":null}"#,
            r#"{"detections":[],"extra":1}"#,
            r#"{"detections":[{}]}"#,
            r#"{"detections":[{"label":"cat","confidence":2,"x":0,"y":0,"width":1,"height":1}]}"#,
        ] {
            let (result, events) = detect(answer);
            assert!(events.is_empty());
            assert_eq!(
                result
                    .unwrap_err()
                    .downcast::<super::super::RequestFailure>()
                    .unwrap()
                    .code,
                "schema_validation_failed"
            );
        }
        let (result, events) = detect(r#"{"detections":[]}"#);
        result.unwrap();
        assert_eq!(events[0]["detections"], json!([]));
        let item = json!({"label":"cat","confidence":0.9,"x":0,"y":0,"width":1,"height":1});
        let (result, events) = detect(&json!({"detections":[item]}).to_string());
        result.unwrap();
        assert_eq!(events[0]["detections"][0], item);
    }

    #[test]
    fn accepts_multiple_images_in_a_large_server_event() {
        use base64::{Engine, engine::general_purpose::STANDARD};
        let mut bytes = vec![0; 400 * 1024];
        bytes[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        let url = format!("data:image/png;base64,{}", STANDARD.encode(bytes));
        let image = json!({"type":"image_url","image_url":{"url":url}});
        let (result, output) = run(
            "generate",
            vec![chunk(
                json!({"content":[
                    image, {"type":"text","text":"between"}, image
                ]}),
                json!("stop"),
            )],
            true,
        );
        result.unwrap();
        assert_eq!(output[0]["mime_type"], "image/png");
        assert_eq!(output[1]["token"], "between");
        assert_eq!(output[2]["mime_type"], "image/png");
        assert_eq!(output[3]["done"], true);
    }

    #[test]
    fn image_budget_counts_escaped_slashes_once() {
        let payload = "/".repeat(600 * 1024);
        let part = json!({"type":"image_url","image_url":{"url":format!("data:image/jpeg;base64,{payload}")}});
        let event = chunk(json!({"content":[part,part]}), json!("stop"));
        for slash in ["\\/", "\\u002f"] {
            let escaped = event
                .to_string()
                .replace('/', slash)
                .replace("base64,", "base64\\u002c")
                .replace("\"url\":", "\"url\"\ndata: :");
            let input = format!("data: {escaped}\n\ndata: [DONE]\n\n");
            let req = serde_json::from_value(json!({"id":"test","type":"generate"})).unwrap();
            let mut images = 0;
            translate(&req, Instant::now(), Cursor::new(input), |event| {
                if let Some(data) = event["image_base64"].as_str() {
                    assert_eq!(data, payload);
                    images += 1;
                }
                Ok(())
            })
            .unwrap();
            assert_eq!(images, 2);
        }
    }

    #[test]
    fn image_budget_does_not_raise_the_text_limit() {
        let text = "x".repeat(MAX_EVENT_BYTES);
        for content in [json!(text), json!([{"type":"text", "text":text}])] {
            let (result, output) = run(
                "generate",
                vec![chunk(json!({"content":content}), json!("stop"))],
                true,
            );
            assert!(result.is_err() && output.is_empty());
        }
    }

    #[test]
    fn limits_images_across_server_events() {
        let image = json!({"type":"image_url","image_url":{"url":"data:image/jpeg;base64,/9j/"}});
        let mut chunks = vec![chunk(json!({"content":[image]}), Value::Null); 9];
        chunks.push(chunk(json!({}), json!("stop")));
        let (result, output) = run("generate", chunks, true);
        assert!(result.is_err());
        assert_eq!(output.len(), 8);
    }

    #[test]
    fn streams_inline_images_in_content_order_without_fetching_urls() {
        let image = |url: &str| json!({"type":"image_url","image_url":{"url":url}});
        let (result, output) = run(
            "generate",
            vec![chunk(
                json!({"content":[
                    image("data:image/png;base64,iVBORw0KGgo="),
                    {"type":"text","text":"then"},
                    image("data:image/jpeg;base64,/9j/"),
                ]}),
                json!("stop"),
            )],
            true,
        );
        result.unwrap();
        assert_eq!(output[0]["mime_type"], "image/png");
        assert_eq!(output[1]["token"], "then");
        assert_eq!(output[2]["image_base64"], "/9j/");
        assert_eq!(output[3]["done"], true);
        for url in [
            "https://example.org/a.png",
            "file:///image",
            "data:image/svg+xml;base64,AAAA",
        ] {
            let (result, output) = run(
                "generate",
                vec![chunk(json!({"content":[image(url)]}), json!("stop"))],
                true,
            );
            assert!(result.is_err() && output.is_empty());
        }
    }

    #[test]
    fn reasoning_and_content_in_one_delta_share_the_arrival_time() {
        let req =
            serde_json::from_value(json!({"id":"test","type":"generate","include_reasoning":true}))
                .unwrap();
        let event = chunk(
            json!({"reasoning_content":"thinking","content":"answer"}),
            json!("stop"),
        );
        let input = format!("data: {event}\n\ndata: [DONE]\n\n");
        let mut pass = Value::Null;
        translate(&req, Instant::now(), Cursor::new(input), |event| {
            if event["reasoning"].is_string() {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            if event["done"] == true {
                pass = event["timing_passes"][0].clone();
            }
            Ok(())
        })
        .unwrap();
        assert!(pass["first_content_ms"].is_u64());
        assert_eq!(pass["first_content_ms"], pass["first_reasoning_ms"]);
    }

    #[test]
    fn separates_reasoning_and_waits_for_usage() {
        let (result, output) = run(
            "generate",
            vec![
                chunk(json!({"reasoning_content":"secret"}), Value::Null),
                chunk(json!({"content":"answer"}), json!("length")),
                json!({"choices":[],"usage":{"completion_tokens":42}}),
            ],
            true,
        );
        result.unwrap();
        assert_eq!(output.len(), 2);
        assert_eq!(output[0], json!({"id":"test","token":"answer"}));
        assert_eq!(output[1]["usage"]["completion_tokens"], 42);
        assert_eq!(output[1]["finish_reason"], "length");
        let pass = &output[1]["timing_passes"][0];
        assert!(pass["first_reasoning_ms"].is_u64());
        assert!(pass["last_reasoning_ms"].is_u64());
        assert!(pass["first_content_ms"].is_u64());
        assert!(!output[1].to_string().contains("secret"));
    }

    #[test]
    fn structured_result_never_extracts_json_from_reasoning() {
        let (result, output) = run(
            "generate_structured",
            vec![chunk(
                json!({"reasoning_content":"{}", "content":"not JSON"}),
                json!("stop"),
            )],
            true,
        );
        assert!(result.is_err());
        assert!(output.is_empty());
        let (result, output) = run(
            "generate_structured_stream",
            vec![chunk(json!({"content":"{\"ok\":true}"}), json!("stop"))],
            true,
        );
        result.unwrap();
        assert_eq!(output.len(), 2);
        assert_eq!(output[0]["snapshot"], output[1]["snapshot"]);
        assert_eq!(output[1]["done"], true);
    }

    #[test]
    fn incomplete_stream_never_emits_success() {
        for (chunks, done) in [
            (
                vec![chunk(json!({"content":"partial"}), Value::Null)],
                false,
            ),
            (vec![], true),
            (vec![json!({"error":"failure"})], true),
        ] {
            let (result, output) = run("generate", chunks, done);
            assert!(result.is_err());
            assert!(output.iter().all(|v| v.get("done").is_none()));
        }
    }

    #[test]
    fn preserves_context_limit_error_and_token_counts() {
        let (result, output) = run(
            "generate",
            vec![json!({"error": {
                "type":"exceed_context_size_error", "message":"prompt too long",
                "n_prompt_tokens":5000, "n_ctx":4096
            }})],
            false,
        );
        assert!(output.is_empty());
        let error = result.unwrap_err();
        let context = error
            .downcast_ref::<crate::ContextWindowExceeded>()
            .expect("context errors must retain the existing runtime error type");
        assert_eq!(context.prompt_tokens, 5000);
        assert_eq!(context.context_tokens, 4096);
    }

    #[test]
    fn tool_reasoning_is_internal_continuation_context_without_opt_in() {
        let req: Request = serde_json::from_value(json!({"id":"test","type":"generate_structured",
            "tools":[{"name":"lookup"}]}))
        .unwrap();
        let chunk = chunk(
            json!({"reasoning_content":"private tool planning",
            "tool_calls":[{"index":0,"id":"call-1","function":{"name":"lookup","arguments":"{}"}}]}),
            json!("tool_calls"),
        );
        let data = format!("data: {chunk}\n\ndata: [DONE]\n\n");
        let mut events = Vec::new();
        translate(&req, Instant::now(), Cursor::new(data), |event| {
            events.push(event);
            Ok(())
        })
        .unwrap();
        assert_eq!(events.len(), 1);
        assert!(events[0].get("reasoning").is_none());
        assert_eq!(
            events[0]["tool_calls"][0]["reasoning"],
            "private tool planning"
        );
    }
}
