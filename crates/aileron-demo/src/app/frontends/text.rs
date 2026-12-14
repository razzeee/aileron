use super::super::{
    DemoEvent, DemoMode, classify_text, extract_guided, fetch_article_text, friendly_error,
    respond_text_task, summarize_streaming,
};
use gtk4::{Align, Box, Button, Entry, Label, Orientation, Spinner, TextBuffer};
use libadwaita::prelude::*;
use libadwaita::{ComboRow, PreferencesGroup};
use std::cell::RefCell;
use std::rc::Rc;

pub(crate) fn build_page() -> gtk4::Widget {
    let workspace = super::workspace(
        "Work With a Passage",
        "Try the field note below, paste your own text, or import an article.",
    );
    let columns = Box::new(Orientation::Horizontal, 24);
    columns.set_homogeneous(true);
    workspace.append(&columns);
    let text_box = Box::new(Orientation::Vertical, 12);
    let response = Box::new(Orientation::Vertical, 12);
    columns.append(&text_box);
    columns.append(&response);
    let stacked = libadwaita::Breakpoint::new(
        libadwaita::BreakpointCondition::parse("max-width: 800sp").unwrap(),
    );
    stacked.add_setter(
        &columns,
        "orientation",
        Some(&Orientation::Vertical.to_value()),
    );
    stacked.add_setter(&columns, "homogeneous", Some(&false.to_value()));
    let source_buffer = TextBuffer::new(None);
    source_buffer.set_text("At dawn, volunteers counted swifts over the old station. They spotted 34 birds in twenty minutes, twice as many as last week. Most circled the east roof before flying towards the river. The group will return on Friday to check whether the new nesting boxes are in use.");
    let source = super::editor("Source text", &source_buffer, true, 110);
    let source_scroll = source.last_child().unwrap();
    source_scroll.set_vexpand(true);
    stacked.add_setter(&source_scroll, "vexpand", Some(&false.to_value()));
    text_box.append(&source);

    let url_entry = Entry::builder()
        .placeholder_text("https://example.com/article")
        .hexpand(true)
        .build();
    url_entry.update_property(&[gtk4::accessible::Property::Label("Article URL")]);
    let fetch_button = Button::with_label("Fetch");
    fetch_button.set_sensitive(false);
    url_entry.connect_changed(glib::clone!(
        #[weak]
        fetch_button,
        move |entry| {
            fetch_button.set_sensitive(!entry.text().trim().is_empty());
        }
    ));
    url_entry.connect_activate(glib::clone!(
        #[weak]
        fetch_button,
        move |_| {
            if fetch_button.is_sensitive() {
                fetch_button.emit_clicked();
            }
        }
    ));
    let url_row = Box::new(Orientation::Horizontal, 8);
    url_row.append(&url_entry);
    url_row.append(&fetch_button);
    let import = Box::new(Orientation::Vertical, 6);
    let fetch_error = Label::builder()
        .xalign(0.0)
        .wrap(true)
        .visible(false)
        .build();
    import.append(&url_row);
    import.append(&fetch_error);
    text_box.append(
        &gtk4::Expander::builder()
            .label("Import From a URL")
            .child(&import)
            .build(),
    );

    let options = PreferencesGroup::new();
    let mode_dropdown = ComboRow::builder()
        .title("Task")
        .model(&gtk4::StringList::new(&DemoMode::labels()))
        .selected(DemoMode::Summarize.index())
        .build();
    options.add(&mode_dropdown);
    let target_language = libadwaita::EntryRow::builder()
        .title("Translate into")
        .text("Spanish")
        .visible(false)
        .build();
    options.add(&target_language);

    text_box.append(&options);
    let language_error = Label::builder()
        .label("Enter the language to translate the passage into.")
        .xalign(0.0)
        .wrap(true)
        .visible(false)
        .css_classes(["error"])
        .build();
    text_box.append(&language_error);
    target_language.connect_changed(glib::clone!(
        #[weak]
        language_error,
        move |_| language_error.set_visible(false)
    ));

    let action_row = Box::new(Orientation::Horizontal, 8);
    let summarize_button = Button::builder()
        .label("Summarize")
        .css_classes(["suggested-action", "pill"])
        .build();
    let cancel_button = Button::with_label("Cancel");
    cancel_button.set_sensitive(false);
    cancel_button
        .bind_property("sensitive", &cancel_button, "visible")
        .sync_create()
        .build();
    action_row.append(&summarize_button);
    action_row.append(&cancel_button);
    text_box.append(&action_row);
    for settings in [options.upcast_ref::<gtk4::Widget>(), import.upcast_ref()] {
        summarize_button
            .bind_property("sensitive", settings, "sensitive")
            .sync_create()
            .build();
    }

    let active_cancel = Rc::new(RefCell::new(None::<tokio::sync::oneshot::Sender<()>>));

    {
        let summarize_button = summarize_button.clone();
        let target_language = target_language.clone();
        let language_error = language_error.clone();
        mode_dropdown.connect_selected_notify(move |dropdown| {
            let mode = DemoMode::from_index(dropdown.selected(), &target_language.text())
                .unwrap_or(DemoMode::Summarize);
            summarize_button.set_label(mode.ready_label());
            target_language.set_visible(matches!(mode, DemoMode::Translate(_)));
            language_error.set_visible(false);
        });
    }

    let output_buffer = TextBuffer::new(None);
    let status_row = Box::new(Orientation::Horizontal, 12);
    status_row.add_css_class("card");
    status_row.set_margin_bottom(8);
    status_row.set_margin_top(4);
    status_row.set_margin_start(0);
    status_row.set_margin_end(0);
    status_row.set_height_request(72);

    let status_spinner = Spinner::new();
    status_spinner.set_spinning(false);
    status_spinner.set_margin_start(14);
    status_spinner.set_valign(Align::Center);
    status_row.append(&status_spinner);

    let status_text = Box::new(Orientation::Vertical, 2);
    status_text.set_valign(Align::Center);
    status_text.set_margin_top(10);
    status_text.set_margin_bottom(10);
    status_text.set_margin_end(14);
    let status_title = Label::builder()
        .label("Ready")
        .xalign(0.0)
        .css_classes(vec!["heading"])
        .build();
    let status_detail = Label::builder()
        .label("Paste text, then run a local Language task.")
        .xalign(0.0)
        .wrap(true)
        .build();
    status_text.append(&status_title);
    status_text.append(&status_detail);
    status_row.append(&status_text);

    {
        let active_cancel = Rc::clone(&active_cancel);
        let status_title = status_title.clone();
        let status_detail = status_detail.clone();
        cancel_button.connect_clicked(move |button| {
            if let Some(cancel) = active_cancel.borrow_mut().take() {
                let _ = cancel.send(());
                status_title.set_text("Cancelling");
                status_detail.set_text("Stopping summary generation…");
                button.set_sensitive(false);
            }
        });
    }

    status_row.set_visible(false);
    let result = gtk4::Overlay::new();
    let result_editor = super::editor("Result", &output_buffer, false, 220);
    let result_scroll = result_editor.last_child().unwrap();
    result_scroll.set_vexpand(true);
    stacked.add_setter(&result_scroll, "vexpand", Some(&false.to_value()));
    result.set_child(Some(&result_editor));
    let hint = Label::builder()
        .label("Run a task to see its result here.")
        .css_classes(["dim-label"])
        .can_target(false)
        .build();
    result.add_overlay(&hint);
    output_buffer.connect_changed(move |buffer| hint.set_visible(buffer.char_count() == 0));
    response.append(&result);
    response.append(&status_row);

    {
        let url_entry = url_entry.clone();
        let source_buffer = source_buffer.clone();
        let summarize_button = summarize_button.downgrade();
        fetch_button.connect_clicked(move |button| {
            let url = url_entry.text().trim().to_string();
            if url.is_empty() {
                url_entry.grab_focus();
                return;
            }
            let Some(summarize_button) = summarize_button.upgrade() else {
                return;
            };
            summarize_button.set_sensitive(false);
            button.set_label("Fetching…");
            let button = button.clone();
            source.set_sensitive(false);
            let source = source.clone();
            fetch_error.set_visible(false);
            let fetch_error = fetch_error.clone();
            let source_buffer = source_buffer.clone();
            glib::spawn_future_local(async move {
                let result: Result<String, String> = gio::spawn_blocking(move || {
                    fetch_article_text(&url).map_err(|e| e.to_string())
                })
                .await
                .unwrap_or_else(|e| Err(format!("thread panic: {e:?}")));

                match result {
                    Ok(text) => source_buffer.set_text(&text),
                    Err(e) => {
                        fetch_error.set_text(&format!("Could not import the article: {e}"));
                        fetch_error.set_visible(true);
                    }
                }
                source.set_sensitive(true);
                button.set_label("Fetch");
                summarize_button.set_sensitive(true);
            });
        });
    }

    {
        let source_buffer = source_buffer.clone();
        let output_buffer = output_buffer.clone();
        let summarize_button_for_click = summarize_button.clone();
        let status_spinner = status_spinner.clone();
        let status_title = status_title.clone();
        let status_detail = status_detail.clone();
        let mode_dropdown = mode_dropdown.clone();
        let active_cancel = Rc::clone(&active_cancel);
        let cancel_button_for_click = cancel_button.clone();
        summarize_button.connect_clicked(move |_| {
            let (start, end) = source_buffer.bounds();
            let text = source_buffer.text(&start, &end, false).to_string();
            if text.trim().is_empty() {
                status_row.set_visible(true);
                status_title.set_text("Source text is empty");
                status_detail.set_text("Enter a passage or import an article to run this task.");
                return;
            }
            let mode = DemoMode::from_index(mode_dropdown.selected(), &target_language.text())
                .unwrap_or(DemoMode::Summarize);
            if matches!(&mode, DemoMode::Translate(language) if language.is_empty()) {
                status_row.set_visible(false);
                language_error.set_visible(true);
                target_language.grab_focus();
                return;
            }
            output_buffer.set_text("");
            status_row.set_visible(true);
            summarize_button_for_click.set_sensitive(false);
            summarize_button_for_click.set_label(mode.busy_label());
            status_spinner.start();
            status_title.set_text(mode.initial_title());
            status_detail.set_text(mode.initial_detail());
            let (cancel_tx, cancel) = tokio::sync::oneshot::channel();
            *active_cancel.borrow_mut() = Some(cancel_tx);
            cancel_button_for_click.set_sensitive(matches!(mode, DemoMode::Summarize));

            let (tx, rx) = std::sync::mpsc::channel::<DemoEvent>();

            let output_buffer_clone = output_buffer.clone();
            let summarize_button = summarize_button_for_click.clone();
            let status_spinner = status_spinner.clone();
            let status_title = status_title.clone();
            let status_detail = status_detail.clone();
            let active_cancel_for_poll = Rc::clone(&active_cancel);
            let cancel_button = cancel_button_for_click.clone();
            let mut saw_token = false;
            let request = mode.clone();
            glib::timeout_add_local(std::time::Duration::from_millis(16), move || {
                loop {
                    match rx.try_recv() {
                        Ok(DemoEvent::Phase(phase)) => {
                            status_title.set_text(phase.title());
                            status_detail.set_text(phase.detail());
                            if phase.is_active() {
                                status_spinner.start();
                            } else {
                                status_spinner.stop();
                            }
                        }
                        Ok(DemoEvent::Status(message)) => {
                            status_title.set_text("Loading model");
                            status_detail.set_text(&message);
                        }
                        Ok(DemoEvent::Token(token)) => {
                            if !saw_token {
                                saw_token = true;
                                status_title.set_text("Streaming response");
                                status_detail.set_text("Appending tokens as they arrive.");
                            }
                            output_buffer_clone.insert(&mut output_buffer_clone.end_iter(), &token);
                        }
                        Ok(DemoEvent::Json(content)) => {
                            if !saw_token {
                                saw_token = true;
                                status_title.set_text("Streaming guided JSON");
                                status_detail
                                    .set_text("Rendering guided snapshots as they arrive.");
                            }
                            output_buffer_clone.set_text(&content);
                        }
                        Ok(DemoEvent::Text(content)) => {
                            saw_token = true;
                            status_title.set_text("Response received");
                            status_detail.set_text("The local model returned a complete response.");
                            output_buffer_clone.set_text(&content);
                        }
                        Ok(DemoEvent::Error(message)) => {
                            status_spinner.stop();
                            status_title.set_text("Task failed");
                            status_detail.set_text(&message);
                            summarize_button.set_sensitive(true);
                            summarize_button.set_label(mode.ready_label());
                            cancel_button.set_sensitive(false);
                            active_cancel_for_poll.borrow_mut().take();
                            return glib::ControlFlow::Break;
                        }
                        Ok(DemoEvent::Done) => {
                            status_spinner.stop();
                            if !saw_token && matches!(mode, DemoMode::Summarize) {
                                status_title.set_text("Task failed");
                                status_detail.set_text(
                                    "The local model completed without returning any text.",
                                );
                                summarize_button.set_sensitive(true);
                                summarize_button.set_label(mode.ready_label());
                                cancel_button.set_sensitive(false);
                                active_cancel_for_poll.borrow_mut().take();
                                return glib::ControlFlow::Break;
                            }
                            status_title.set_text(mode.complete_title());
                            status_detail.set_text(mode.complete_detail());
                            summarize_button.set_sensitive(true);
                            summarize_button.set_label(mode.ready_label());
                            cancel_button.set_sensitive(false);
                            active_cancel_for_poll.borrow_mut().take();
                            return glib::ControlFlow::Break;
                        }
                        Err(std::sync::mpsc::TryRecvError::Empty) => break,
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                            status_spinner.stop();
                            status_title.set_text("Summary interrupted");
                            status_detail
                                .set_text("The model response channel closed unexpectedly.");
                            summarize_button.set_sensitive(true);
                            summarize_button.set_label(mode.ready_label());
                            cancel_button.set_sensitive(false);
                            active_cancel_for_poll.borrow_mut().take();
                            return glib::ControlFlow::Break;
                        }
                    }
                }
                glib::ControlFlow::Continue
            });

            let error_tx = tx.clone();
            std::thread::spawn(move || {
                let result = match request {
                    DemoMode::Summarize => summarize_streaming(&text, tx, cancel),
                    DemoMode::Extract => extract_guided(&text, tx),
                    DemoMode::Classify => classify_text(&text, tx),
                    DemoMode::Translate(_) | DemoMode::Rephrase | DemoMode::Analyze => {
                        respond_text_task(request, &text, tx)
                    }
                };
                if let Err(e) = result {
                    eprintln!("[aileron-demo] text task error: {e}");
                    let _ = error_tx.send(DemoEvent::Error(friendly_error(&e)));
                }
            });
        });
    }
    super::responsive_workspace(&workspace, stacked)
}
