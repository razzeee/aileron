use super::super::friendly_error;
use super::super::tool_demo::{ToolDemoCase, ToolEvent, run_tool_demo};
use gtk4::prelude::*;
use gtk4::{
    Align, Box, Button, DropDown, Label, Orientation, ScrolledWindow, Spinner, TextBuffer, TextView,
};
use libadwaita::AlertDialog;
use libadwaita::prelude::*;

pub(crate) fn build_page() -> gtk4::Widget {
    let workspace = super::workspace(
        "Give the Model a Tool",
        "Pick an example and send a request. You decide whether each tool call can run.",
    );
    let columns = Box::new(Orientation::Horizontal, 24);
    workspace.append(&columns);
    let vbox = Box::new(Orientation::Vertical, 10);
    let history = Box::new(Orientation::Vertical, 8);
    columns.append(&vbox);
    columns.append(&history);
    columns.set_homogeneous(true);
    let stacked = libadwaita::Breakpoint::new(
        libadwaita::BreakpointCondition::parse("max-width: 800sp").unwrap(),
    );
    stacked.add_setter(
        &columns,
        "orientation",
        Some(&Orientation::Vertical.to_value()),
    );
    stacked.add_setter(&columns, "homogeneous", Some(&false.to_value()));

    let case_dropdown = DropDown::from_strings(&ToolDemoCase::labels());
    case_dropdown.set_selected(ToolDemoCase::CharacterCounter.index());
    let example = Label::builder()
        .label("Example")
        .xalign(0.0)
        .css_classes(["heading"])
        .build();
    case_dropdown.update_relation(&[gtk4::accessible::Relation::LabelledBy(&[
        example.upcast_ref()
    ])]);
    vbox.append(&example);
    vbox.append(&case_dropdown);

    let prompt_entry = TextBuffer::new(None);
    prompt_entry.set_text(ToolDemoCase::CharacterCounter.default_prompt());
    let prompt_editor = super::editor("Request", &prompt_entry, true, 80);
    let run_button = Button::builder()
        .label("Run Tool Demo")
        .css_classes(vec!["suggested-action"])
        .build();
    let prompt_row = Box::new(Orientation::Vertical, 8);
    run_button.set_halign(Align::Start);
    prompt_row.append(&prompt_editor);
    prompt_row.append(&run_button);
    vbox.append(&prompt_row);

    {
        let prompt_entry = prompt_entry.clone();
        case_dropdown.connect_selected_notify(move |dropdown| {
            let case = ToolDemoCase::from_index(dropdown.selected())
                .unwrap_or(ToolDemoCase::CharacterCounter);
            prompt_entry.set_text(case.default_prompt());
        });
    }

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
        .label(ToolDemoCase::CharacterCounter.ready_detail())
        .xalign(0.0)
        .wrap(true)
        .build();
    status_text.append(&status_title);
    status_text.append(&status_detail);
    status_row.append(&status_text);
    vbox.append(&status_row);
    let answer = TextBuffer::new(None);
    vbox.append(&super::result_panel("Answer", &answer, 100));
    for control in [
        case_dropdown.upcast_ref::<gtk4::Widget>(),
        prompt_editor.upcast_ref(),
    ] {
        run_button
            .bind_property("sensitive", control, "sensitive")
            .sync_create()
            .build();
    }

    {
        let status_detail = status_detail.clone();
        case_dropdown.connect_selected_notify(move |dropdown| {
            let case = ToolDemoCase::from_index(dropdown.selected())
                .unwrap_or(ToolDemoCase::CharacterCounter);
            status_detail.set_text(case.ready_detail());
        });
    }

    let trace_buffer = TextBuffer::new(None);
    let trace_view = TextView::builder()
        .buffer(&trace_buffer)
        .editable(false)
        .monospace(true)
        .top_margin(12)
        .bottom_margin(12)
        .left_margin(14)
        .right_margin(14)
        .wrap_mode(gtk4::WrapMode::WordChar)
        .hexpand(true)
        .vexpand(true)
        .build();
    history.append(
        &Label::builder()
            .label("Tool Call History")
            .css_classes(["heading"])
            .xalign(0.0)
            .build(),
    );
    let trace_scroll = ScrolledWindow::builder()
        .css_classes(["card"])
        .overflow(gtk4::Overflow::Hidden)
        .child(&trace_view)
        .min_content_height(180)
        .vexpand(true)
        .build();
    stacked.add_setter(&trace_scroll, "vexpand", Some(&false.to_value()));
    history.append(&trace_scroll);

    {
        let prompt_entry = prompt_entry.clone();
        let case_dropdown = case_dropdown.clone();
        let run_button_for_click = run_button.clone();
        let run_button = run_button.clone();
        let status_spinner = status_spinner.clone();
        let status_title = status_title.clone();
        let status_detail = status_detail.clone();
        let trace_buffer = trace_buffer.clone();
        run_button_for_click.connect_clicked(move |_| {
            let case = ToolDemoCase::from_index(case_dropdown.selected())
                .unwrap_or(ToolDemoCase::CharacterCounter);
            let (start, end) = prompt_entry.bounds();
            let prompt = prompt_entry.text(&start, &end, false).trim().to_string();
            if prompt.is_empty() {
                return;
            }

            trace_buffer.set_text("");
            answer.set_text("");
            let answer = answer.clone();
            run_button.set_sensitive(false);
            status_spinner.start();
            status_title.set_text("Running tool loop");
            status_detail.set_text(case.running_detail());

            let (tx, rx) = std::sync::mpsc::channel::<ToolEvent>();
            let trace_buffer_for_rx = trace_buffer.clone();
            let run_button_for_rx = run_button.clone();
            let status_spinner_for_rx = status_spinner.clone();
            let status_title_for_rx = status_title.clone();
            let status_detail_for_rx = status_detail.clone();
            glib::timeout_add_local(std::time::Duration::from_millis(16), move || {
                loop {
                    match rx.try_recv() {
                        Ok(ToolEvent::Trace(line)) => {
                            trace_buffer_for_rx
                                .insert(&mut trace_buffer_for_rx.end_iter(), &format!("{line}\n"));
                        }
                        Ok(ToolEvent::ConfirmationRequested {
                            tool_name,
                            arguments_json,
                            response_tx,
                        }) => {
                            status_title_for_rx.set_text("Approve tool call");
                            status_detail_for_rx.set_text(
                                "The portal returned a model-requested tool call. The demo app will only execute it if you approve.",
                            );
                            let dialog = AlertDialog::builder()
                                .heading("Approve app-owned tool call?")
                                .body(format_tool_confirmation_body(
                                    case,
                                    &tool_name,
                                    &arguments_json,
                                ))
                                .body_use_markup(false)
                                .build();
                            dialog.add_response("cancel", "Cancel");
                            dialog.add_response("run", "Run Tool");
                            dialog.set_close_response("cancel");
                            let parent = run_button_for_rx
                                .root()
                                .and_then(|root| root.downcast::<gtk4::Window>().ok());
                            dialog.connect_response(None, move |_, response| {
                                let _ = response_tx.send(response == "run");
                            });
                            dialog.present(parent.as_ref());
                        }
                        Ok(ToolEvent::Final(content)) => {
                            answer.set_text(&content);
                            status_title_for_rx.set_text("Request complete");
                            status_detail_for_rx
                                .set_text("The tool call history shows how the model reached its answer.");
                            trace_buffer_for_rx.insert(
                                &mut trace_buffer_for_rx.end_iter(),
                                &format!("\nfinal_answer: {content}\n"),
                            );
                        }
                        Ok(ToolEvent::Cancelled(message)) => {
                            status_spinner_for_rx.stop();
                            status_title_for_rx.set_text("Tool execution cancelled");
                            status_detail_for_rx.set_text(&message);
                            run_button_for_rx.set_sensitive(true);
                            return glib::ControlFlow::Break;
                        }
                        Ok(ToolEvent::Error(message)) => {
                            status_spinner_for_rx.stop();
                            status_title_for_rx.set_text("Tool demo failed");
                            status_detail_for_rx.set_text(&message);
                            run_button_for_rx.set_sensitive(true);
                            return glib::ControlFlow::Break;
                        }
                        Ok(ToolEvent::Done) => {
                            status_spinner_for_rx.stop();
                            run_button_for_rx.set_sensitive(true);
                            return glib::ControlFlow::Break;
                        }
                        Err(std::sync::mpsc::TryRecvError::Empty) => break,
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                            status_spinner_for_rx.stop();
                            status_title_for_rx.set_text("Tool demo interrupted");
                            status_detail_for_rx
                                .set_text("The tool demo channel closed unexpectedly.");
                            run_button_for_rx.set_sensitive(true);
                            return glib::ControlFlow::Break;
                        }
                    }
                }
                glib::ControlFlow::Continue
            });

            let error_tx = tx.clone();
            std::thread::spawn(move || {
                if let Err(e) = run_tool_demo(case, &prompt, tx) {
                    eprintln!("[aileron-demo] tool demo error: {e}");
                    let _ = error_tx.send(ToolEvent::Error(friendly_error(&e)));
                }
            });
        });
    }

    super::responsive_workspace(&workspace, stacked)
}

fn format_tool_confirmation_body(
    case: ToolDemoCase,
    tool_name: &str,
    arguments_json: &str,
) -> String {
    format!(
        "The model requested this tool. The demo app checked the arguments and will run the tool only if you approve.\n\n{}\n\nTool: {tool_name}\n\nArguments:\n{}",
        tool_safety_context(case),
        truncate_confirmation_text(arguments_json, 4_000)
    )
}

fn tool_safety_context(case: ToolDemoCase) -> &'static str {
    match case {
        ToolDemoCase::CharacterCounter => {
            "Safety context: this demo tool is deterministic and only counts characters in the supplied text."
        }
        ToolDemoCase::LinuxDiagnostics => {
            "Safety context: this demo only runs bounded, read-only Linux diagnostic commands. It does not apply fixes or change system state."
        }
        ToolDemoCase::StorageCleanupAdvisor => {
            "Safety context: this demo performs a bounded, read-only scan of readable local mounted filesystems without elevated privileges. It never runs cleanup commands or changes system state."
        }
    }
}

fn truncate_confirmation_text(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (index, ch) in text.chars().enumerate() {
        if index >= max_chars {
            out.push_str("\n...[truncated]");
            return out;
        }
        out.push(ch);
    }
    out
}
