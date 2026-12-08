use super::super::{
    ChatAction, ChatEvent, ChatRecovery,
    chat_compaction::Summary,
    conversation::{ChatTurn, Conversation},
    friendly_error, guided_chat_turn,
};
use gtk4::prelude::*;
use gtk4::{
    Align, Box, Button, CssProvider, Entry, FileDialog, Label, Orientation, ScrolledWindow, Spinner,
};
use libadwaita::prelude::{AdwDialogExt, AlertDialogExt, BreakpointBinExt};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

pub(crate) fn build_page() -> gtk4::Widget {
    build_chat_page(|turn, tx| {
        let error_tx = tx.clone();
        std::thread::spawn(move || {
            if let Err(e) = guided_chat_turn(turn, tx) {
                eprintln!("[aileron-demo] chat error: {e}");
                let _ = error_tx.send(ChatEvent::Error(friendly_error(&e)));
            }
        });
    })
}

fn build_chat_page(
    start_turn: impl Fn(ChatTurn, std::sync::mpsc::Sender<ChatEvent>) + 'static,
) -> gtk4::Widget {
    install_chat_css();

    let vbox = Box::new(Orientation::Vertical, 12);
    vbox.set_margin_top(12);
    vbox.set_margin_bottom(12);
    vbox.set_margin_start(12);
    vbox.set_margin_end(12);
    let columns = Box::new(Orientation::Horizontal, 12);
    columns.append(&vbox);
    let sidebar = Box::new(Orientation::Vertical, 10);
    sidebar.set_width_request(248);
    sidebar.set_margin_top(16);
    sidebar.set_margin_bottom(12);
    sidebar.set_margin_start(12);
    sidebar.set_margin_end(12);
    columns.append(&sidebar);
    sidebar.append(
        &Label::builder()
            .label("Conversation Memory")
            .xalign(0.0)
            .css_classes(["heading"])
            .build(),
    );
    let notes = Label::builder()
        .label("No details remembered yet.")
        .wrap(true)
        .wrap_mode(gtk4::pango::WrapMode::WordChar)
        .selectable(true)
        .xalign(0.0)
        .yalign(0.0)
        .max_width_chars(28)
        .build();
    let notes_scroll = ScrolledWindow::builder()
        .child(&notes)
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .vexpand(true)
        .build();
    sidebar.append(&notes_scroll);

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

    let conversation = Rc::new(RefCell::new(Conversation::default()));
    render_chat(&chat_box, &conversation.borrow(), None);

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
        .label("Clear Conversation and Memory")
        .tooltip_text("Clear Conversation and Memory")
        .build();
    let choose_image_button = Button::builder()
        .icon_name("mail-attachment-symbolic")
        .tooltip_text("Attach an Image")
        .build();
    input_row.append(&choose_image_button);
    input_row.append(&input_entry);
    input_row.append(&send_button);
    sidebar.append(&clear_button);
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
    attachment_label
        .bind_property("label", &attachment_row, "visible")
        .transform_to(|_, label: String| Some(!label.is_empty()))
        .sync_create()
        .build();
    attachment_row.append(&clear_image_button);
    attachment_row.append(&attachment_label);
    vbox.append(&attachment_row);

    let selected_image = Rc::new(RefCell::new(None::<std::sync::Arc<[u8]>>));
    let retry = Rc::new(Cell::new(ChatAction::Send));
    {
        let retry = retry.clone();
        let send = send_button.clone();
        let conversation = conversation.clone();
        compact.connect_clicked(move |_| {
            if !send.is_sensitive() {
                return;
            }
            retry.set(conversation.borrow().compact_action());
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
        let conversation = conversation.clone();
        let notes = notes.clone();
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
            let turn = conversation.borrow_mut().submit(text, image, action);
            render_chat(&chat_box, &conversation.borrow(), None);
            let (tx, rx) = std::sync::mpsc::channel::<ChatEvent>();
            let conversation_for_rx = conversation.clone();
            let notes = notes.clone();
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
                    let event = match rx.try_recv() {
                        Ok(event) => event,
                        Err(std::sync::mpsc::TryRecvError::Empty) => return glib::ControlFlow::Continue,
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => ChatEvent::Interrupted,
                    };
                    conversation_for_rx.borrow_mut().receive(&event);
                    match event {
                        ChatEvent::SessionReady(_) => {
                            status_title_for_rx.set_text("Guided session ready");
                            status_detail_for_rx.set_text(
                                "Reusing this language.extract session for future turns.",
                            );
                        }
                        ChatEvent::Draft(answer) => {
                            status_title_for_rx.set_text("Streaming guided response");
                            status_detail_for_rx
                                .set_text("Rendering the answer field as guided snapshots arrive.");
                            render_chat(&chat_box_for_rx, &conversation_for_rx.borrow(), Some(&answer));
                        }
                        ChatEvent::Response(response) => {
                            let memory = response.memory.trim();
                            if memory.is_empty() {
                                status_detail_for_rx.set_text("No durable memory was added.");
                            } else {
                                notes.set_text(&conversation_for_rx.borrow().memory().join("\n\n"));
                                status_detail_for_rx.set_text(&format!("Added memory: {memory}"));
                            }

                            render_chat(&chat_box_for_rx, &conversation_for_rx.borrow(), None);
                            break ("Response complete", None);
                        }
                        ChatEvent::Error(message) => {
                            restore_draft = true;
                            recovery.set_revealed(was_recovering);
                            compact.set_visible(could_compact);
                            break ("Chat failed", Some(message));
                        }
                        ChatEvent::SummaryReady(summary) => {
                            restore_draft = true;
                            compact.set_label("Review Summary");
                            compact.set_visible(true);
                            recovery.set_revealed(true);
                            open_review = Some(summary);
                            break ("Summary ready to review", None);
                        }
                        ChatEvent::ContextFull(available) => {
                            restore_draft = true;
                            let detail = match available {
                                ChatRecovery::ShortenDraft => "Shorten your message or remove its attachment to leave room for a reply.",
                                ChatRecovery::MessageOnly => "The conversation is too long. Send this message without the earlier messages or saved memory.",
                                ChatRecovery::EditSummary => "The summary and recent messages are still too long. Shorten the summary or send just this message.",
                                ChatRecovery::CanSummarize => "The conversation is too long. Summarize earlier messages or send just this message.",
                            };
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
                        ChatEvent::Interrupted => {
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
                    render_chat(&chat_box_for_rx, &conversation_for_rx.borrow(), None);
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
                    review_summary(&compact, summary, move |reviewed| {
                        retry.set(ChatAction::WithSummary(reviewed));
                        send.emit_clicked();
                    });
                }
                glib::ControlFlow::Break
            });

            start_turn(turn, tx);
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
        let conversation = conversation.clone();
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
            *conversation.borrow_mut() = Conversation::default();
            notes.set_text("No details remembered yet.");
            *selected_image.borrow_mut() = None;
            clear_attachment(&attachment_label, &clear_image_button);
            render_chat(&chat_box, &conversation.borrow(), None);
            status_spinner.stop();
            status_title.set_text("Ready");
            status_detail.set_text("Chat and local memory cleared. The next message starts fresh.");
        });
    }

    let stacked = super::stack_columns(&[&columns]);
    stacked.add_setter(&notes_scroll, "vexpand", Some(&false.to_value()));
    stacked.add_setter(&notes_scroll, "height-request", Some(&52.to_value()));
    let layout = libadwaita::BreakpointBin::new();
    layout.set_size_request(300, 240);
    layout.add_breakpoint(stacked);
    layout.set_child(Some(
        &libadwaita::Clamp::builder()
            .maximum_size(1280)
            .tightening_threshold(1050)
            .child(&columns)
            .build(),
    ));
    layout.upcast()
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

fn render_chat(chat_box: &Box, conversation: &Conversation, pending_assistant: Option<&str>) {
    while let Some(child) = chat_box.first_child() {
        chat_box.remove(&child);
    }

    let mut history = conversation.messages().peekable();
    if history.peek().is_none() && pending_assistant.is_none() {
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

#[cfg(test)]
mod tests {
    use super::*;

    use crate::app::GuidedChatResponse;
    use libadwaita::prelude::AdwWindowExt;

    fn find<W: IsA<gtk4::Widget>>(root: &gtk4::Widget, matches: impl Fn(&W) -> bool) -> W {
        let mut widgets = vec![root.clone()];
        while let Some(widget) = widgets.pop() {
            if let Some(found) = widget.downcast_ref::<W>().filter(|w| matches(w)) {
                return found.clone();
            }
            let mut child = widget.first_child();
            while let Some(current) = child {
                child = current.next_sibling();
                widgets.push(current);
            }
        }
        panic!("widget not found: {}", W::static_type());
    }

    fn wait_for_reply(send: &Button) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !send.is_sensitive() {
            assert!(std::time::Instant::now() < deadline);
            glib::MainContext::default().iteration(false);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    #[ignore = "requires a GTK display"]
    fn summary_retry_preserves_the_editable_draft() {
        libadwaita::init().unwrap();
        let (worker, requests) = std::sync::mpsc::channel();
        let page = build_chat_page(move |turn, events| worker.send((turn, events)).unwrap());
        let window = libadwaita::Window::builder().content(&page).build();
        window.present();
        let entry: Entry = find(&page, |_| true);
        let remove = find(&page, |b: &Button| {
            b.tooltip_text().as_deref() == Some("Remove Attached Image")
        });
        let attachment = remove.parent().unwrap();
        let filename: Label = find(&attachment, |_| true);
        filename.set_text("Attached: bird.jpg");
        remove.set_sensitive(true);
        remove.set_sensitive(false);
        assert!(attachment.is_visible());
        clear_attachment(&filename, &remove);
        assert!(!attachment.is_visible());
        let recovery: libadwaita::Banner = find(&page, |_| true);
        let send = find(&page, |b: &Button| b.label().as_deref() == Some("Send"));
        let compact = find(&page, |b: &Button| {
            b.label().as_deref() == Some("Summarize Earlier Messages")
        });
        let clear = find(&page, |b: &Button| {
            b.tooltip_text().as_deref() == Some("Clear Conversation and Memory")
        });
        let response = |answer: &str| {
            ChatEvent::Response(GuidedChatResponse {
                answer: answer.into(),
                memory: String::new(),
                _confidence: 90,
            })
        };
        entry.grab_focus();
        for (message, answer) in [("older", "older reply"), ("recent", "recent reply")] {
            entry.set_text(message);
            send.emit_clicked();
            let (_, events) = requests.try_recv().unwrap();
            events.send(response(answer)).unwrap();
            wait_for_reply(&send);
        }

        entry.set_text("submitted draft");
        entry.emit_activate();
        assert!(!send.is_sensitive());
        entry.set_text("next draft");
        let (_, events) = requests.try_recv().unwrap();
        events
            .send(ChatEvent::ContextFull(ChatRecovery::CanSummarize))
            .unwrap();
        wait_for_reply(&send);
        assert_eq!(entry.text(), "submitted draft");
        assert!(recovery.is_revealed());
        assert!(compact.is_visible() && compact.is_sensitive());
        compact.emit_clicked();
        let (turn, events) = requests.try_recv().unwrap();
        assert!(matches!(turn.action, ChatAction::Summarize));
        events
            .send(ChatEvent::SummaryReady(Summary {
                text: "proposal".into(),
                covered_messages: 2,
                covered_memories: 0,
            }))
            .unwrap();
        wait_for_reply(&send);
        assert_eq!(entry.text(), "submitted draft");
        let dialog = window
            .visible_dialog()
            .unwrap()
            .downcast::<libadwaita::AlertDialog>()
            .unwrap();
        let editor: gtk4::TextView = find(&dialog.extra_child().unwrap(), |_| true);
        editor.buffer().set_text("edited summary");
        let confirm = find(dialog.upcast_ref(), |b: &Button| {
            b.label().as_deref() == Some("Send With Summary")
        });
        assert!(confirm.is_visible() && confirm.is_sensitive());
        confirm.emit_clicked();
        let (retry, events) = requests.try_recv().unwrap();
        assert!(matches!(retry.action, ChatAction::WithSummary(s) if s.text == "edited summary"));
        assert_eq!(retry.messages.last().unwrap().content, "submitted draft");
        events.send(response("second reply")).unwrap();
        wait_for_reply(&send);
        assert_eq!(entry.text(), "next draft");
        send.emit_clicked();
        let (next, events) = requests.try_recv().unwrap();
        assert_eq!(next.summary.text, "edited summary");
        assert_eq!(
            next.messages
                .iter()
                .map(|message| message.content.as_str())
                .collect::<Vec<_>>(),
            [
                "older",
                "older reply",
                "recent",
                "recent reply",
                "submitted draft",
                "second reply",
                "next draft"
            ]
        );
        drop(events);
        wait_for_reply(&send);
        assert_eq!(entry.text(), "next draft");
        clear.emit_clicked();
        assert!(entry.text().is_empty());
        window.close();
    }
}
