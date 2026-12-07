use aileron_runtime::{
    ContentPart, Request, select_tool_name, send, send_unsupported, stub_synthesis_chunks,
};
use anyhow::Result;
use base64::Engine;
use serde_json::json;

fn main() -> Result<()> {
    aileron_runtime::serve_requests("aileron-stub", handle_request)
}

fn handle_request(req: Request) -> Result<()> {
    match req.request_type.as_str() {
        "generate" => handle_generate(&req),
        "generate_structured" => handle_generate_structured(&req),
        "generate_structured_stream" => handle_generate_structured_stream(&req),
        "embed" => send(json!({
            "id": req.id,
            "embedding": [0.0, 0.1, 0.2, 0.3],
            "done": true,
        })),
        "transcribe" => handle_transcribe(&req),
        "synthesize" => handle_synthesize(&req),
        "describe" => send(json!({
            "id": req.id,
            "token": "Stub description: an image was received.",
            "done": true,
        })),
        "ocr" => send(json!({
            "id": req.id,
            "token": "Stub OCR: extracted text from image.",
            "done": true,
        })),
        "detect" => handle_detect(&req),
        "segment" => handle_segment(&req),
        "depth" => handle_depth(&req),
        _ => send_unsupported(&req),
    }
}

fn handle_synthesize(req: &Request) -> Result<()> {
    for response in synthesis_responses(req)? {
        send(response)?;
    }
    Ok(())
}

fn synthesis_responses(req: &Request) -> Result<Vec<serde_json::Value>> {
    let text = req
        .text
        .as_deref()
        .filter(|text| !text.trim().is_empty())
        .ok_or_else(|| anyhow::anyhow!("synthesis text must not be empty"))?;
    if !matches!(
        req.execution_mode.as_deref(),
        None | Some("") | Some("interactive") | Some("background")
    ) {
        anyhow::bail!("unsupported execution mode");
    }

    let mut responses = Vec::new();
    for (index, pcm) in stub_synthesis_chunks(text).into_iter().enumerate() {
        let mut response = json!({
            "id": req.id,
            "audio": base64::engine::general_purpose::STANDARD.encode(pcm),
        });
        if index == 0 {
            response["sample_rate"] = 24_000.into();
            response["channels"] = 1.into();
            response["sample_format"] = "s16le".into();
        }
        responses.push(response);
    }
    responses.push(json!({"id": req.id, "audio": "", "done": true}));
    Ok(responses)
}

fn handle_generate(req: &Request) -> Result<()> {
    let rendered_input = req.input.as_ref().map(|messages| {
        messages
            .iter()
            .map(|message| {
                let content = message
                    .content
                    .iter()
                    .map(|part| match part {
                        ContentPart::InputText { text } | ContentPart::OutputText { text } => {
                            text.as_str()
                        }
                        ContentPart::InputImage { .. } => "[image]",
                        ContentPart::InputAudio { .. } => "[audio]",
                    })
                    .collect::<Vec<_>>()
                    .join(" ");
                format!("{}: {content}", message.role)
            })
            .collect::<Vec<_>>()
            .join("\n")
    });
    let prompt = rendered_input
        .as_deref()
        .or(req.prompt.as_deref())
        .unwrap_or("(empty prompt)");
    let words = prompt.split_whitespace().collect::<Vec<_>>();
    if words.is_empty() {
        return send(json!({
            "id": req.id,
            "token": "(stub: no prompt provided)",
            "done": true,
        }));
    }

    for (index, word) in words.iter().take(32).enumerate() {
        let is_last = index == words.len() - 1 || index == 31;
        let token = if is_last {
            (*word).to_string()
        } else {
            format!("{word} ")
        };
        let mut chunk = json!({"id": req.id, "token": token});
        if is_last {
            chunk["done"] = true.into();
        }
        send(chunk)?;
    }

    Ok(())
}

fn strip_any_prefix<'a>(text: &'a str, prefixes: &[&str]) -> Option<&'a str> {
    let lower = text.to_ascii_lowercase();
    prefixes.iter().find_map(|prefix| {
        lower
            .starts_with(prefix)
            .then(|| text[prefix.len()..].trim_start())
    })
}

fn counter_operand(text: &str) -> Option<&str> {
    let first = text.chars().next()?;
    if matches!(first, '\'' | '"') {
        let inner = text.strip_prefix(first)?.strip_suffix(first)?;
        return (!inner.is_empty() && !inner.contains(first)).then_some(inner);
    }
    (!text.contains(char::is_whitespace)).then_some(text)
}

fn counter_arguments(prompt: &str) -> Option<serde_json::Value> {
    let request = prompt.strip_prefix("User request: ").or_else(|| {
        prompt
            .strip_prefix("Available app tool:")?
            .split_once("\n\nUser request: ")
            .map(|(_, question)| question)
    });
    let question = if let Some(request) = request {
        request
            .rsplit_once("\n\nReturn action=call_tool")
            .map_or(request, |(question, _)| question)
    } else {
        prompt
    };
    let question = question.trim().trim_end_matches(['?', '.']).trim_end();
    let rest = strip_any_prefix(
        question,
        &["how many times does ", "count occurrences of ", "count "],
    )?;
    let rest = strip_any_prefix(
        rest,
        &["the character ", "the letter ", "character ", "letter "],
    )
    .unwrap_or(rest);
    let (character, rest) = rest.split_once(char::is_whitespace)?;
    let mut chars = counter_operand(character)?.chars();
    let character = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    let rest = rest.trim_start();
    let rest = strip_any_prefix(rest, &["occur ", "appear "]).unwrap_or(rest);
    let word = counter_operand(strip_any_prefix(rest, &["in ", "within "])?)?;
    Some(json!({"character": character, "word": word}))
}

fn stub_tool_request(req: &Request) -> Option<serde_json::Value> {
    let tools = req.tools.as_deref()?;
    if tools.is_empty()
        || req
            .tool_results
            .as_ref()
            .is_some_and(|results| !results.is_empty())
    {
        return None;
    }
    let name = select_tool_name(Some(tools), req.prompt.as_deref());
    let arguments = if name == "count_character_occurrences" {
        let Some(arguments) = req.prompt.as_deref().and_then(counter_arguments) else {
            return Some(json!({
                "id": req.id, "done": true, "error": "invalid_input",
                "reason": "Specify one character and its target, for example: Count the character a in banana."
            }));
        };
        arguments
    } else {
        json!({})
    };
    Some(json!({
        "id": req.id,
        "tool_calls": [{
            "id": "stub-tool-call-1",
            "name": name,
            "arguments_json": arguments.to_string(),
        }],
        "done": true,
    }))
}

fn handle_generate_structured(req: &Request) -> Result<()> {
    if let Some(call) = stub_tool_request(req) {
        return send(call);
    }

    let schema = req
        .response_format
        .as_ref()
        .map(|format| &format.schema)
        .unwrap_or(&serde_json::Value::Null);
    let result = aileron_runtime::stub_value_for_schema(schema);
    send(json!({
        "id": req.id,
        "result": serde_json::to_string(&result)?,
        "done": true,
    }))
}

fn handle_generate_structured_stream(req: &Request) -> Result<()> {
    if let Some(call) = stub_tool_request(req) {
        return send(call);
    }

    let schema = req
        .response_format
        .as_ref()
        .map(|format| &format.schema)
        .unwrap_or(&serde_json::Value::Null);
    let result = serde_json::to_string(&aileron_runtime::stub_value_for_schema(schema))?;
    send(json!({"id": req.id, "snapshot": result}))?;
    send(json!({"id": req.id, "snapshot": result, "done": true}))
}

fn handle_transcribe(req: &Request) -> Result<()> {
    if req.language_hint.as_deref() == Some("zxx") {
        return send(
            json!({"id":req.id, "error":"unsupported_language", "reason":"no linguistic content", "done":true}),
        );
    }
    let task = req.task.as_deref().unwrap_or("transcribe");
    let verb = if task == "translate" {
        "translation"
    } else {
        "transcription"
    };
    let suffix = req
        .language_hint
        .as_deref()
        .filter(|hint| !hint.is_empty())
        .map(|hint| format!(" Language hint: {hint}."))
        .unwrap_or_default();

    send(json!({
        "id": req.id,
        "token": format!("Stub {verb}: "),
    }))?;
    send(json!({
        "id": req.id,
        "token": format!("audio received.{suffix}"),
        "done": true,
    }))
}

fn handle_detect(req: &Request) -> Result<()> {
    send(json!({
        "id": req.id,
        "detections": [{
            "label": "stub object",
            "confidence": 1.0,
            "x": 0.1,
            "y": 0.1,
            "width": 0.8,
            "height": 0.8,
        }],
        "done": true,
    }))
}

fn handle_segment(req: &Request) -> Result<()> {
    let label = if req.points.as_ref().is_some_and(|points| !points.is_empty()) {
        "stub prompted object"
    } else if req.boxes.as_ref().is_some_and(|boxes| !boxes.is_empty()) {
        "stub boxed object"
    } else {
        "stub mask"
    };
    send(json!({
        "id": req.id,
        "masks": [{
            "label": label,
            "confidence": 1.0,
            "x": 0.2,
            "y": 0.2,
            "width": 0.6,
            "height": 0.6,
            "mask_base64": "/w==",
            "mask_width": 1,
            "mask_height": 1,
        }],
        "done": true,
    }))
}

fn handle_depth(req: &Request) -> Result<()> {
    send(json!({
        "id": req.id,
        "depth": {
            "width": 4,
            "height": 4,
            "values": [
                0.5, 0.8, 1.2, 1.8,
                0.8, 1.2, 1.8, 2.4,
                1.2, 1.8, 2.4, 3.2,
                1.8, 2.4, 3.2, 4.0
            ],
            "unit": "meter",
            "minimum": 0.5,
            "maximum": 4.0
        },
        "done": true,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counter_call_supplies_both_demo_arguments() {
        let request: Request = serde_json::from_value(json!({
            "id":"req", "type":"generate_structured_stream", "tools":[{"name":"count_character_occurrences"}],
            "prompt":"User request: How many times does the letter s occur in Mississippi?\n\nReturn action=call_tool"
        })).unwrap();
        let call = stub_tool_request(&request).unwrap();
        let arguments: serde_json::Value =
            serde_json::from_str(call["tool_calls"][0]["arguments_json"].as_str().unwrap())
                .unwrap();
        assert_eq!(arguments, json!({"word":"Mississippi","character":"s"}));
    }

    #[test]
    fn counter_accepts_the_short_form_and_rejects_ambiguous_requests() {
        let response = |question: &str| {
            let request = serde_json::from_value(json!({
                "id": "counter", "type": "generate_structured_stream",
                "tools": [{"name": "count_character_occurrences"}],
                "prompt": format!("Available app tool: count_character_occurrences\n\nUser request: {question}\n\nReturn action=call_tool")
            })).unwrap();
            stub_tool_request(&request).unwrap()
        };
        for (question, character, word) in [
            ("Count the character a in banana", "a", "banana"),
            ("Count the letter 'É' within CAFÉ.", "É", "CAFÉ"),
            (
                "How many times does R appear in Raspberry?",
                "R",
                "Raspberry",
            ),
        ] {
            let call = response(question);
            let args: serde_json::Value =
                serde_json::from_str(call["tool_calls"][0]["arguments_json"].as_str().unwrap())
                    .unwrap();
            assert_eq!(
                args,
                json!({"character":character, "word":word}),
                "{question}"
            );
        }
        for question in [
            "Count the letters in banana",
            "Count the character a or b in banana",
            "Count the character a in banana or mango",
            "Count the letter a in",
            "Count the character a in banana\nor mango",
        ] {
            let rejected = response(question);
            assert_eq!(rejected["error"], "invalid_input", "{question}");
            assert_eq!(rejected["id"], "counter");
            assert_eq!(rejected["done"], true);
            assert!(rejected.get("tool_calls").is_none());
        }
    }

    #[test]
    fn synthesis_responses_preserve_id_emit_multiple_chunks_and_terminate() {
        let request: Request = serde_json::from_value(json!({
            "id": "request-1",
            "type": "synthesize",
            "text": "Hello there",
            "voice_id": "",
            "language_hint": "en",
            "execution_mode": "interactive"
        }))
        .unwrap();

        let responses = synthesis_responses(&request).unwrap();

        assert!(responses.len() > 2);
        assert!(
            responses
                .iter()
                .all(|response| response["id"] == "request-1")
        );
        assert_eq!(responses[0]["sample_rate"], 24_000);
        assert_eq!(responses[0]["channels"], 1);
        assert_eq!(responses[0]["sample_format"], "s16le");
        assert_eq!(responses.last().unwrap()["audio"], "");
        assert_eq!(responses.last().unwrap()["done"], true);
    }

    #[test]
    fn synthesis_responses_reject_empty_text_and_unknown_execution_mode() {
        let mut request: Request = serde_json::from_value(json!({
            "id": "request-1",
            "type": "synthesize",
            "text": "  "
        }))
        .unwrap();
        assert!(synthesis_responses(&request).is_err());

        request.text = Some("hello".to_string());
        request.execution_mode = Some("urgent".to_string());
        assert!(synthesis_responses(&request).is_err());
    }
}
