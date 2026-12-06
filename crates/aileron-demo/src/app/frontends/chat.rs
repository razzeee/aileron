use super::super::{
    ChatAction, ChatEvent, ChatMessage, ChatRecovery, chat_compaction::Summary, friendly_error,
    guided_chat_turn,
};
use gtk4::prelude::*;
use gtk4::{
    Align, Box, Button, CssProvider, Entry, FileDialog, Label, Orientation, ScrolledWindow, Spinner,
};
use libadwaita::prelude::{AdwDialogExt, AlertDialogExt};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

pub(crate) fn build_page() -> gtk4::Widget {
    install_chat_css();

    let vbox = Box::new(Orientation::Vertical, 12);
    vbox.set_margin_top(12);
    vbox.set_margin_bottom(12);
    vbox.set_margin_start(12);
    vbox.set_margin_end(12);

    let status_row = Box::new(Orientation::Horizontal, 12);
    status_row.add_css_class("card");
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
        .label("Ask a question. The app sends local history and memory to StreamRespondGuided.")
        .xalign(0.0)
        .wrap(true)
        .build();
    status_text.append(&status_title);
    status_text.append(&status_detail);
    status_row.append(&status_text);

    let chat_box = Box::new(Orientation::Vertical, 10);
    chat_box.set_margin_top(12);
    chat_box.set_margin_bottom(12);
    chat_box.set_margin_start(24);
    chat_box.set_margin_end(24);
    chat_box.set_vexpand(true);

    render_chat(&chat_box, &[], None);

    let transcript = Box::new(Orientation::Vertical, 12);
    transcript.append(&chat_box);
    transcript.append(&status_row);
    let chat_scroller = ScrolledWindow::builder()
        .child(&transcript)
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .hexpand(true)
        .vexpand(true)
        .build();
    let overlay = libadwaita::ToastOverlay::new();
    overlay.set_child(Some(&chat_scroller));
    overlay.set_vexpand(true);
    vbox.append(&overlay);
    status_row.set_visible(false);
    status_detail.connect_label_notify(glib::clone!(
        #[weak]
        status_row,
        move |_| status_row.set_visible(true)
    ));

    let input_row = Box::new(Orientation::Horizontal, 8);
    let recovery = libadwaita::Banner::new("");
    vbox.append(&recovery);
    let compact = Button::with_label("Summarize Earlier Messages");
    compact.set_halign(Align::Center);
    compact.set_visible(false);
    vbox.append(&compact);
    let input_entry = Entry::builder()
        .placeholder_text("Ask the local model...")
        .hexpand(true)
        .build();
    let send_button = Button::builder()
        .label("Send")
        .css_classes(vec!["suggested-action"])
        .build();
    let clear_button = Button::builder()
        .icon_name("edit-clear-all-symbolic")
        .tooltip_text("Clear Conversation and Memory")
        .build();
    let choose_image_button = Button::builder()
        .icon_name("mail-attachment-symbolic")
        .tooltip_text("Attach an Image")
        .build();
    input_row.append(&choose_image_button);
    input_row.append(&input_entry);
    input_row.append(&send_button);
    input_row.append(&clear_button);
    vbox.append(&input_row);

    let attachment_row = Box::new(Orientation::Horizontal, 8);
    let clear_image_button = Button::builder()
        .icon_name("edit-clear-symbolic")
        .tooltip_text("Remove Attached Image")
        .build();
    clear_image_button.set_sensitive(false);
    let attachment_label = Label::builder()
        .label("")
        .xalign(0.0)
        .hexpand(true)
        .ellipsize(gtk4::pango::EllipsizeMode::Middle)
        .build();
    clear_image_button
        .bind_property("sensitive", &clear_image_button, "visible")
        .sync_create()
        .build();
    attachment_row.append(&clear_image_button);
    attachment_row.append(&attachment_label);
    vbox.append(&attachment_row);

    let history = Rc::new(RefCell::new(Vec::<ChatMessage>::new()));
    let memory = Rc::new(RefCell::new(Vec::<String>::new()));
    let session = Rc::new(RefCell::new(
        None::<std::sync::Arc<aileron_portal_client::Session>>,
    ));
    let selected_image = Rc::new(RefCell::new(None::<std::sync::Arc<[u8]>>));
    let retry = Rc::new(Cell::new(ChatAction::Send));
    let accepted = Rc::new(RefCell::new(Summary::default()));
    let proposal = Rc::new(RefCell::new(None::<Summary>));
    {
        let retry = retry.clone();
        let send = send_button.clone();
        let proposal = proposal.clone();
        compact.connect_clicked(move |_| {
            if !send.is_sensitive() {
                return;
            }
            retry.set(
                proposal
                    .borrow()
                    .clone()
                    .map_or(ChatAction::Summarize, ChatAction::Review),
            );
            send.emit_clicked();
        });
    }
    {
        let retry = retry.clone();
        let send_button = send_button.clone();
        recovery.connect_button_clicked(move |_| {
            if send_button.is_sensitive() {
                retry.set(ChatAction::MessageOnly);
                send_button.emit_clicked();
            }
        });
    }

    {
        let selected_image = selected_image.clone();
        let attachment_label = attachment_label.clone();
        let clear_image_button = clear_image_button.clone();
        let overlay = overlay.downgrade();
        choose_image_button.connect_clicked(move |button| {
            let dialog = FileDialog::builder().title("Choose Chat Image").build();
            let selected_image = selected_image.clone();
            let attachment_label = attachment_label.clone();
            let clear_image_button = clear_image_button.clone();
            let overlay = overlay.clone();
            dialog.open(
                button.root().and_downcast::<gtk4::Window>().as_ref(),
                None::<&gio::Cancellable>,
                move |result| {
                    let Ok(file) = result else {
                        return;
                    };
                    let Some(overlay) = overlay.upgrade() else {
                        return;
                    };
                    let Some(path) = file.path() else {
                        overlay.add_toast(libadwaita::Toast::new(
                            "Could not read selected image path.",
                        ));
                        return;
                    };
                    match std::fs::read(&path) {
                        Ok(bytes) if !bytes.is_empty() => {
                            *selected_image.borrow_mut() = Some(bytes.into());
                            attachment_label.set_text(&format!("Attached: {}", path.display()));
                            clear_image_button.set_sensitive(true);
                        }
                        Ok(_) => {
                            overlay.add_toast(libadwaita::Toast::new("Selected image is empty."))
                        }
                        Err(e) => overlay.add_toast(libadwaita::Toast::new(&format!(
                            "Could not read image: {e}"
                        ))),
                    }
                },
            );
        });
    }

    {
        let selected_image = selected_image.clone();
        let attachment_label = attachment_label.clone();
        let clear_image_button_for_click = clear_image_button.clone();
        clear_image_button.connect_clicked(move |_| {
            *selected_image.borrow_mut() = None;
            clear_attachment(&attachment_label, &clear_image_button_for_click);
        });
    }

    let next_draft = Rc::new(RefCell::new(None::<gtk4::EntryBuffer>));
    {
        let history = history.clone();
        let memory = memory.clone();
        let session = session.clone();
        let input_entry = input_entry.clone();
        let send_button_for_click = send_button.clone();
        let send_button = send_button.clone();
        let clear_button = clear_button.clone();
        let choose_image_button = choose_image_button.clone();
        let clear_image_button = clear_image_button.clone();
        let attachment_label = attachment_label.clone();
        let selected_image = selected_image.clone();
        let chat_box = chat_box.clone();
        let status_spinner = status_spinner.clone();
        let status_title = status_title.clone();
        let status_detail = status_detail.clone();
        let overlay = overlay.downgrade();
        let recovery = recovery.clone();
        let compact = compact.clone();
        let accepted = accepted.clone();
        let proposal = proposal.clone();
        let next_draft = next_draft.clone();
        send_button_for_click.connect_clicked(move |_| {
            let action = retry.take();
            let text = input_entry.text().to_string();
            if text.trim().is_empty() {
                return;
            }

            let was_recovering = recovery.is_revealed();
            let could_compact = compact.is_visible();
            recovery.set_revealed(false);
            compact.set_visible(false);
            let submitted_draft = input_entry.buffer();
            input_entry.set_buffer(&next_draft.borrow_mut().take().unwrap_or_default());
            send_button.set_sensitive(false);
            clear_button.set_sensitive(false);
            choose_image_button.set_sensitive(false);
            status_spinner.start();
            status_title.set_text("Starting guided chat turn");
            status_detail.set_text(if matches!(action, ChatAction::Summarize) {
                "Summarizing earlier messages on this computer..."
            } else if !matches!(action, ChatAction::Send) {
                "Checking that this message leaves room for a reply..."
            } else {
                "Sending history and memory through StreamRespondGuided..."
            });

            let image = selected_image.borrow().clone();
            clear_image_button.set_sensitive(false);
            let message = ChatMessage {
                role: "user".to_string(),
                content: if image.is_some() {
                    format!("{text}\n[Attached image]")
                } else {
                    text
                },
            };
            history.borrow_mut().push(message);
            render_chat(&chat_box, &history.borrow(), None);

            let summary = accepted.borrow().clone();
            let worker_action = action.clone();
            let messages = history.borrow().clone();
            let memories = memory.borrow().clone();
            let existing_session = session.borrow().clone();
            let (tx, rx) = std::sync::mpsc::channel::<ChatEvent>();

            let history_for_rx = history.clone();
            let memory_for_rx = memory.clone();
            let session_for_rx = session.clone();
            let chat_box_for_rx = chat_box.clone();
            let send_button_for_rx = send_button.clone();
            let clear_button_for_rx = clear_button.clone();
            let choose_image_button_for_rx = choose_image_button.clone();
            let status_spinner_for_rx = status_spinner.clone();
            let status_title_for_rx = status_title.clone();
            let status_detail_for_rx = status_detail.clone();
            let overlay = overlay.clone();
            let recovery = recovery.clone();
            let compact = compact.clone();
            let proposal = proposal.clone();
            let accepted = accepted.clone();
            let retry = retry.clone();
            let input_entry = input_entry.clone();
            let next_draft = next_draft.clone();
            let selected_image = selected_image.clone();
            let clear_image_button = clear_image_button.clone();
            let attachment_label = attachment_label.clone();
            glib::timeout_add_local(std::time::Duration::from_millis(16), move || {
                let mut restore_draft = false;
                let mut open_review = None;
                let (title, error) = loop {
                    match rx.try_recv() {
                        Ok(ChatEvent::SessionReady(session)) => {
                            *session_for_rx.borrow_mut() = Some(session);
                            status_title_for_rx.set_text("Guided session ready");
                            status_detail_for_rx.set_text(
                                "Reusing this language.extract session for future turns.",
                            );
                        }
                        Ok(ChatEvent::Draft(answer)) => {
                            status_title_for_rx.set_text("Streaming guided response");
                            status_detail_for_rx
                                .set_text("Rendering the answer field as guided snapshots arrive.");
                            render_chat(&chat_box_for_rx, &history_for_rx.borrow(), Some(&answer));
                        }
                        Ok(ChatEvent::Response(response)) => {
                            if let ChatAction::WithSummary(reviewed) = &action {
                                *accepted.borrow_mut() = reviewed.clone();
                            }
                            proposal.borrow_mut().take();
                            let answer = response.answer.trim().to_string();
                            if !answer.is_empty() {
                                history_for_rx.borrow_mut().push(ChatMessage {
                                    role: "assistant".to_string(),
                                    content: answer,
                                });
                            }

                            let memory = response.memory.trim().to_string();
                            if memory.is_empty() {
                                status_title_for_rx.set_text("Guided response received");
                                status_detail_for_rx.set_text("No durable memory was added.");
                            } else {
                                memory_for_rx.borrow_mut().push(memory.clone());
                                status_title_for_rx.set_text("Guided response received");
                                status_detail_for_rx.set_text(&format!("Added memory: {memory}"));
                            }

                            render_chat(&chat_box_for_rx, &history_for_rx.borrow(), None);
                        }
                        Ok(ChatEvent::Error(message)) => {
                            restore_draft = true;
                            recovery.set_revealed(was_recovering);
                            compact.set_visible(could_compact);
                            break ("Chat failed", Some(message));
                        }
                        Ok(ChatEvent::SummaryReady(summary)) => {
                            *proposal.borrow_mut() = Some(summary.clone());
                            restore_draft = true;
                            compact.set_label("Review Summary");
                            compact.set_visible(true);
                            recovery.set_revealed(true);
                            open_review = Some(summary);
                            break ("Summary ready to review", None);
                        }
                        Ok(ChatEvent::ContextFull(available)) => {
                            restore_draft = true;
                            let detail = match available {
                                ChatRecovery::ShortenDraft => "Shorten your message or remove its attachment to leave room for a reply.",
                                ChatRecovery::MessageOnly => "The conversation is too long. Send this message without the earlier messages or saved memory.",
                                ChatRecovery::EditSummary => "The summary and recent messages are still too long. Shorten the summary or send just this message.",
                                ChatRecovery::CanSummarize => "The conversation is too long. Summarize earlier messages or send just this message.",
                            };
                            if available != ChatRecovery::EditSummary {
                                proposal.borrow_mut().take();
                            }
                            compact.set_label(if available == ChatRecovery::EditSummary { "Review Summary" } else { "Summarize Earlier Messages" });
                            compact.set_visible(matches!(available, ChatRecovery::CanSummarize | ChatRecovery::EditSummary));
                            recovery.set_title(detail);
                            recovery.set_button_label(if available != ChatRecovery::ShortenDraft {
                                Some("Send This Message Only")
                            } else {
                                None
                            });
                            recovery.set_revealed(true);
                            break ("Context limit reached", None);
                        }
                        Ok(ChatEvent::Done) => {
                            render_chat(&chat_box_for_rx, &history_for_rx.borrow(), None);
                            break ("Response complete", None);
                        }
                        Err(std::sync::mpsc::TryRecvError::Empty) => {
                            return glib::ControlFlow::Continue;
                        }
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                            restore_draft = true;
                            break (
                                "Chat interrupted",
                                Some("The chat response channel closed unexpectedly.".into()),
                            );
                        }
                    }
                };
                if restore_draft {
                    *next_draft.borrow_mut() = Some(input_entry.buffer());
                    input_entry.set_buffer(&submitted_draft);
                    history_for_rx.borrow_mut().pop();
                    render_chat(&chat_box_for_rx, &history_for_rx.borrow(), None);
                    clear_image_button.set_sensitive(selected_image.borrow().is_some());
                    status_detail_for_rx.set_text("You can still edit your message.");
                } else {
                    selected_image.borrow_mut().take();
                    clear_attachment(&attachment_label, &clear_image_button);
                }
                status_title_for_rx.set_text(title);
                if let Some(error) = error {
                    status_detail_for_rx.set_text(&error);
                    if let Some(overlay) = overlay.upgrade() {
                        overlay.add_toast(libadwaita::Toast::new(&format!(
                            "{title}. See the status below the conversation."
                        )));
                    }
                }
                status_spinner_for_rx.stop();
                send_button_for_rx.set_sensitive(true);
                clear_button_for_rx.set_sensitive(true);
                choose_image_button_for_rx.set_sensitive(true);
                if let Some(summary) = open_review {
                    let retry = retry.clone();
                    let send = send_button_for_rx.clone();
                    let proposal = proposal.clone();
                    review_summary(&compact, summary, move |reviewed| {
                        *proposal.borrow_mut() = Some(reviewed.clone());
                        retry.set(ChatAction::WithSummary(reviewed));
                        send.emit_clicked();
                    });
                }
                glib::ControlFlow::Break
            });

            let error_tx = tx.clone();
            std::thread::spawn(move || {
                if let Err(e) = guided_chat_turn(existing_session, &memories, messages, image, worker_action, summary, tx) {
                    eprintln!("[aileron-demo] chat error: {e}");
                    let _ = error_tx.send(ChatEvent::Error(friendly_error(&e)));
                }
            });
        });
    }

    {
        let send_button = send_button.clone();
        input_entry.connect_activate(move |_| {
            if send_button.is_sensitive() {
                send_button.emit_clicked();
            }
        });
    }

    {
        let history = history.clone();
        let memory = memory.clone();
        let session = session.clone();
        let chat_box = chat_box.clone();
        let status_spinner = status_spinner.clone();
        let status_title = status_title.clone();
        let status_detail = status_detail.clone();
        let selected_image = selected_image.clone();
        let attachment_label = attachment_label.clone();
        let clear_image_button = clear_image_button.clone();
        clear_button.connect_clicked(move |_| {
            if next_draft.borrow_mut().take().is_some() {
                input_entry.set_text("");
            }
            recovery.set_revealed(false);
            compact.set_visible(false);
            proposal.borrow_mut().take();
            *accepted.borrow_mut() = Summary::default();
            session.borrow_mut().take();
            history.borrow_mut().clear();
            memory.borrow_mut().clear();
            *selected_image.borrow_mut() = None;
            clear_attachment(&attachment_label, &clear_image_button);
            render_chat(&chat_box, &history.borrow(), None);
            status_spinner.stop();
            status_title.set_text("Ready");
            status_detail.set_text("Chat and local memory cleared. The next message starts fresh.");
        });
    }

    libadwaita::Clamp::builder()
        .maximum_size(760)
        .child(&vbox)
        .build()
        .upcast()
}

fn review_summary(parent: &Button, summary: Summary, submit: impl Fn(Summary) + 'static) {
    let editor = gtk4::TextView::builder()
        .wrap_mode(gtk4::WrapMode::WordChar)
        .top_margin(8)
        .bottom_margin(8)
        .left_margin(8)
        .right_margin(8)
        .build();
    let buffer = editor.buffer();
    buffer.set_text(&summary.text);
    let scroller = ScrolledWindow::builder()
        .child(&editor)
        .min_content_height(140)
        .build();
    let dialog = libadwaita::AlertDialog::builder()
        .heading("Review Conversation Summary")
        .body("You can edit this summary. The model will use it for future replies. The original messages stay in your chat.")
        .extra_child(&scroller).build();
    dialog.add_response("cancel", "Cancel");
    dialog.add_response("send", "Send With Summary");
    dialog.set_response_appearance("send", libadwaita::ResponseAppearance::Suggested);
    dialog.set_close_response("cancel");
    buffer.connect_changed(glib::clone!(
        #[weak]
        dialog,
        move |buffer| {
            dialog.set_response_enabled(
                "send",
                !buffer
                    .text(&buffer.start_iter(), &buffer.end_iter(), false)
                    .trim()
                    .is_empty(),
            );
        }
    ));
    dialog.connect_response(Some("send"), move |_, _| {
        submit(Summary {
            text: buffer
                .text(&buffer.start_iter(), &buffer.end_iter(), false)
                .trim()
                .to_owned(),
            ..summary
        });
    });
    dialog.present(Some(parent));
}

fn clear_attachment(label: &Label, remove: &Button) {
    label.set_text("");
    remove.set_sensitive(false);
}

fn install_chat_css() {
    let Some(display) = gtk4::gdk::Display::default() else {
        return;
    };

    let provider = CssProvider::new();
    provider.load_from_string(
        r#"
        .chat-bubble {
            border-radius: 18px;
            padding: 10px 13px;
        }

        .chat-bubble-user {
            background: @accent_bg_color;
            color: @accent_fg_color;
            border-bottom-right-radius: 4px;
        }

        .chat-bubble-assistant {
            background: @card_bg_color;
            color: @window_fg_color;
            border: 1px solid @borders;
            border-bottom-left-radius: 4px;
        }
        "#,
    );
    gtk4::style_context_add_provider_for_display(
        &display,
        &provider,
        gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
}

fn render_chat(chat_box: &Box, history: &[ChatMessage], pending_assistant: Option<&str>) {
    while let Some(child) = chat_box.first_child() {
        chat_box.remove(&child);
    }

    if history.is_empty() && pending_assistant.is_none() {
        let empty_state = libadwaita::StatusPage::builder()
            .icon_name("user-available-symbolic")
            .title("Start a Conversation")
            .description("Tell the model a detail, then ask a follow-up that uses it. Clearing the conversation also clears its memory.")
            .vexpand(true).build();
        chat_box.append(&empty_state);
        return;
    }

    for message in history {
        append_chat_bubble(chat_box, &message.role, &message.content);
    }

    if let Some(content) = pending_assistant {
        append_chat_bubble(chat_box, "assistant", content);
    }
}

fn append_chat_bubble(chat_box: &Box, role: &str, content: &str) {
    let is_assistant = role == "assistant";
    let row = Box::new(Orientation::Horizontal, 0);
    row.set_hexpand(true);
    row.set_halign(if is_assistant {
        Align::Start
    } else {
        Align::End
    });
    row.set_margin_top(2);
    row.set_margin_bottom(2);

    let bubble = Box::new(Orientation::Vertical, 0);
    bubble.add_css_class("chat-bubble");
    bubble.add_css_class(if is_assistant {
        "chat-bubble-assistant"
    } else {
        "chat-bubble-user"
    });

    let label = Label::builder()
        .label(content)
        .wrap(true)
        .wrap_mode(gtk4::pango::WrapMode::WordChar)
        .selectable(true)
        .xalign(0.0)
        .max_width_chars(72)
        .build();
    bubble.append(&label);
    row.append(&bubble);
    chat_box.append(&row);
}
