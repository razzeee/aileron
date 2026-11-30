//! Count the initial chat request without generating a completion.
use anyhow::{Context, Result};
use serde_json::{Value, json};

use super::transport::Transport;

pub(super) fn measure(transport: &Transport, mut body: Value, props: &Value) -> Result<Value> {
    let capacity = props["default_generation_settings"]["n_ctx"]
        .as_i64()
        .filter(|n| *n > 0)
        .context("server omitted a valid context capacity")?;
    if body["tools"]
        .as_array()
        .is_some_and(|tools| !tools.is_empty())
    {
        // Only the first pass is knowable before generation.
        super::tools::prepare_tool_selection(&mut body);
    }
    let response = transport.post_json("/v1/chat/completions/input_tokens", &body)?;
    let input_tokens = response["input_tokens"]
        .as_i64()
        .filter(|n| *n >= 0)
        .context("server omitted a valid input token count")?;
    Ok(
        json!({"input_tokens":input_tokens, "context_window_tokens":capacity,
        "requested_output_tokens":body["max_tokens"], "measurement_kind":"exact"}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Read, Write},
        os::unix::net::UnixListener,
        thread,
    };

    #[test]
    fn counts_first_pass_with_template_options_and_image_parts_intact() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("server.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let transport = Transport::new(&path).unwrap();
        let props = json!({"default_generation_settings":{"n_ctx":4096}});
        let mut body = json!({
            "messages":[{"role":"user","content":[{"type":"text","text":"Describe this"},
                {"type":"image_url","image_url":{"url":"data:image/png;base64,iVBORw0KGgo="}}]}],
            "max_tokens":128, "stream":true, "chat_template_kwargs":{"enable_thinking":false},
            "response_format":{"type":"json_schema","json_schema":{"schema":{"type":"object"}}}
        });
        let schema_body = body.clone();
        let without_tools = schema_body.clone();
        body["tools"] = json!([{"type":"function","function":{"name":"lookup"}}]);
        let mut selection_body = body.clone();
        selection_body
            .as_object_mut()
            .unwrap()
            .remove("response_format");
        let worker = thread::spawn(move || {
            for (expected, response) in [
                (schema_body, json!({"input_tokens":42})),
                (selection_body.clone(), json!({"input_tokens":53})),
                (selection_body, json!({"input_tokens":-1})),
            ] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(&stream);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                assert_eq!(line, "POST /v1/chat/completions/input_tokens HTTP/1.1\r\n");
                let mut length = 0;
                loop {
                    line.clear();
                    assert!(reader.read_line(&mut line).unwrap() > 0);
                    if line == "\r\n" {
                        break;
                    }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap();
                    }
                }
                let mut bytes = vec![0; length];
                reader.read_exact(&mut bytes).unwrap();
                assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), expected);
                let response = response.to_string();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{response}",
                    response.len()
                )
                .unwrap();
            }
        });
        for (request, expected) in [(without_tools, 42), (body.clone(), 53)] {
            assert_eq!(
                measure(&transport, request, &props).unwrap(),
                json!({"input_tokens":expected,"context_window_tokens":4096,
                    "requested_output_tokens":128,"measurement_kind":"exact"})
            );
        }
        assert!(measure(&transport, body.clone(), &props).is_err());
        worker.join().unwrap();
        assert_eq!(
            measure(&transport, body, &Value::Null)
                .unwrap_err()
                .to_string(),
            "server omitted a valid context capacity"
        );
    }
}
