use super::super::{SpeechEvent, friendly_error, process_speech_recording, temp_audio_path};
use gtk4::prelude::*;
use gtk4::{Align, Box, Button, Label, Orientation, Spinner, TextBuffer};
use libadwaita::EntryRow;
use libadwaita::prelude::PreferencesGroupExt;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

enum RecordingMode {
    Manual,
    Live { stop: Arc<AtomicBool> },
}

struct Recording {
    child: Child,
    path: PathBuf,
    mode: RecordingMode,
}

#[derive(Clone)]
struct SpeechUi {
    recording: Rc<RefCell<Option<Recording>>>,
    record_button: Button,
    stop_button: Button,
    transcribe_button: Button,
    translate_button: Button,
    live_transcribe_button: Button,
    live_translate_button: Button,
    source_language_hint_entry: EntryRow,
    target_language_entry: EntryRow,
    status_spinner: Spinner,
    status_title: Label,
    status_detail: Label,
    transcript_buffer: TextBuffer,
}

pub(crate) fn build_page() -> gtk4::Widget {
    let workspace = super::workspace(
        "Turn Speech Into Text",
        "Choose when you want the text: after recording or as you speak.",
    );
    let columns = Box::new(Orientation::Horizontal, 24);
    workspace.append(&columns);
    let vbox = Box::new(Orientation::Vertical, 20);
    vbox.set_width_request(286);
    vbox.set_hexpand(false);
    columns.append(&vbox);
    let stacked = libadwaita::Breakpoint::new(
        libadwaita::BreakpointCondition::parse("max-width: 800sp").unwrap(),
    );
    stacked.add_setter(
        &columns,
        "orientation",
        Some(&Orientation::Vertical.to_value()),
    );

    let record_button = Button::builder()
        .label("Record")
        .css_classes(vec!["suggested-action"])
        .build();
    let stop_button = Button::with_label("Stop");
    stop_button.set_sensitive(false);
    let transcribe_button = Button::with_label("Transcribe Audio");
    transcribe_button.set_sensitive(false);
    let translate_button = Button::with_label("Translate Audio");
    translate_button.set_sensitive(false);
    let live_transcribe_button = Button::with_label("Live Transcribe");
    let live_translate_button = Button::with_label("Live Translate");
    let recording_group = libadwaita::PreferencesGroup::builder()
        .title("After Recording")
        .description("Record, then stop and choose what to do with the audio.")
        .build();
    recording_group.add(&record_button);
    let live = Box::new(Orientation::Horizontal, 8);
    live.set_homogeneous(true);
    live.append(&live_transcribe_button);
    live.append(&live_translate_button);
    let live_group = libadwaita::PreferencesGroup::builder()
        .title("As You Speak")
        .description("Either button starts the microphone immediately.")
        .build();
    live_group.add(&live);
    let languages = libadwaita::PreferencesGroup::builder()
        .title("Languages")
        .build();
    let source_language_hint_entry = EntryRow::builder()
        .title("_Source language hint (optional)")
        .use_underline(true)
        .tooltip_text("Language code, for example de or en.")
        .build();
    let target_language_entry = EntryRow::builder()
        .title("_Translate into")
        .use_underline(true)
        .text("English")
        .tooltip_text("Applies to Translate Audio and Live Translate. Leave blank for English.")
        .build();
    languages.add(&source_language_hint_entry);
    languages.add(&target_language_entry);
    vbox.append(&recording_group);
    vbox.append(&live_group);
    vbox.append(&languages);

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
        .label("Your microphone is off.")
        .max_width_chars(36)
        .xalign(0.0)
        .wrap(true)
        .build();
    status_text.append(&status_title);
    status_text.append(&status_detail);
    status_row.append(&status_text);
    status_text.set_hexpand(true);
    stop_button.set_valign(Align::Center);
    stop_button.set_margin_end(12);
    stop_button
        .bind_property("sensitive", &stop_button, "visible")
        .sync_create()
        .build();
    status_row.append(&stop_button);
    vbox.append(&status_row);
    let processing = Box::new(Orientation::Horizontal, 8);
    processing.set_margin_top(8);
    processing.set_homogeneous(true);
    processing.append(&transcribe_button);
    processing.append(&translate_button);
    recording_group.add(&processing);

    let transcript_buffer = TextBuffer::new(None);
    let transcript = super::editor("Transcript", &transcript_buffer, false, 220);
    transcript.set_hexpand(true);
    let scroll = transcript.last_child().unwrap();
    scroll.set_vexpand(true);
    stacked.add_setter(&scroll, "vexpand", Some(&false.to_value()));
    columns.append(&transcript);

    let recording = Rc::new(RefCell::new(None::<Recording>));
    let last_audio = Rc::new(RefCell::new(None::<PathBuf>));
    let ui = SpeechUi {
        recording,
        record_button,
        stop_button,
        transcribe_button,
        translate_button,
        live_transcribe_button,
        live_translate_button,
        source_language_hint_entry,
        target_language_entry,
        status_spinner,
        status_title,
        status_detail,
        transcript_buffer,
    };

    {
        let ui_for_click = ui.clone();
        let last_audio = last_audio.clone();
        let record_button = ui.record_button.clone();
        record_button.connect_clicked(move |_| start_manual_recording(&ui_for_click, &last_audio));
    }

    {
        let ui_for_click = ui.clone();
        let last_audio = last_audio.clone();
        let stop_button = ui.stop_button.clone();
        stop_button.connect_clicked(move |_| stop_recording(&ui_for_click, &last_audio));
    }

    wire_asr_action(
        &ui,
        &last_audio,
        &ui.transcribe_button,
        false,
        "transcribing",
    );
    wire_asr_action(&ui, &last_audio, &ui.translate_button, true, "translating");
    wire_live_action(&ui, &last_audio, &ui.live_transcribe_button, false);
    wire_live_action(&ui, &last_audio, &ui.live_translate_button, true);

    super::responsive_workspace(&workspace, stacked)
}

fn start_manual_recording(ui: &SpeechUi, last_audio: &Rc<RefCell<Option<PathBuf>>>) {
    if ui.recording.borrow().is_some() {
        return;
    }

    let path = temp_audio_path();
    let child = match start_pw_record(&path) {
        Ok(child) => child,
        Err(e) => {
            ui.status_spinner.stop();
            ui.status_title.set_text("Recording unavailable");
            ui.status_detail
                .set_text(&format!("Could not start pw-record: {e}"));
            return;
        }
    };

    *ui.recording.borrow_mut() = Some(Recording {
        child,
        path,
        mode: RecordingMode::Manual,
    });
    *last_audio.borrow_mut() = None;
    ui.status_spinner.start();
    ui.status_title.set_text("Recording microphone");
    ui.status_detail
        .set_text("Speak now. Stop to transcribe or translate this recording.");
    set_recording_controls(ui);
}

fn stop_recording(ui: &SpeechUi, last_audio: &Rc<RefCell<Option<PathBuf>>>) {
    let Some(mut current) = ui.recording.borrow_mut().take() else {
        return;
    };
    let live_stop = match &current.mode {
        RecordingMode::Live { stop } => Some(stop.clone()),
        RecordingMode::Manual => None,
    };

    let _ = current.child.kill();
    let _ = current.child.wait();
    *last_audio.borrow_mut() = Some(current.path);

    if let Some(stop) = live_stop {
        stop.store(true, Ordering::Release);
        ui.status_spinner.start();
        ui.status_title.set_text("Finalizing live transcript");
        ui.status_detail
            .set_text("Running a final streamed pass over the complete recording.");
        set_processing_controls(ui);
    } else {
        ui.status_spinner.stop();
        ui.status_title.set_text("Recording saved");
        ui.status_detail
            .set_text("Choose Transcribe Audio or Translate Audio.");
        set_idle_controls(ui, true);
    }
}

fn wire_asr_action(
    ui: &SpeechUi,
    last_audio: &Rc<RefCell<Option<PathBuf>>>,
    action_button: &Button,
    translate: bool,
    verb: &'static str,
) {
    let ui = ui.clone();
    let last_audio = last_audio.clone();
    let action_button = action_button.clone();
    action_button.connect_clicked(move |_| {
        let Some(path) = last_audio.borrow().clone() else {
            ui.status_title.set_text("No recording");
            ui.status_detail
                .set_text(&format!("Record audio before {verb}."));
            return;
        };

        ui.transcript_buffer.set_text("");
        ui.status_spinner.start();
        ui.status_title.set_text("Creating Speech session");
        ui.status_detail
            .set_text("Opening a Speech session through the portal...");
        set_processing_controls(&ui);
        let source_language_hint = ui.source_language_hint_entry.text().trim().to_string();
        let target_language = translate.then(|| ui.target_language_entry.text());

        let (tx, rx) = std::sync::mpsc::channel::<SpeechEvent>();
        start_speech_event_pump(ui.clone(), last_audio.clone(), rx);

        let error_tx = tx.clone();
        std::thread::spawn(move || {
            if let Err(e) = process_speech_recording(
                &path,
                &source_language_hint,
                target_language.as_deref(),
                None,
                tx,
            ) {
                eprintln!("[aileron-demo] speech error: {e}");
                let _ = error_tx.send(SpeechEvent::Error(friendly_error(&e)));
            }
        });
    });
}

fn wire_live_action(
    ui: &SpeechUi,
    last_audio: &Rc<RefCell<Option<PathBuf>>>,
    action_button: &Button,
    translate: bool,
) {
    let ui = ui.clone();
    let last_audio = last_audio.clone();
    let action_button = action_button.clone();
    action_button.connect_clicked(move |_| {
        if ui.recording.borrow().is_some() {
            return;
        }

        let path = temp_audio_path();
        let child = match start_pw_record(&path) {
            Ok(child) => child,
            Err(e) => {
                ui.status_spinner.stop();
                ui.status_title.set_text("Recording unavailable");
                ui.status_detail
                    .set_text(&format!("Could not start pw-record: {e}"));
                return;
            }
        };
        let stop = Arc::new(AtomicBool::new(false));
        *ui.recording.borrow_mut() = Some(Recording {
            child,
            path: path.clone(),
            mode: RecordingMode::Live { stop: stop.clone() },
        });
        *last_audio.borrow_mut() = None;
        ui.transcript_buffer.set_text("");
        ui.status_spinner.start();
        ui.status_title.set_text("Live speech processing");
        ui.status_detail
            .set_text("Speak now. Interim text may change after the final pass.");
        set_recording_controls(&ui);
        let source_language_hint = ui.source_language_hint_entry.text().trim().to_string();
        let target_language = translate.then(|| ui.target_language_entry.text());

        let (tx, rx) = std::sync::mpsc::channel::<SpeechEvent>();
        start_speech_event_pump(ui.clone(), last_audio.clone(), rx);

        let error_tx = tx.clone();
        std::thread::spawn(move || {
            if let Err(e) = process_speech_recording(
                &path,
                &source_language_hint,
                target_language.as_deref(),
                Some(&stop),
                tx,
            ) {
                eprintln!("[aileron-demo] live speech error: {e}");
                let _ = error_tx.send(SpeechEvent::Error(friendly_error(&e)));
            }
        });
    });
}

fn start_speech_event_pump(
    ui: SpeechUi,
    last_audio: Rc<RefCell<Option<PathBuf>>>,
    rx: std::sync::mpsc::Receiver<SpeechEvent>,
) {
    glib::timeout_add_local(Duration::from_millis(16), move || {
        loop {
            match rx.try_recv() {
                Ok(SpeechEvent::Phase(phase)) => {
                    ui.status_title.set_text(phase.title());
                    ui.status_detail.set_text(phase.detail());
                    ui.status_spinner.start();
                }
                Ok(SpeechEvent::Transcript(text)) => {
                    ui.transcript_buffer.set_text(&text);
                }
                Ok(SpeechEvent::AppendTranscript(text)) => {
                    let mut end = ui.transcript_buffer.end_iter();
                    ui.transcript_buffer.insert(&mut end, &text);
                }
                Ok(SpeechEvent::Error(message)) => {
                    abort_active_recording(&ui, &last_audio);
                    ui.status_spinner.stop();
                    ui.status_title.set_text("Speech request failed");
                    ui.status_detail.set_text(&message);
                    set_idle_controls(&ui, last_audio.borrow().is_some());
                    return glib::ControlFlow::Break;
                }
                Ok(SpeechEvent::Done) => {
                    ui.status_spinner.stop();
                    ui.status_title.set_text("Speech result complete");
                    ui.status_detail
                        .set_text("Speech streamed text through the portal.");
                    set_idle_controls(&ui, last_audio.borrow().is_some());
                    return glib::ControlFlow::Break;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    abort_active_recording(&ui, &last_audio);
                    ui.status_spinner.stop();
                    ui.status_title.set_text("Speech request interrupted");
                    ui.status_detail
                        .set_text("The Speech response channel closed unexpectedly.");
                    set_idle_controls(&ui, last_audio.borrow().is_some());
                    return glib::ControlFlow::Break;
                }
            }
        }
        glib::ControlFlow::Continue
    });
}

fn abort_active_recording(ui: &SpeechUi, last_audio: &Rc<RefCell<Option<PathBuf>>>) {
    let Some(mut current) = ui.recording.borrow_mut().take() else {
        return;
    };
    if let RecordingMode::Live { stop } = &current.mode {
        stop.store(true, Ordering::Release);
    }
    let _ = current.child.kill();
    let _ = current.child.wait();
    *last_audio.borrow_mut() = Some(current.path);
}

fn set_recording_controls(ui: &SpeechUi) {
    ui.record_button.set_sensitive(false);
    ui.stop_button.set_sensitive(true);
    ui.transcribe_button.set_sensitive(false);
    ui.translate_button.set_sensitive(false);
    ui.live_transcribe_button.set_sensitive(false);
    ui.live_translate_button.set_sensitive(false);
    ui.source_language_hint_entry.set_sensitive(false);
    ui.target_language_entry.set_sensitive(false);
}

fn set_processing_controls(ui: &SpeechUi) {
    ui.record_button.set_sensitive(false);
    ui.stop_button.set_sensitive(false);
    ui.transcribe_button.set_sensitive(false);
    ui.translate_button.set_sensitive(false);
    ui.live_transcribe_button.set_sensitive(false);
    ui.live_translate_button.set_sensitive(false);
    ui.source_language_hint_entry.set_sensitive(false);
    ui.target_language_entry.set_sensitive(false);
}

fn set_idle_controls(ui: &SpeechUi, has_audio: bool) {
    ui.record_button.set_sensitive(true);
    ui.stop_button.set_sensitive(false);
    ui.transcribe_button.set_sensitive(has_audio);
    ui.translate_button.set_sensitive(has_audio);
    ui.live_transcribe_button.set_sensitive(true);
    ui.live_translate_button.set_sensitive(true);
    ui.source_language_hint_entry.set_sensitive(true);
    ui.target_language_entry.set_sensitive(true);
}

fn start_pw_record(path: &Path) -> std::io::Result<Child> {
    Command::new("pw-record")
        .args([
            "--raw",
            "--rate",
            "16000",
            "--channels",
            "1",
            "--format",
            "f32",
        ])
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
}
