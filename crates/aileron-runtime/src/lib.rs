use std::fmt;

use anyhow::Result;
use serde::Deserialize;
use serde_json::{Value, json};

pub mod gguf;
pub mod llama_options;
#[cfg(feature = "llama-server")]
pub mod llama_server;

#[derive(Clone, Debug, Deserialize)]
pub struct Request {
    #[serde(default)]
    pub prompt_cache_session: Option<String>,
    #[serde(default = "unknown_id")]
    pub id: String,
    #[serde(default, rename = "type")]
    pub request_type: String,
    #[serde(default)]
    pub system: Option<String>,
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    pub questions: Option<Value>,
    #[serde(default)]
    pub input: Option<Vec<Message>>,
    #[serde(default)]
    pub max_tokens: Option<u32>,
    #[serde(default)]
    pub temperature: Option<f64>,
    #[serde(default)]
    pub thinking: Option<String>,
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    #[serde(default)]
    pub include_reasoning: bool,
    #[serde(default)]
    pub execution_mode: Option<String>,
    #[serde(default)]
    pub audio: Option<Media<String>>,
    #[serde(default)]
    pub image: Option<Media<Value>>,
    #[serde(default)]
    pub points: Option<Vec<Value>>,
    #[serde(default)]
    pub boxes: Option<Vec<Value>>,
    #[serde(default)]
    pub language_hint: Option<String>,
    #[serde(default)]
    pub voice_id: Option<String>,
    #[serde(default)]
    pub task: Option<String>,
    #[serde(default)]
    pub response_format: Option<ResponseFormat>,
    #[serde(default)]
    pub tools: Option<Vec<Value>>,
    #[serde(default)]
    pub tool_results: Option<Vec<Value>>,
    #[serde(default)]
    pub tool_context: Option<Value>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub enum Media<T> {
    Inline(T),
    #[serde(skip)]
    Bytes(Vec<u8>),
}

#[derive(Clone, Debug, Deserialize)]
pub struct Message {
    pub role: String,
    #[serde(default)]
    pub content: Vec<ContentPart>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "type")]
pub enum ContentPart {
    #[serde(rename = "input_text")]
    InputText { text: String },
    #[serde(rename = "output_text")]
    OutputText { text: String },
    #[serde(rename = "input_image")]
    InputImage { image: String, mime_type: String },
    #[serde(rename = "input_audio")]
    InputAudio { audio: String, mime_type: String },
}

#[derive(Clone, Debug, Deserialize)]
pub struct ResponseFormat {
    #[serde(default, rename = "type")]
    pub format_type: Option<String>,
    #[serde(default)]
    pub schema: Value,
}

fn unknown_id() -> String {
    "unknown".to_string()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextWindowExceeded {
    pub prompt_tokens: usize,
    pub max_tokens: Option<u32>,
    pub context_tokens: usize,
    pub operation: &'static str,
}

impl ContextWindowExceeded {
    pub fn generation(prompt_tokens: usize, max_tokens: u32, context_tokens: usize) -> Self {
        Self {
            prompt_tokens,
            max_tokens: Some(max_tokens),
            context_tokens,
            operation: "generate",
        }
    }

    pub fn continuation(prompt_tokens: usize, max_tokens: u32, context_tokens: usize) -> Self {
        Self {
            prompt_tokens,
            max_tokens: Some(max_tokens),
            context_tokens,
            operation: "generate_continuation",
        }
    }

    pub fn embedding(prompt_tokens: usize, context_tokens: usize) -> Self {
        Self {
            prompt_tokens,
            max_tokens: None,
            context_tokens,
            operation: "embed",
        }
    }

    pub fn response(&self, id: &str) -> Value {
        let mut response = json!({
            "id": id,
            "error": "context_window_exceeded",
            "reason": self.to_string(),
            "prompt_tokens": self.prompt_tokens,
            "context_tokens": self.context_tokens,
            "operation": self.operation,
            "done": true,
        });
        if let Some(max_tokens) = self.max_tokens {
            response["max_tokens"] = json!(max_tokens);
        }
        response
    }
}

impl fmt::Display for ContextWindowExceeded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.max_tokens {
            Some(max_tokens) => write!(
                f,
                "prompt plus requested output exceeds context: {} + {} > {}",
                self.prompt_tokens, max_tokens, self.context_tokens
            ),
            None => write!(
                f,
                "embedding input exceeds context: {} > {}",
                self.prompt_tokens, self.context_tokens
            ),
        }
    }
}

impl std::error::Error for ContextWindowExceeded {}

pub fn is_context_window_error(err: &anyhow::Error) -> bool {
    err.downcast_ref::<ContextWindowExceeded>().is_some()
}

pub fn send(value: Value) -> Result<()> {
    aileron_runtime_wire::reply(aileron_runtime_wire::endpoint()?, value)
}

pub fn terminal_error(id: &str, code: &str, reason: &str) -> Value {
    json!({"id": id, "error": code, "reason": reason, "done": true})
}

fn parse_request(input: aileron_runtime_wire::RuntimeInput) -> Result<Request> {
    let mut request: Request = serde_json::from_value(input.request)?;
    if let Some(bytes) = input.audio {
        request.audio = Some(Media::Bytes(bytes));
    }
    if let Some(bytes) = input.image {
        request.image = Some(Media::Bytes(bytes));
    }
    Ok(request)
}

fn next_request(socket: &std::os::unix::net::UnixStream) -> Result<Option<Request>> {
    while let Some(input) = aileron_runtime_wire::next_input(socket)? {
        let id = input.request["id"].as_str().unwrap_or("unknown").to_owned();
        match parse_request(input) {
            Ok(request) => return Ok(Some(request)),
            Err(error) => aileron_runtime_wire::reply(
                socket,
                terminal_error(&id, "invalid_input", &error.to_string()),
            )?,
        }
    }
    Ok(None)
}

pub fn serve_requests(
    log_prefix: &str,
    mut handler: impl FnMut(Request) -> Result<()>,
) -> Result<()> {
    let socket = aileron_runtime_wire::endpoint()?;
    eprintln!("[{log_prefix}] ready");
    while let Some(req) = next_request(socket)? {
        let req_id = req.id.clone();
        let req_type = req.request_type.clone();
        if let Err(err) = handler(req) {
            if let Some(context_error) = err.downcast_ref::<ContextWindowExceeded>() {
                eprintln!("[{log_prefix}] context window exceeded handling {req_type}: {err}");
                send(context_error.response(&req_id))?;
                continue;
            }
            eprintln!("[{log_prefix}] error handling {req_type}: {err:?}");
            send(terminal_error(&req_id, "internal_error", &err.to_string()))?;
        }
    }

    Ok(())
}

pub fn send_unsupported(req: &Request) -> Result<()> {
    send(json!({
        "id": req.id,
        "error": "unsupported_type",
        "reason": req.request_type,
    }))
}

/// Deterministic framed s16le PCM used by the contract stub.
pub fn stub_synthesis_chunks(text: &str) -> Vec<Vec<u8>> {
    const FRAMES_PER_CHUNK: usize = 480;
    let frames = (text.chars().count().max(1) * 240).max(FRAMES_PER_CHUNK + 1);
    let seed = text.bytes().fold(0_u16, |value, byte| {
        value.wrapping_mul(31).wrapping_add(byte as u16)
    });
    let pcm = (0..frames)
        .flat_map(|frame| {
            let sample = seed.wrapping_add((frame as u16).wrapping_mul(257)) as i16;
            sample.to_le_bytes()
        })
        .collect::<Vec<_>>();
    pcm.chunks(FRAMES_PER_CHUNK * size_of::<i16>())
        .map(<[u8]>::to_vec)
        .collect()
}

pub fn stub_value_for_schema(schema: &Value) -> Value {
    if let Some(first) = schema["enum"].as_array().and_then(|values| values.first()) {
        return first.clone();
    }
    match schema_type(schema) {
        Some("object") => {
            let props = schema
                .get("properties")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let required = schema
                .get("required")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_else(|| props.keys().cloned().collect());
            let mut out = serde_json::Map::new();
            for key in required {
                let prop_schema = props.get(&key).unwrap_or(&Value::Null);
                out.insert(key, stub_value_for_schema(prop_schema));
            }
            Value::Object(out)
        }
        Some("array") => json!([stub_value_for_schema(
            schema.get("items").unwrap_or(&Value::Null)
        )]),
        Some("integer" | "number") => {
            for key in ["minimum", "maximum"] {
                if let Some(bound) = schema[key].as_number() {
                    if schema_type(schema) == Some("number") || bound.as_i128().is_some() {
                        return Value::Number(bound.clone());
                    }
                    let value = bound.as_f64().unwrap();
                    let whole = if key == "minimum" {
                        value.ceil()
                    } else {
                        value.floor()
                    };
                    if let Some(number) = serde_json::Number::from_i128(whole as i128) {
                        return Value::Number(number);
                    }
                }
            }
            json!(0)
        }
        Some("boolean") => json!(true),
        Some("null") => Value::Null,
        _ => json!("stub"),
    }
}

fn schema_type(schema: &Value) -> Option<&str> {
    let type_value = schema.get("type")?;
    if let Some(type_name) = type_value.as_str() {
        return Some(type_name);
    }
    type_value
        .as_array()
        .and_then(|items| items.iter().find_map(Value::as_str))
}

pub fn select_tool_name(tools: Option<&[Value]>, prompt: Option<&str>) -> String {
    let Some(tools) = tools else {
        return "stub_tool".to_string();
    };
    let Some(first_tool) = tools.first() else {
        return "stub_tool".to_string();
    };

    let prompt = prompt.unwrap_or_default().to_lowercase();
    tools
        .iter()
        .find_map(|tool| {
            let name = tool.get("name").and_then(Value::as_str)?;
            if prompt.contains(&name.to_lowercase()) {
                Some(name.to_string())
            } else {
                None
            }
        })
        .or_else(|| {
            first_tool
                .get("name")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| "stub_tool".to_string())
}

pub fn field_as_string(value: &Value, key: &str) -> Option<String> {
    value.get(key).map(|item| {
        item.as_str()
            .map(str::to_string)
            .unwrap_or_else(|| item.to_string())
    })
}

pub fn first_json_value(raw: &str) -> std::result::Result<String, String> {
    let raw = raw.trim();
    let raw = raw
        .strip_prefix("```json")
        .or_else(|| raw.strip_prefix("```JSON"))
        .or_else(|| raw.strip_prefix("```"))
        .and_then(|value| value.strip_suffix("```"))
        .map(str::trim)
        .unwrap_or(raw);

    for (index, _) in raw.match_indices(['{', '[']) {
        let candidate = &raw[index..];
        let mut values = serde_json::Deserializer::from_str(candidate).into_iter::<Value>();
        match values.next() {
            Some(Ok(value)) => return serde_json::to_string(&value).map_err(|err| err.to_string()),
            Some(Err(_)) | None => continue,
        }
    }

    Err("model output did not contain a JSON object or array".to_string())
}

pub fn available_threads() -> i32 {
    std::thread::available_parallelism()
        .map(|value| value.get())
        .unwrap_or(4) as i32
}

pub fn default_threads_for_device(device: &str) -> i32 {
    let available = available_threads();
    if device == "cpu" {
        available
    } else {
        available.clamp(1, 4)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_request_receives_a_correlated_terminal_error() {
        let (client, server) = std::os::unix::net::UnixStream::pair().unwrap();
        std::io::Write::write_all(&mut &client, b"{oops\0").unwrap();
        for request in [
            json!({"id":"phrase","type":"synthesize","text":42}),
            json!({"type":"synthesize","text":42}),
            json!({"id":"next","type":"synthesize","text":"hello"}),
        ] {
            aileron_runtime_wire::call(&client, request, None).unwrap();
        }
        client.shutdown(std::net::Shutdown::Write).unwrap();
        assert_eq!(next_request(&server).unwrap().unwrap().id, "next");
        drop(server);
        for (id, code) in [
            ("unknown", "invalid_request"),
            ("phrase", "invalid_input"),
            ("unknown", "invalid_input"),
        ] {
            let event = aileron_runtime_wire::next_event(&client).unwrap();
            assert_eq!(event["id"], id);
            assert_eq!(event["error"], code);
            assert_eq!(event["done"], true);
        }
    }

    #[test]
    fn synthesis_request_fields_deserialize() {
        let request: Request = serde_json::from_value(json!({
            "id": "request-1",
            "type": "synthesize",
            "text": "Hello",
            "voice_id": "",
            "language_hint": "en",
            "execution_mode": "interactive"
        }))
        .unwrap();

        assert_eq!(request.text.as_deref(), Some("Hello"));
        assert_eq!(request.voice_id.as_deref(), Some(""));
    }

    #[test]
    fn stub_synthesis_is_deterministic_multichunk_framed_pcm() {
        let first = stub_synthesis_chunks("H");
        let second = stub_synthesis_chunks("H");

        assert_eq!(first, second);
        assert!(first.len() > 1);
        assert!(
            first
                .iter()
                .all(|chunk| !chunk.is_empty() && chunk.len() % 2 == 0)
        );
    }

    #[test]
    fn stub_preserves_numeric_bounds() {
        for (schema, expected) in [
            (
                json!({"type":"number","minimum":9007199254740993_u64}),
                json!(9007199254740993_u64),
            ),
            (
                json!({"type":"integer","minimum":9223372036854775808_u64}),
                json!(9223372036854775808_u64),
            ),
            (json!({"type":"integer","maximum":-1.1}), json!(-2)),
            (json!({"type":"boolean","enum":[false]}), json!(false)),
        ] {
            assert_eq!(stub_value_for_schema(&schema), expected);
        }
    }

    #[test]
    fn stub_value_satisfies_required_object_shape() {
        let schema = json!({
            "type": "object",
            "required": ["name", "count", "ok"],
            "properties": {
                "name": {"type": "string", "enum": ["demo"]},
                "count": {"type": "integer", "minimum": 3},
                "ok": {"type": "boolean"},
                "ignored": {"type": "string"}
            }
        });

        assert_eq!(
            stub_value_for_schema(&schema),
            json!({"name": "demo", "count": 3, "ok": true})
        );
    }

    #[test]
    fn select_tool_name_chooses_named_tool_from_multiple_tools() {
        let tools = vec![
            json!({"name": "weather_lookup"}),
            json!({"name": "calendar_search"}),
            json!({"name": "file_search"}),
        ];

        assert_eq!(
            select_tool_name(Some(&tools), Some("Use calendar_search for tomorrow")),
            "calendar_search"
        );
    }

    #[test]
    fn select_tool_name_falls_back_to_first_available_tool() {
        let tools = vec![
            json!({"name": "weather_lookup"}),
            json!({"name": "file_search"}),
        ];

        assert_eq!(
            select_tool_name(Some(&tools), Some("Pick the best available tool")),
            "weather_lookup"
        );
    }

    #[test]
    fn accelerator_thread_default_does_not_exceed_four() {
        assert!(default_threads_for_device("vulkan") <= 4);
        assert!(default_threads_for_device("cuda") <= 4);
        assert!(default_threads_for_device("rocm") <= 4);
        assert!(default_threads_for_device("vulkan") >= 1);
    }

    #[test]
    fn first_json_value_ignores_surrounding_text() {
        assert_eq!(
            first_json_value("Sure: {\"ok\":true} trailing text").unwrap(),
            "{\"ok\":true}"
        );
    }

    #[test]
    fn first_json_value_accepts_fenced_json() {
        assert_eq!(
            first_json_value("```json\n{\"ok\":true}\n```").unwrap(),
            "{\"ok\":true}"
        );
    }

    #[test]
    fn context_window_error_response_includes_budget_fields() {
        let response = ContextWindowExceeded::generation(4200, 512, 4096).response("req-1");

        assert_eq!(response["id"], "req-1");
        assert_eq!(response["error"], "context_window_exceeded");
        assert_eq!(response["prompt_tokens"], 4200);
        assert_eq!(response["max_tokens"], 512);
        assert_eq!(response["context_tokens"], 4096);
        assert_eq!(response["operation"], "generate");
        assert_eq!(response["done"], true);
    }
}
