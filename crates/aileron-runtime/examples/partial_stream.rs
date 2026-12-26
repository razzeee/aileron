use aileron_runtime::{send, serve_requests};
use serde_json::json;
use std::{thread, time::Duration};

fn main() -> anyhow::Result<()> {
    serve_requests("partial-stream", |request| {
        for token in ["partial\x1b", "[31m\n"] {
            send(json!({"id": request.id, "token": token}))?;
        }
        thread::sleep(Duration::from_secs(10));
        send(json!({"id": request.id, "token": "late", "done": true}))
    })
}
