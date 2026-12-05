# Use the Rust portal client

[`aileron-portal-client`](../crates/aileron-portal-client) lets a Tokio app ask
the desktop portal to run a task. It subscribes to signals before sending the
request and checks that each response belongs to your request and session.
Use it in the app that needs a model. You don't need to connect to the daemon.

## Add the crate

From your app's Cargo package, add the client from an Aileron checkout.
Replace `/path/to/aileron` with the checkout you used to build the portal:

```sh
cargo add --path /path/to/aileron/crates/aileron-portal-client
cargo add tokio --features macros,rt-multi-thread
cargo add anyhow serde_json
```

Before running the example, [start the daemon and patched portal](development.md)
and assign a profile to `language.summarize` in the manager. For a Flatpak,
declare the [Language1 entitlement](app-developer-guide.md#connect-to-the-portal).
The user still decides whether your app can generate text.

## Stream a summary

Put this in `src/main.rs`. It asks for a summary of one repair note and
prints the answer. Loading messages and reasoning are separate events;
neither belongs in the summary.

```rust
use aileron_portal_client::{Client, ModelPortal, Options, TextEvent};
use anyhow::{Result, ensure};

#[tokio::main]
async fn main() -> Result<()> {
    let client = Client::connect().await?;
    let portal = ModelPortal::Language;
    let task = "language.summarize";
    let availability = client.get_use_case_availability(portal, task).await?;
    ensure!(availability.is_available, "{}", availability.reason);

    let session = client.create_session(portal, "", task, "Summarize in one sentence.").await?;
    let input = serde_json::json!([{
        "type": "input_text",
        "text": "The belt slipped. We put the washer back under the pulley and tested the player."
    }]);
    session.respond(&input.to_string(), &[], Options::new(), |event| {
        if let TextEvent::Token { text, .. } = event {
            print!("{text}");
        }
        Ok(())
    }).await?;
    println!();
    session.close().await
}
```

For a native desktop app, register your installed desktop entry's app ID with
`client.register_host_app(app_id).await` after connecting, before checking
availability. Flatpak supplies the sandboxed app's identity. See how
[Aileron Demo connects](../crates/aileron-demo/src/app.rs).

## Cancel a request or handle an error

<figure class="session-timeline" id="one-session-two-requests">
  <div class="session-span"><strong>One open session</strong>
    <ol>
      <li><strong>First summary</strong><span>Tokens arrive. The user presses Stop.</span><small>Drop the request future.</small></li>
      <li><strong>Next summary</strong><span>The user selects another article.</span><small>Call <code>respond</code> on the same session.</small></li>
    </ol>
  </div>
  <figcaption>Close the session after the last request. Stopping the first summary does not require opening another session.</figcaption>
</figure>

Drop the in-flight request future to cancel that request. Keep the session if
the user wants to try again. When the task is finished, `session.close().await`
waits for the portal to acknowledge closure. Dropping the session without
calling `close` schedules best-effort cleanup.

If the portal returns an unsuccessful request response, use
`error.downcast_ref::<aileron_portal_client::PortalError>()` on the `anyhow`
error to read its `code`, optional `error_name` and optional `message`.
See [how to handle unavailable models](app-developer-guide.md#handling-unavailable-models)
for the user-facing actions.

For the API reference matching your checkout, run
`cargo doc --locked -p aileron-portal-client --no-deps --open` from the Aileron
repository root. `Session` lists the methods for text, embeddings, speech and vision.
