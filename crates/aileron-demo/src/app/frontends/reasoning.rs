use super::super::{
    execution_options, friendly_error, portal_client, string_option_value, text_shorthand_json,
};
use aileron_portal_client::{ModelPortal, Session, TextEvent};
use gtk4::prelude::*;
use gtk4::{
    Box, Button, CheckButton, DropDown, Label, Orientation, ScrolledWindow, SpinButton, StringList,
    StringObject, TextBuffer, TextView,
};
use std::sync::{Arc, Mutex, mpsc};

#[derive(Default)]
struct State {
    session: Option<Arc<Session>>,
    cancel: Option<tokio::sync::watch::Sender<bool>>,
}

enum Event {
    Capabilities(Vec<String>, Vec<String>, bool),
    Reasoning(String),
    Answer(String),
    Finished(String),
    Error(String),
}

fn begin_operation(state: &Arc<Mutex<State>>) -> tokio::sync::watch::Receiver<bool> {
    let (cancel, receiver) = tokio::sync::watch::channel(false);
    state.lock().unwrap().cancel = Some(cancel);
    receiver
}

async fn run_operation(
    state: Arc<Mutex<State>>,
    tx: mpsc::Sender<Event>,
    mut cancelled: tokio::sync::watch::Receiver<bool>,
    discard_session_on_error: bool,
    operation: impl std::future::Future<Output = anyhow::Result<Event>>,
) {
    let result = tokio::select! {
        biased;
        _ = cancelled.wait_for(|cancelled| *cancelled) => Err(anyhow::anyhow!("Request cancelled")),
        result = operation => result,
    };
    {
        let mut state = state.lock().unwrap();
        state.cancel = None;
        if result.is_err() && discard_session_on_error {
            state.session.take();
        }
    }
    let _ = tx.send(result.unwrap_or_else(|error| Event::Error(friendly_error(&error))));
}

async fn discover(state: &Arc<Mutex<State>>) -> anyhow::Result<Event> {
    let client = relm4::spawn_blocking(portal_client).await??;
    anyhow::ensure!(
        client.version(ModelPortal::Language).await? >= 1,
        "The Language portal needs version 1 for reasoning controls."
    );
    state.lock().unwrap().session.take();
    let session = client
        .create_session(
            ModelPortal::Language,
            "",
            "language.analyze",
            "Answer clearly and accurately.",
        )
        .await?;
    let capabilities = session.reasoning_capabilities().await?;
    state.lock().unwrap().session = Some(Arc::new(session));
    Ok(Event::Capabilities(
        capabilities.thinking_modes,
        capabilities.reasoning_efforts,
        capabilities.reasoning_output,
    ))
}

async fn generate(
    state: &Arc<Mutex<State>>,
    prompt: String,
    thinking: Option<String>,
    effort: Option<String>,
    include: bool,
    budget: i64,
    tx: &mpsc::Sender<Event>,
) -> anyhow::Result<Event> {
    let session = state
        .lock()
        .unwrap()
        .session
        .clone()
        .ok_or_else(|| anyhow::anyhow!("Load capabilities first"))?;
    let mut options = execution_options();
    options.insert("maximum_response_tokens".into(), budget.into());
    options.insert("include_reasoning".into(), include.into());
    if let Some(mode) = thinking {
        options.insert("thinking".into(), string_option_value(&mode));
    }
    if let Some(effort) = effort {
        options.insert("reasoning_effort".into(), string_option_value(&effort));
    }
    let values = session
        .respond(&text_shorthand_json(&prompt), &[], options, |event| {
            match event {
                TextEvent::Token { text, .. } => tx.send(Event::Answer(text))?,
                TextEvent::Reasoning(text) => tx.send(Event::Reasoning(text))?,
                TextEvent::Loading(_) => {}
            }
            Ok(())
        })
        .await?;
    let reason = values
        .get("finish_reason")
        .and_then(|v| <&str>::try_from(v).ok())
        .unwrap_or("completed");
    Ok(Event::Finished(format!(
        "Finish: {reason}. Usage: {:?}",
        values.get("usage")
    )))
}

fn selection(dropdown: &DropDown) -> Option<String> {
    if dropdown.selected() == 0 {
        return None;
    }
    dropdown
        .selected_item()
        .and_downcast::<StringObject>()
        .map(|item| item.string().to_string())
}

pub(crate) fn build_page() -> gtk4::Widget {
    let root = Box::new(Orientation::Vertical, 12);
    for setter in [
        Box::set_margin_top,
        Box::set_margin_bottom,
        Box::set_margin_start,
        Box::set_margin_end,
    ] {
        setter(&root, 12);
    }
    let load = Button::with_label("Load model capabilities");
    let modes = DropDown::from_strings(&["Default"]);
    let efforts = DropDown::from_strings(&["Default"]);
    modes.set_sensitive(false);
    efforts.set_sensitive(false);
    let include = CheckButton::with_label("Show reasoning separately");
    include.set_sensitive(false);
    let budget = SpinButton::with_range(1.0, 32768.0, 128.0);
    budget.set_value(2048.0);
    let status = Label::builder()
        .label("Load capabilities for the assigned language.analyze model.")
        .wrap(true)
        .xalign(0.0)
        .build();
    root.append(&load);
    root.append(&status);
    for (label, widget) in [
        ("Thinking", modes.clone().upcast::<gtk4::Widget>()),
        ("Effort", efforts.clone().upcast()),
        ("Total output tokens", budget.clone().upcast()),
    ] {
        let row = Box::new(Orientation::Horizontal, 8);
        row.append(&Label::new(Some(label)));
        row.append(&widget);
        root.append(&row);
    }
    root.append(&include);
    root.append(
        &Label::builder()
            .label("The token budget includes both reasoning and the answer.")
            .xalign(0.0)
            .build(),
    );
    let input = TextBuffer::new(None);
    input.set_text("Explain how you would check whether a proposed solution is correct.");
    let reasoning = TextBuffer::new(None);
    let answer = TextBuffer::new(None);
    for (label, buffer, editable) in [
        ("Prompt", &input, true),
        ("Reasoning", &reasoning, false),
        ("Answer", &answer, false),
    ] {
        root.append(&Label::builder().label(label).xalign(0.0).build());
        let view = TextView::builder()
            .buffer(buffer)
            .editable(editable)
            .wrap_mode(gtk4::WrapMode::WordChar)
            .build();
        root.append(
            &ScrolledWindow::builder()
                .child(&view)
                .min_content_height(120)
                .vexpand(true)
                .build(),
        );
    }
    let row = Box::new(Orientation::Horizontal, 8);
    let run = Button::with_label("Run");
    run.set_sensitive(false);
    let cancel = Button::with_label("Cancel");
    cancel.set_sensitive(false);
    row.append(&run);
    row.append(&cancel);
    root.append(&row);
    let state = Arc::new(Mutex::new(State::default()));
    let (tx, rx) = mpsc::channel();
    {
        let state = state.clone();
        let tx = tx.clone();
        let cancel = cancel.clone();
        let run = run.clone();
        let status = status.clone();
        load.connect_clicked(move |button| {
            button.set_sensitive(false);
            run.set_sensitive(false);
            cancel.set_sensitive(true);
            status.set_text("Preparing model and checking capabilities…");
            let cancelled = begin_operation(&state);
            let state = state.clone();
            let tx = tx.clone();
            relm4::spawn(async move {
                run_operation(state.clone(), tx, cancelled, true, discover(&state)).await;
            });
        });
    }
    {
        let state = state.clone();
        let tx = tx.clone();
        let load = load.clone();
        let cancel = cancel.clone();
        let status = status.clone();
        let modes = modes.clone();
        let efforts = efforts.clone();
        let include = include.clone();
        let reasoning = reasoning.clone();
        let answer = answer.clone();
        run.connect_clicked(move |button| {
            let prompt = input
                .text(&input.start_iter(), &input.end_iter(), false)
                .to_string();
            if prompt.trim().is_empty() {
                return;
            }
            let thinking = selection(&modes);
            let effort = if thinking.as_deref() == Some("off") {
                None
            } else {
                selection(&efforts)
            };
            let show = include.is_active();
            let tokens = budget.value_as_int() as i64;
            reasoning.set_text("");
            answer.set_text("");
            button.set_sensitive(false);
            load.set_sensitive(false);
            cancel.set_sensitive(true);
            status.set_text("Generating…");
            let cancelled = begin_operation(&state);
            let state = state.clone();
            let tx = tx.clone();
            relm4::spawn(async move {
                run_operation(
                    state.clone(),
                    tx.clone(),
                    cancelled,
                    false,
                    generate(&state, prompt, thinking, effort, show, tokens, &tx),
                )
                .await;
            });
        });
    }
    {
        let state = state.clone();
        cancel.connect_clicked(move |button| {
            button.set_sensitive(false);
            if let Some(cancel) = &state.lock().unwrap().cancel {
                cancel.send_replace(true);
            }
        });
    }
    {
        let state = state.clone();
        root.connect_unrealize(move |_| {
            if let Some(cancel) = &state.lock().unwrap().cancel {
                cancel.send_replace(true);
            }
            state.lock().unwrap().session.take();
        });
    }
    let root_weak = root.downgrade();
    glib::timeout_add_local(std::time::Duration::from_millis(16), move || {
        if root_weak.upgrade().is_none() {
            return glib::ControlFlow::Break;
        }
        while let Ok(event) = rx.try_recv() {
            match event {
                Event::Capabilities(thinking, levels, output) => {
                    let names = std::iter::once("Default".to_string())
                        .chain(thinking)
                        .collect::<Vec<_>>();
                    modes.set_model(Some(&StringList::new(
                        &names.iter().map(String::as_str).collect::<Vec<_>>(),
                    )));
                    modes.set_selected(0);
                    modes.set_sensitive(names.len() > 1);
                    let names = std::iter::once("Default".to_string())
                        .chain(levels)
                        .collect::<Vec<_>>();
                    efforts.set_model(Some(&StringList::new(
                        &names.iter().map(String::as_str).collect::<Vec<_>>(),
                    )));
                    efforts.set_selected(0);
                    efforts.set_sensitive(names.len() > 1);
                    include.set_sensitive(output);
                    include.set_active(output);
                    status.set_text("Capabilities loaded. Only advertised controls are enabled.");
                    load.set_sensitive(true);
                    run.set_sensitive(true);
                    cancel.set_sensitive(false);
                }
                Event::Reasoning(text) => reasoning.insert(&mut reasoning.end_iter(), &text),
                Event::Answer(text) => answer.insert(&mut answer.end_iter(), &text),
                Event::Finished(message) | Event::Error(message) => {
                    status.set_text(&message);
                    load.set_sensitive(true);
                    run.set_sensitive(state.lock().unwrap().session.is_some());
                    cancel.set_sensitive(false);
                }
            }
        }
        glib::ControlFlow::Continue
    });
    super::scrollable_page(&root)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancellation_finishes_without_a_portal_response_and_allows_another_request() {
        let state = Arc::new(Mutex::new(State::default()));
        let cancelled = begin_operation(&state);
        let (tx, rx) = mpsc::channel();
        let (response, mut responses) = tokio::sync::mpsc::channel::<Event>(1);
        let started = Arc::new(tokio::sync::Notify::new());
        let waiting = started.clone();
        let worker = tokio::spawn(run_operation(
            state.clone(),
            tx.clone(),
            cancelled,
            false,
            async move {
                waiting.notify_one();
                // A portal that unexports a closed request never sends Response.
                Ok(responses.recv().await.unwrap())
            },
        ));
        started.notified().await;
        state
            .lock()
            .unwrap()
            .cancel
            .as_ref()
            .unwrap()
            .send_replace(true);
        tokio::time::timeout(std::time::Duration::from_secs(1), worker)
            .await
            .unwrap()
            .unwrap();
        assert!(
            response.is_closed(),
            "cancelled signal listener must be dropped"
        );
        assert!(
            matches!(rx.try_recv().unwrap(), Event::Error(message) if message.contains("cancelled"))
        );
        assert!(state.lock().unwrap().cancel.is_none());

        let next = begin_operation(&state);
        run_operation(state, tx, next, false, async {
            Ok(Event::Finished("next".into()))
        })
        .await;
        assert!(matches!(rx.try_recv().unwrap(), Event::Finished(message) if message == "next"));
    }

    #[tokio::test]
    async fn cancellation_before_request_publication_does_not_start_the_request() {
        let state = Arc::new(Mutex::new(State::default()));
        let cancelled = begin_operation(&state);
        state
            .lock()
            .unwrap()
            .cancel
            .as_ref()
            .unwrap()
            .send_replace(true);
        let (tx, rx) = mpsc::channel();
        run_operation(state, tx, cancelled, true, async {
            panic!("cancelled request was started")
        })
        .await;
        assert!(
            matches!(rx.try_recv().unwrap(), Event::Error(message) if message.contains("cancelled"))
        );
    }
}
