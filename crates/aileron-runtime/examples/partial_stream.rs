use aileron_runtime::{send, serve_requests};
use serde_json::json;
use std::{thread, time::Duration};

fn main() -> anyhow::Result<()> {
    serve_requests("partial-stream", |request| {
        if request
            .tools
            .as_ref()
            .is_some_and(|tools| !tools.is_empty())
        {
            let prompt = request.prompt.as_deref().unwrap_or_default();
            let result = request
                .tool_results
                .as_deref()
                .and_then(|results| results.first());
            if prompt.contains("Question: Answer directly") {
                return send(
                    json!({"id":request.id,"snapshot":r#"{"answer":"No check needed."}"#,"done":true}),
                );
            }
            if result.is_none() || prompt.contains("Question: Repeat") {
                if prompt.contains("Question: Batch") {
                    return send(json!({"id":request.id,"tool_calls":[
                        {"id":"a","name":"read_selected_journal","arguments_json":"{}"},
                        {"id":"b","name":"shell","arguments_json":"{}"}
                    ],"done":true}));
                }
                let arguments = if prompt.contains("Question: Expand") {
                    r#"{"target":"remote","boot":-1,"command":"sh"}"#
                } else {
                    "{}"
                };
                let name = if prompt.contains("Question: Unknown") {
                    "shell"
                } else {
                    "read_selected_journal"
                };
                let id = if result.is_some() { "second" } else { "first" };
                return send(
                    json!({"id":request.id,"tool_calls":[{"id":id,"name":name,"arguments_json":arguments}],"done":true}),
                );
            }
            if prompt.contains("Question: Stop") {
                send(json!({"id":request.id,"snapshot":r#"{"answer":"partial\u001b[31m"}"#}))?;
                send(json!({"id":request.id,"snapshot":r#"{"answer":"partial\u001b[31m..."}"#}))?;
                thread::sleep(Duration::from_secs(10));
                return send(
                    json!({"id":request.id,"snapshot":r#"{"answer":"partial\u001b[31m...late"}"#,"done":true}),
                );
            }
            let snapshot = json!({"answer":format!("Received {}", json!(request.tool_results))});
            return send(json!({"id":request.id,"snapshot":snapshot.to_string(),"done":true}));
        }
        for token in ["partial\x1b", "[31m\n"] {
            send(json!({"id": request.id, "token": token}))?;
        }
        thread::sleep(Duration::from_secs(10));
        send(json!({"id": request.id, "token": "late", "done": true}))
    })
}
