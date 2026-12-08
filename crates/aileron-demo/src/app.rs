mod chat_compaction;
mod conversation;
mod frontends;
pub(crate) mod tool_demo;
mod tts;

use aileron_portal_client::{
    Client, GuidedInput, GuidedOutput, ModelPortal, Options as PortalOptions, Session, TextEvent,
    ToolCall, VisionDepthMap, VisionDetection, VisionMask, string_option as string_option_value,
};
use gtk4::prelude::*;
use libadwaita::prelude::*;
use libadwaita::{ApplicationWindow, HeaderBar, NavigationPage, NavigationView, ToolbarView};
use relm4::{ComponentParts, ComponentSender, RelmApp, SimpleComponent};
use serde::Deserialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tts::phrase_buffer::{PhraseBuffer, PhraseBufferConfig};
use tts::{CancellationToken, PcmFanout, PwPlayback, WavSink, run_ordered_synthesis};
use zbus::block_on;
use zbus::{OwnedVariant, Variant};

const APP_ID: &str = "io.github.razzeee.aileron.Demo";
static PORTAL: OnceLock<Client> = OnceLock::new();
static USE_BACKGROUND_EXECUTION: AtomicBool = AtomicBool::new(false);

fn text_shorthand_json(text: &str) -> String {
    serde_json::json!([{ "type": "input_text", "text": text }]).to_string()
}

fn portal_client() -> anyhow::Result<Client> {
    if let Some(client) = PORTAL.get() {
        return Ok(client.clone());
    }
    let client = block_on(Client::connect())?;
    if !Path::new("/.flatpak-info").exists()
        && let Err(error) = block_on(client.register_host_app(APP_ID))
    {
        tracing::debug!(%error, "Could not register Demo with the host portal");
    }
    Ok(PORTAL.get_or_init(|| client).clone())
}

fn create_session(
    portal: ModelPortal,
    use_case: &str,
    instructions: &str,
) -> anyhow::Result<Session> {
    block_on(portal_client()?.create_session(portal, "", use_case, instructions))
}

fn selected_execution_mode() -> &'static str {
    if USE_BACKGROUND_EXECUTION.load(Ordering::Relaxed) {
        "background"
    } else {
        "interactive"
    }
}

fn execution_options() -> PortalOptions {
    let mut options = HashMap::new();
    options.insert(
        "execution_mode".to_string(),
        string_option_value(selected_execution_mode()),
    );
    options
}

fn segment_options(points: Vec<VisionPointPromptDbus>) -> PortalOptions {
    let mut options = execution_options();
    let point_prompts = points
        .into_iter()
        .map(|point| (point.x, point.y, point.positive))
        .collect::<Vec<_>>();
    options.insert(
        "point_prompts".to_string(),
        OwnedVariant::try_from(Variant::from(point_prompts))
            .expect("point prompts are valid values"),
    );
    options.insert(
        "box_prompts".to_string(),
        OwnedVariant::try_from(Variant::from(Vec::<(f64, f64, f64, f64)>::new()))
            .expect("box prompts are valid values"),
    );
    options
}

fn generation_options(
    maximum_response_tokens: i64,
    source_language_hint: &str,
    target_language_hint: &str,
) -> PortalOptions {
    let mut options = execution_options();
    options.insert(
        "maximum_response_tokens".to_string(),
        OwnedVariant::from(maximum_response_tokens),
    );
    options.insert(
        "source_language_hint".to_string(),
        string_option_value(source_language_hint),
    );
    options.insert(
        "target_language_hint".to_string(),
        string_option_value(target_language_hint),
    );
    options
}

fn speech_options(source_language_hint: &str) -> PortalOptions {
    let mut options = execution_options();
    options.insert(
        "source_language_hint".to_string(),
        string_option_value(source_language_hint),
    );
    options
}

#[derive(Debug)]
pub enum AppMsg {}

pub struct AppModel;

pub struct AppWidgets;

pub fn run() {
    libadwaita::init().expect("failed to initialise libadwaita");
    gtk4::Window::set_default_icon_name(APP_ID);
    let app = RelmApp::new(APP_ID);
    app.run::<AppModel>(());
}

impl SimpleComponent for AppModel {
    type Init = ();
    type Input = AppMsg;
    type Output = ();
    type Widgets = AppWidgets;
    type Root = ApplicationWindow;

    fn init_root() -> Self::Root {
        ApplicationWindow::builder()
            .title("Aileron Demo")
            .default_width(840)
            .default_height(720)
            .width_request(360)
            .height_request(294)
            .build()
    }

    fn init(
        (): Self::Init,
        window: Self::Root,
        _sender: ComponentSender<Self>,
    ) -> ComponentParts<Self> {
        build_window(&window);
        ComponentParts {
            model: AppModel,
            widgets: AppWidgets,
        }
    }

    fn update(&mut self, msg: Self::Input, _sender: ComponentSender<Self>) {
        match msg {}
    }
}

fn build_window(window: &ApplicationWindow) {
    let mode = gio::SimpleAction::new_stateful(
        "background",
        None,
        &USE_BACKGROUND_EXECUTION
            .load(Ordering::Relaxed)
            .to_variant(),
    );
    mode.connect_change_state(|action, value| {
        if let Some(value) = value.and_then(|v| v.get::<bool>()) {
            USE_BACKGROUND_EXECUTION.store(value, Ordering::Relaxed);
            action.set_state(&value.to_variant());
        }
    });
    window.add_action(&mode);
    let menu = gio::Menu::new();
    menu.append(Some("Request Background Execution"), Some("win.background"));
    let navigation = NavigationView::builder()
        .hhomogeneous(false)
        .vhomogeneous(false)
        .build();
    let compact = libadwaita::Breakpoint::new(
        libadwaita::BreakpointCondition::parse("max-width: 620sp").unwrap(),
    );
    for (tag, title, child) in [
        (
            "overview",
            "Aileron Demo",
            frontends::overview::build_page(&compact),
        ),
        ("text", "Text", frontends::text::build_page()),
        ("speech", "Audio", frontends::speech::build_page()),
        ("vision", "Image", frontends::vision::build_page()),
        ("chat", "Conversation", frontends::chat::build_page()),
        ("reasoning", "Reasoning", frontends::reasoning::build_page()),
        ("tools", "Tool Calls", frontends::tool::build_page()),
        ("embed", "Embeddings", frontends::embedding::build_page()),
    ] {
        let header = HeaderBar::new();
        header.pack_end(
            &gtk4::MenuButton::builder()
                .icon_name("open-menu-symbolic")
                .tooltip_text("Main Menu")
                .menu_model(&menu)
                .build(),
        );
        let toolbar = ToolbarView::new();
        toolbar.add_top_bar(&header);
        toolbar.set_content(Some(&child));
        navigation.add(
            &NavigationPage::builder()
                .tag(tag)
                .title(title)
                .child(&toolbar)
                .build(),
        );
    }
    window.add_breakpoint(compact);
    window.set_content(Some(&navigation));
}

fn fetch_article_text(url: &str) -> anyhow::Result<String> {
    let response = reqwest::blocking::get(url)?.error_for_status()?;
    let html = response.text()?;
    Ok(strip_html(&html))
}

fn strip_html(html: &str) -> String {
    let mut s = html.to_string();
    for tag in &["script", "style"] {
        let open = format!("<{}", tag);
        let close = format!("</{}>", tag);
        let s_lower = s.to_ascii_lowercase();
        let mut out = String::with_capacity(s.len());
        let mut pos = 0;
        let bytes = s_lower.as_bytes();
        while pos < bytes.len() {
            if let Some(rel) = s_lower[pos..].find(open.as_str()) {
                out.push_str(&s[pos..pos + rel]);
                let after_open = pos + rel;
                if let Some(rel2) = s_lower[after_open..].find(close.as_str()) {
                    pos = after_open + rel2 + close.len();
                } else {
                    pos = bytes.len();
                }
            } else {
                out.push_str(&s[pos..]);
                break;
            }
        }
        s = out;
    }

    let block_close = [
        "</p>",
        "</div>",
        "</li>",
        "</h1>",
        "</h2>",
        "</h3>",
        "</h4>",
        "</article>",
        "</section>",
        "</header>",
        "</nav>",
    ];
    let mut output = String::with_capacity(s.len());
    let mut inside_tag = false;
    let mut tag_buf = String::new();
    for ch in s.chars() {
        match ch {
            '<' => {
                inside_tag = true;
                tag_buf.clear();
                tag_buf.push('<');
            }
            '>' => {
                inside_tag = false;
                tag_buf.push('>');
                let tb = tag_buf.to_lowercase();
                if block_close.iter().any(|t| tb.starts_with(t)) {
                    output.push('\n');
                } else {
                    output.push(' ');
                }
                tag_buf.clear();
            }
            _ if inside_tag => tag_buf.push(ch),
            _ => output.push(ch),
        }
    }

    let boilerplate_hints = ["cookie", "privacy", "login", "register", "newsletter"];
    let paragraphs: Vec<&str> = output
        .split('\n')
        .map(|p| p.trim())
        .filter(|p| !p.is_empty())
        .collect();

    let article_start = paragraphs
        .iter()
        .position(|p| {
            let lower = p.to_lowercase();
            p.len() > 200 && !boilerplate_hints.iter().any(|h| lower.contains(h))
        })
        .unwrap_or(0);

    paragraphs[article_start..]
        .iter()
        .flat_map(|p| [*p, "\n\n"])
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .pipe(decode_html_entities)
}

fn decode_html_entities(s: String) -> String {
    const NAMED: &[(&str, &str)] = &[
        ("&amp;", "&"),
        ("&lt;", "<"),
        ("&gt;", ">"),
        ("&quot;", "\""),
        ("&apos;", "'"),
        ("&nbsp;", " "),
        ("&mdash;", "—"),
        ("&ndash;", "–"),
        ("&laquo;", "«"),
        ("&raquo;", "»"),
        ("&hellip;", "…"),
        ("&copy;", "©"),
        ("&reg;", "®"),
        ("&trade;", "™"),
    ];

    let mut remaining = s.as_str();
    let mut out = String::with_capacity(s.len());
    while let Some(start) = remaining.find('&') {
        out.push_str(&remaining[..start]);
        let entity = &remaining[start..];
        if let Some(&(name, replacement)) = NAMED.iter().find(|(name, _)| entity.starts_with(name))
        {
            out.push_str(replacement);
            remaining = &entity[name.len()..];
            continue;
        }
        if let Some(number) = entity.strip_prefix("&#") {
            let (digits, radix) = number
                .strip_prefix(['x', 'X'])
                .map_or((number, 10), |s| (s, 16));
            let end = digits
                .find(|c: char| !c.is_ascii_alphanumeric())
                .unwrap_or(digits.len());
            if let Some(c) = u32::from_str_radix(&digits[..end], radix)
                .ok()
                .and_then(char::from_u32)
            {
                out.push(c);
            } else {
                out.push_str(if radix == 16 { "&#x" } else { "&#" });
                out.push_str(&digits[..end]);
            }
            remaining = digits[end..].strip_prefix(';').unwrap_or(&digits[end..]);
            continue;
        }
        out.push('&');
        remaining = &entity[1..];
    }
    out.push_str(remaining);
    out
}

trait Pipe: Sized {
    fn pipe<T>(self, f: impl FnOnce(Self) -> T) -> T {
        f(self)
    }
}
impl Pipe for String {}

enum DemoEvent {
    Phase(DemoPhase),
    Status(String),
    Token(String),
    Json(String),
    Text(String),
    Error(String),
    Done,
}

#[derive(Clone)]
struct SpeechOutput {
    wav_path: Option<PathBuf>,
    keep_partial: bool,
}

struct CancelOnDrop {
    token: CancellationToken,
    armed: bool,
}

impl CancelOnDrop {
    fn new(token: CancellationToken) -> Self {
        Self { token, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if self.armed {
            self.token.cancel();
        }
    }
}

enum ChatEvent {
    SessionReady(Arc<Session>),
    ContextFull(ChatRecovery),
    SummaryReady(chat_compaction::Summary),
    Draft(String),
    Response(GuidedChatResponse),
    Error(String),
    Interrupted,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ChatRecovery {
    ShortenDraft,
    MessageOnly,
    CanSummarize,
    EditSummary,
}

#[derive(Clone, Default)]
enum ChatAction {
    #[default]
    Send,
    MessageOnly,
    Summarize,
    Review(chat_compaction::Summary),
    WithSummary(chat_compaction::Summary),
}

#[derive(Clone)]
struct ChatMessage {
    role: String,
    content: String,
}

#[derive(Deserialize)]
struct GuidedChatResponse {
    answer: String,
    memory: String,
    #[serde(rename = "confidence")]
    _confidence: i64,
}

#[derive(Clone)]
enum DemoMode {
    Summarize,
    Translate(String),
    Rephrase,
    Classify,
    Extract,
    Analyze,
}

impl DemoMode {
    fn labels() -> [&'static str; 6] {
        [
            DemoMode::Summarize.ready_label(),
            "Translate",
            DemoMode::Rephrase.ready_label(),
            DemoMode::Classify.ready_label(),
            DemoMode::Extract.ready_label(),
            DemoMode::Analyze.ready_label(),
        ]
    }

    fn index(&self) -> u32 {
        match self {
            DemoMode::Summarize => 0,
            DemoMode::Translate(_) => 1,
            DemoMode::Rephrase => 2,
            DemoMode::Classify => 3,
            DemoMode::Extract => 4,
            DemoMode::Analyze => 5,
        }
    }

    fn from_index(index: u32, target_language: &str) -> Option<Self> {
        match index {
            0 => Some(DemoMode::Summarize),
            1 => Some(DemoMode::Translate(target_language.trim().to_owned())),
            2 => Some(DemoMode::Rephrase),
            3 => Some(DemoMode::Classify),
            4 => Some(DemoMode::Extract),
            5 => Some(DemoMode::Analyze),
            _ => None,
        }
    }

    fn ready_label(&self) -> &'static str {
        match self {
            DemoMode::Summarize => "Summarize",
            DemoMode::Translate(_) => "Translate",
            DemoMode::Rephrase => "Rephrase",
            DemoMode::Classify => "Classify",
            DemoMode::Extract => "Extract JSON",
            DemoMode::Analyze => "Analyze",
        }
    }

    fn busy_label(&self) -> &'static str {
        match self {
            DemoMode::Summarize => "Summarizing...",
            DemoMode::Translate(_) => "Translating...",
            DemoMode::Rephrase => "Rephrasing...",
            DemoMode::Classify => "Classifying...",
            DemoMode::Extract => "Extracting JSON...",
            DemoMode::Analyze => "Analyzing...",
        }
    }

    fn initial_title(&self) -> &'static str {
        match self {
            DemoMode::Summarize => "Creating summary session",
            DemoMode::Translate(_) => "Creating translation session",
            DemoMode::Rephrase => "Creating rephrase session",
            DemoMode::Classify => "Creating classification session",
            DemoMode::Extract => "Creating extraction session",
            DemoMode::Analyze => "Creating analysis session",
        }
    }

    fn initial_detail(&self) -> &'static str {
        match self {
            DemoMode::Summarize => "Opening a language.summarize session through the portal...",
            DemoMode::Translate(_) => "Opening a language.translate session through the portal...",
            DemoMode::Rephrase => "Opening a language.rephrase session through the portal...",
            DemoMode::Classify => "Opening a language.classify session through the portal...",
            DemoMode::Extract => "Opening a language.extract session through the portal...",
            DemoMode::Analyze => "Opening a language.analyze session through the portal...",
        }
    }

    fn complete_title(&self) -> &'static str {
        match self {
            DemoMode::Summarize => "Summary complete",
            DemoMode::Translate(_) => "Translation complete",
            DemoMode::Rephrase => "Rephrase complete",
            DemoMode::Classify => "Classification complete",
            DemoMode::Extract => "Extract JSON complete",
            DemoMode::Analyze => "Analysis complete",
        }
    }

    fn complete_detail(&self) -> &'static str {
        match self {
            DemoMode::Summarize => "The local model finished streaming its response.",
            DemoMode::Translate(_) | DemoMode::Rephrase | DemoMode::Analyze => {
                "The local model returned the task result through StreamResponse."
            }
            DemoMode::Classify => "The local model returned decisions and probabilities.",
            DemoMode::Extract => {
                "The daemon validated the model output against the generated schema."
            }
        }
    }

    fn use_case(&self) -> &'static str {
        match self {
            DemoMode::Summarize => "language.summarize",
            DemoMode::Translate(_) => "language.translate",
            DemoMode::Rephrase => "language.rephrase",
            DemoMode::Classify => "language.classify",
            DemoMode::Extract => "language.extract",
            DemoMode::Analyze => "language.analyze",
        }
    }

    fn instructions(&self) -> &'static str {
        match self {
            DemoMode::Summarize => "You summarize user-provided text clearly and concisely.",
            DemoMode::Translate(_) => "You translate text accurately while preserving meaning.",
            DemoMode::Rephrase => "You rewrite text clearly while preserving meaning.",
            DemoMode::Classify => "",
            DemoMode::Extract => "You extract concise, factual summary data as valid JSON.",
            DemoMode::Analyze => "You analyze text carefully and explain the important findings.",
        }
    }

    fn prompt(&self, text: &str) -> String {
        let trimmed = &text[..text.floor_char_boundary(8192)];
        match self {
            DemoMode::Summarize => format!(
                "Summarize the following article in 3-5 sentences. Return only the summary. Do not repeat or answer the instruction/question:\n\n{trimmed}"
            ),
            DemoMode::Translate(target_language) => format!(
                "Translate the following text into {target_language}. Preserve names, numbers, formatting intent, and tone. Return only the translation:\n\n{trimmed}"
            ),
            DemoMode::Rephrase => format!(
                "Rephrase the following text to be clearer and more direct. Preserve the original meaning and important details. Return only the rewritten text:\n\n{trimmed}"
            ),
            DemoMode::Classify => trimmed.to_string(),
            DemoMode::Extract => format!(
                "Return only a valid JSON object with summary, key_points, and confidence. Do not include markdown, commentary, or prose outside the JSON. Summarize this article as structured data. Keep the summary short, include 3-5 key points, and set confidence from 0 to 100:\n\n{trimmed}"
            ),
            DemoMode::Analyze => format!(
                "Analyze the following text. Identify the main claim, supporting evidence, assumptions, and any risks or open questions. Keep the answer concise:\n\n{trimmed}"
            ),
        }
    }
}

enum DemoPhase {
    CreatingSession,
    WaitingForModel,
    RequestingStream,
    RequestingGuided,
    RequestingResponse,
}

impl DemoPhase {
    fn title(&self) -> &'static str {
        match self {
            DemoPhase::CreatingSession => "Creating session",
            DemoPhase::WaitingForModel => "Loading model",
            DemoPhase::RequestingStream => "Starting response",
            DemoPhase::RequestingGuided => "Requesting guided JSON",
            DemoPhase::RequestingResponse => "Requesting response",
        }
    }

    fn detail(&self) -> &'static str {
        match self {
            DemoPhase::CreatingSession => "Asking the portal to open a language model session...",
            DemoPhase::WaitingForModel => "Starting the local container if the model is cold...",
            DemoPhase::RequestingStream => "Sending the prompt and waiting for the first token...",
            DemoPhase::RequestingGuided => "Sending field guides and waiting for validated JSON...",
            DemoPhase::RequestingResponse => "Sending the prompt and waiting for the result...",
        }
    }

    fn is_active(&self) -> bool {
        true
    }
}

enum SpeechEvent {
    Phase(SpeechPhase),
    Transcript(String),
    AppendTranscript(String),
    Error(String),
    Done,
}

const LIVE_SPEECH_MIN_CHUNK_BYTES: u64 = 4 * 16_000 * 4;
const LIVE_SPEECH_POLL_MS: u64 = 500;

enum SpeechPhase {
    CreatingSession,
    LoadingModel,
    Transcribing,
    Translating,
    LiveRecording,
    LiveChunk,
    Finalizing,
}

impl SpeechPhase {
    fn title(&self) -> &'static str {
        match self {
            SpeechPhase::CreatingSession => "Creating Speech session",
            SpeechPhase::LoadingModel => "Loading Speech model",
            SpeechPhase::Transcribing => "Processing audio",
            SpeechPhase::Translating => "Translating transcript",
            SpeechPhase::LiveRecording => "Live speech processing",
            SpeechPhase::LiveChunk => "Processing live audio",
            SpeechPhase::Finalizing => "Finalizing transcript",
        }
    }

    fn detail(&self) -> &'static str {
        match self {
            SpeechPhase::CreatingSession => "Opening a Speech session through the portal...",
            SpeechPhase::LoadingModel => "Starting the local Speech container if it is cold...",
            SpeechPhase::Transcribing => "Sending recorded microphone audio to the Speech model...",
            SpeechPhase::Translating => "Sending the transcript to the text translation model...",
            SpeechPhase::LiveRecording => {
                "Recording microphone audio. Interim text may change after the final pass."
            }
            SpeechPhase::LiveChunk => "Sending the newest audio chunk for provisional text...",
            SpeechPhase::Finalizing => {
                "Replacing provisional chunks with one full-recording pass..."
            }
        }
    }
}

enum VisionEvent {
    Phase(VisionPhase),
    Description(String),
    Ocr(String),
    Detections(Vec<VisionDetection>),
    Masks(Vec<VisionMask>),
    Depth(VisionDepthMap),
    Error(String),
    Done,
}

enum VisionPhase {
    CreatingSession,
    LoadingModel,
    Describing,
    Ocr,
    Detecting,
    Segmenting,
    Depth,
}

impl VisionPhase {
    fn title(&self) -> &'static str {
        match self {
            VisionPhase::CreatingSession => "Creating vision session",
            VisionPhase::LoadingModel => "Loading vision model",
            VisionPhase::Describing => "Describing image",
            VisionPhase::Ocr => "Extracting text",
            VisionPhase::Detecting => "Detecting objects",
            VisionPhase::Segmenting => "Segmenting image",
            VisionPhase::Depth => "Estimating depth",
        }
    }

    fn detail(&self) -> &'static str {
        match self {
            VisionPhase::CreatingSession => "Opening a vision session through the portal...",
            VisionPhase::LoadingModel => "Starting the local vision container if it is cold...",
            VisionPhase::Describing => "Sending image bytes to the vision model...",
            VisionPhase::Ocr => "Asking the vision model to extract text from the image...",
            VisionPhase::Detecting => "Asking the vision model for normalized object boxes...",
            VisionPhase::Segmenting => "Asking the vision model for prompted object masks...",
            VisionPhase::Depth => "Asking the vision model for a dense depth map...",
        }
    }
}

#[derive(Debug, Clone)]
struct VisionPointPromptDbus {
    x: f64,
    y: f64,
    positive: bool,
}

enum EmbedEvent {
    Phase(EmbedPhase),
    Embedding(Vec<f64>),
    Error(String),
    Done,
}

enum EmbedPhase {
    CreatingSession,
    LoadingModel,
    Embedding,
}

impl EmbedPhase {
    fn title(&self) -> &'static str {
        match self {
            EmbedPhase::CreatingSession => "Creating embedding session",
            EmbedPhase::LoadingModel => "Loading embedding model",
            EmbedPhase::Embedding => "Computing embedding",
        }
    }

    fn detail(&self) -> &'static str {
        match self {
            EmbedPhase::CreatingSession => "Opening a language.embed session through the portal...",
            EmbedPhase::LoadingModel => "Starting the local model container if it is cold...",
            EmbedPhase::Embedding => "Sending text to the model for embedding...",
        }
    }
}

fn temp_audio_path() -> PathBuf {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or_default();
    std::env::temp_dir().join(format!("aileron-demo-asr-{now}.f32le"))
}

fn friendly_error(error: &anyhow::Error) -> String {
    friendly_error_text(&error.to_string())
}

fn friendly_error_text(message: &str) -> String {
    if let Some(start) = message.find("reason: \"") {
        let rest = &message[start + "reason: \"".len()..];
        let mut out = String::new();
        let mut escaped = false;
        for ch in rest.chars() {
            if escaped {
                match ch {
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    '\\' => out.push('\\'),
                    '"' => out.push('"'),
                    other => out.push(other),
                }
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                break;
            } else {
                out.push(ch);
            }
        }
        if !out.trim().is_empty() {
            return concise_error(&out);
        }
    }

    concise_error(message)
}

fn concise_error(message: &str) -> String {
    if message == "app id is required" {
        return format!(
            "The portal could not identify Aileron Demo. Install its {APP_ID}.desktop entry and relaunch the demo."
        );
    }

    if message.contains("org.freedesktop.portal.Desktop")
        && message.contains("activation request failed: unknown unit")
    {
        return "xdg-desktop-portal is not available for D-Bus activation. Install and start the patched xdg-desktop-portal with the Aileron portal interfaces enabled.".to_string();
    }

    if (message.contains("org.freedesktop.DBus.Error.UnknownInterface")
        || message.contains("org.freedesktop.DBus.Error.UnknownMethod"))
        && let Some(interface) = [
            ModelPortal::Language.interface(),
            ModelPortal::SpokenLanguage.interface(),
            ModelPortal::Vision.interface(),
        ]
        .into_iter()
        .find(|interface| message.contains(interface))
    {
        return format!(
            "The running portal does not support this call on {interface}. Start the patched xdg-desktop-portal with Language1,SpokenLanguage1,Vision1 in XDG_DESKTOP_PORTAL_ENABLE_EXPERIMENTAL."
        );
    }

    if message.contains("huggingface.co") && message.contains("ggml-") {
        return "Speech model is missing from the assigned container image. The container tried to download a Whisper model from Hugging Face, but Aileron starts inference containers with networking disabled. Rebuild or assign a Speech image that has the Whisper model baked into /model.".to_string();
    }

    message.to_string()
}

fn summarize_streaming(
    text: &str,
    tx: std::sync::mpsc::Sender<DemoEvent>,
    speech_output: Option<SpeechOutput>,
    cancel: CancellationToken,
) -> anyhow::Result<()> {
    let mut cancel_on_drop = CancelOnDrop::new(cancel.clone());
    tx.send(DemoEvent::Phase(DemoPhase::CreatingSession))?;
    let session = create_session(
        ModelPortal::Language,
        DemoMode::Summarize.use_case(),
        DemoMode::Summarize.instructions(),
    )?;
    tx.send(DemoEvent::Phase(DemoPhase::WaitingForModel))?;
    let input_json = text_shorthand_json(&DemoMode::Summarize.prompt(text));

    let speech_worker = speech_output.map(|output| {
        let speech_cancel = cancel.clone();
        let speech_status = tx.clone();
        tts::SpeechWorker::start(move |phrase_rx| {
            let synthesizer = tts::SpielSpeaker::new()?;
            let mut sinks: Vec<Box<dyn tts::PcmSink>> = vec![Box::new(PwPlayback::new())];
            if let Some(path) = output.wav_path {
                sinks.push(Box::new(WavSink::new(path)));
            }
            speech_status.send(DemoEvent::Status(
                "Waiting for the first phrase to read aloud...".into(),
            ))?;
            run_ordered_synthesis(
                phrase_rx,
                synthesizer,
                PcmFanout::new(sinks, 8),
                speech_cancel,
                output.keep_partial,
            )
        })
    });

    let options = generation_options(512, "", "");
    tx.send(DemoEvent::Phase(DemoPhase::RequestingStream))?;
    let phrase_buffer = std::cell::RefCell::new(
        speech_worker
            .as_ref()
            .map(|_| PhraseBuffer::new(PhraseBufferConfig::default())),
    );
    block_on(async {
        let response = session.respond(&input_json, &[], options, |event| {
            match event {
                TextEvent::Loading(message) => tx.send(DemoEvent::Status(message))?,
                TextEvent::Token { text, done } => {
                    tx.send(DemoEvent::Token(text.clone()))?;
                    if let (Some(buffer), Some(worker)) =
                        (phrase_buffer.borrow_mut().as_mut(), &speech_worker)
                    {
                        let now = Instant::now();
                        let mut phrases = buffer.push(&text, now);
                        if done {
                            phrases.extend(buffer.finish(now));
                        }
                        for phrase in phrases {
                            worker.queue(phrase.text);
                        }
                    }
                }
                TextEvent::Reasoning(_) => {}
            }
            Ok(())
        });
        tokio::pin!(response);
        loop {
            if cancel.is_cancelled() {
                anyhow::bail!("language and speech request cancelled");
            }
            if speech_worker
                .as_ref()
                .is_some_and(tts::SpeechWorker::is_finished)
            {
                break;
            }
            let wait = phrase_buffer
                .borrow()
                .as_ref()
                .and_then(PhraseBuffer::deadline)
                .map(|deadline| deadline.saturating_duration_since(Instant::now()))
                .unwrap_or(Duration::from_millis(50))
                .min(Duration::from_millis(50));
            tokio::select! {
                result = &mut response => { result?; break; }
                _ = tokio::time::sleep(wait) => {
                    if let (Some(buffer), Some(worker)) = (phrase_buffer.borrow_mut().as_mut(), &speech_worker) {
                        for phrase in buffer.flush_due(Instant::now()) {
                            worker.queue(phrase.text);
                        }
                    }
                }
            }
        }
        anyhow::Ok(())
    })?;

    if let Some(worker) = speech_worker {
        worker.finish()?;
    }
    block_on(session.close())?;
    cancel_on_drop.disarm();
    tx.send(DemoEvent::Done)?;
    Ok(())
}

fn stream_language_text(
    session_handle: &Session,
    prompt: &str,
    options: PortalOptions,
    token_tx: Option<std::sync::mpsc::Sender<DemoEvent>>,
) -> anyhow::Result<String> {
    let mut content = String::new();
    block_on(
        session_handle.respond(&text_shorthand_json(prompt), &[], options, |event| {
            if let TextEvent::Token { text, .. } = event {
                content.push_str(&text);
                if let Some(tx) = &token_tx {
                    tx.send(DemoEvent::Token(text))?;
                }
            }
            Ok(())
        }),
    )?;
    Ok(content)
}

fn stream_guided(
    session: &Session,
    input: GuidedInput<'_>,
    options: PortalOptions,
    snapshot: impl FnMut(&str) -> anyhow::Result<()>,
) -> anyhow::Result<(String, Vec<ToolCall>)> {
    match block_on(session.guided(input, options, snapshot))? {
        GuidedOutput::Snapshot(text) => Ok((text, Vec::new())),
        GuidedOutput::ToolCalls(calls) => Ok((String::new(), calls)),
    }
}

fn extract_guided(text: &str, tx: std::sync::mpsc::Sender<DemoEvent>) -> anyhow::Result<()> {
    tx.send(DemoEvent::Phase(DemoPhase::CreatingSession))?;
    let session_handle = create_session(
        ModelPortal::Language,
        DemoMode::Extract.use_case(),
        DemoMode::Extract.instructions(),
    )?;

    let prompt = DemoMode::Extract.prompt(text);
    let fields = vec![
        (
            "summary".to_string(),
            "string".to_string(),
            "A concise one-paragraph summary".to_string(),
            true,
        ),
        (
            "key_points".to_string(),
            "string_array".to_string(),
            "Three to five important points from the article".to_string(),
            true,
        ),
        (
            "confidence".to_string(),
            "integer".to_string(),
            "Confidence score from 0 to 100".to_string(),
            true,
        ),
    ];
    let options = generation_options(512, "", "");

    tx.send(DemoEvent::Phase(DemoPhase::WaitingForModel))?;
    tx.send(DemoEvent::Phase(DemoPhase::RequestingGuided))?;
    let input = GuidedInput {
        prompt: &prompt,
        fields: &fields,
        ..Default::default()
    };
    let (content, _) = stream_guided(&session_handle, input, options, |snapshot| {
        tx.send(DemoEvent::Json(snapshot.to_owned()))?;
        Ok(())
    })?;
    let pretty = serde_json::from_str::<serde_json::Value>(&content)
        .ok()
        .and_then(|value| serde_json::to_string_pretty(&value).ok())
        .unwrap_or(content);
    tx.send(DemoEvent::Json(pretty))?;

    block_on(session_handle.close())?;
    tx.send(DemoEvent::Done)?;
    Ok(())
}

fn classify_text(text: &str, tx: std::sync::mpsc::Sender<DemoEvent>) -> anyhow::Result<()> {
    tx.send(DemoEvent::Phase(DemoPhase::CreatingSession))?;
    let session_handle = create_session(
        ModelPortal::Language,
        DemoMode::Classify.use_case(),
        DemoMode::Classify.instructions(),
    )?;

    let result = (|| -> anyhow::Result<String> {
        let questions = serde_json::json!({
            "intent": {"type":"choice", "instructions":"What is the main purpose of this text?",
                "criteria":{"inform":"Report facts or news","persuade":"Advocate a position",
                    "request":"Ask the reader for something","other":"None of the above"}},
            "warning": {"type":"noul", "instructions":"Does the text warn the reader of a risk?"},
            "urgency": {"type":"score", "instructions":"How quickly does the reader need to act?",
                "criteria":["No action needed", "Can wait", "Act now"]}
        });
        tx.send(DemoEvent::Phase(DemoPhase::RequestingResponse))?;
        let answers =
            block_on(session_handle.classify(text, &questions.to_string(), execution_options()))?;
        let answers: serde_json::Value = serde_json::from_str(&answers)?;
        Ok(serde_json::to_string_pretty(&answers)?)
    })();
    let closed = block_on(session_handle.close());
    tx.send(DemoEvent::Json(result?))?;
    closed?;
    tx.send(DemoEvent::Done)?;
    Ok(())
}

fn respond_text_task(
    mode: DemoMode,
    text: &str,
    tx: std::sync::mpsc::Sender<DemoEvent>,
) -> anyhow::Result<()> {
    tx.send(DemoEvent::Phase(DemoPhase::CreatingSession))?;
    let session_handle =
        create_session(ModelPortal::Language, mode.use_case(), mode.instructions())?;

    tx.send(DemoEvent::Phase(DemoPhase::WaitingForModel))?;
    tx.send(DemoEvent::Phase(DemoPhase::RequestingResponse))?;
    let target_language = match &mode {
        DemoMode::Translate(language) => language.as_str(),
        _ => "",
    };
    let options = generation_options(512, "", target_language);
    let content = stream_language_text(
        &session_handle,
        &mode.prompt(text),
        options,
        Some(tx.clone()),
    )?;
    tx.send(DemoEvent::Text(content))?;

    block_on(session_handle.close())?;
    tx.send(DemoEvent::Done)?;
    Ok(())
}

fn is_session_not_found_message(message: &str) -> bool {
    message.contains("aileron.Inference.SessionNotFound")
        || message.contains("aileron.Inference.SessionNotFound_Args")
        || message.contains("SessionNotFound_Args")
}

fn guided_chat_turn(
    turn: conversation::ChatTurn,
    tx: std::sync::mpsc::Sender<ChatEvent>,
) -> anyhow::Result<()> {
    let conversation::ChatTurn {
        existing_session,
        memory,
        messages,
        image,
        action,
        summary,
    } = turn;
    let used_existing_session = existing_session.is_some();

    let create_chat_session = || -> anyhow::Result<Arc<Session>> {
        let handle = create_session(
            ModelPortal::Language,
            "language.extract",
            "You answer chat turns and extract only durable user memory as guided JSON.",
        )?;
        let handle = Arc::new(handle);
        tx.send(ChatEvent::SessionReady(handle.clone()))?;
        Ok(handle)
    };

    let mut session_handle = match existing_session {
        Some(session) => session,
        None => create_chat_session()?,
    };

    let fields = vec![
        (
            "answer".to_string(),
            "string".to_string(),
            "A concise, helpful answer to the user's latest message".to_string(),
            true,
        ),
        (
            "memory".to_string(),
            "string".to_string(),
            "One durable fact or preference to remember for future turns, or an empty string if there is nothing worth remembering".to_string(),
            true,
        ),
        (
            "confidence".to_string(),
            "integer".to_string(),
            "Confidence score from 0 to 100 for the answer".to_string(),
            true,
        ),
    ];
    let image_mime_type = image.as_deref().map(image_mime_type).unwrap_or("image/png");
    let make_prompt = |memory: &[String], messages: &[ChatMessage], summary: &str| {
        let text_prompt = guided_chat_prompt(memory, messages, summary);
        if image.is_some() {
            serde_json::json!([
                { "type": "input_text", "text": text_prompt },
                { "type": "input_image", "fd_index": 0, "mime_type": image_mime_type }
            ])
            .to_string()
        } else {
            text_prompt
        }
    };
    let media = chat_media_files(image.as_deref())?;
    let options = generation_options(512, "", "");
    let base = GuidedInput {
        fields: &fields,
        media: &media,
        ..Default::default()
    };
    let fits = |session: &Session, prompt: &str| {
        block_on(session.guided_request_fits(&GuidedInput { prompt, ..base }, options.clone()))
    };
    let send_turn = |session: &Session| -> anyhow::Result<()> {
        let draft = &messages[messages.len() - 1..];
        let draft_prompt = || make_prompt(&[], draft, "");
        let history = &messages[..messages.len() - 1];
        let recent_start = history
            .iter()
            .rposition(|message| message.role == "user")
            .unwrap_or(0);
        let recovery = || -> anyhow::Result<ChatRecovery> {
            if matches!(action, ChatAction::MessageOnly) || !fits(session, &draft_prompt())? {
                return Ok(ChatRecovery::ShortenDraft);
            }
            if let ChatAction::WithSummary(reviewed) | ChatAction::Review(reviewed) = &action
                && fits(
                    session,
                    &make_prompt(
                        &memory[reviewed.covered_memories..],
                        &messages[reviewed.covered_messages..],
                        ".",
                    ),
                )?
            {
                return Ok(ChatRecovery::EditSummary);
            }
            let has_older_records = recent_start > summary.covered_messages
                || memory.len() > summary.covered_memories
                || !summary.text.is_empty()
                || matches!(action, ChatAction::WithSummary(_) | ChatAction::Review(_));
            if has_older_records
                && fits(session, &make_prompt(&[], &messages[recent_start..], "."))?
            {
                Ok(ChatRecovery::CanSummarize)
            } else {
                Ok(ChatRecovery::MessageOnly)
            }
        };
        let summary_prompt = |summary: &chat_compaction::Summary| {
            make_prompt(
                &memory[summary.covered_memories..],
                &messages[summary.covered_messages..],
                &summary.text,
            )
        };
        if let ChatAction::Review(proposal) = &action {
            let available = recovery()?;
            tx.send(if available == ChatRecovery::EditSummary {
                ChatEvent::SummaryReady(proposal.clone())
            } else {
                ChatEvent::ContextFull(available)
            })?;
            return Ok(());
        }
        if matches!(action, ChatAction::Summarize) {
            let available = recovery()?;
            if available != ChatRecovery::CanSummarize {
                tx.send(ChatEvent::ContextFull(available))?;
                return Ok(());
            }
            let proposed = chat_compaction::summarize(
                &summary,
                &history[..recent_start],
                &memory,
                |candidate| fits(session, &summary_prompt(candidate)),
            )?;
            tx.send(match proposed {
                Some(summary) => ChatEvent::SummaryReady(summary),
                None => ChatEvent::ContextFull(ChatRecovery::MessageOnly),
            })?;
            return Ok(());
        }
        let prompt = match &action {
            ChatAction::MessageOnly => draft_prompt(),
            ChatAction::WithSummary(reviewed) => summary_prompt(reviewed),
            _ => summary_prompt(&summary),
        };
        if !matches!(action, ChatAction::Send) && !fits(session, &prompt)? {
            tx.send(ChatEvent::ContextFull(recovery()?))?;
            return Ok(());
        }
        let generated = stream_guided(
            session,
            GuidedInput {
                prompt: &prompt,
                ..base
            },
            options.clone(),
            |snapshot| {
                if let Some(answer) = guided_chat_answer_draft(snapshot) {
                    tx.send(ChatEvent::Draft(answer))?;
                }
                Ok(())
            },
        );
        let (content, _) = match generated {
            Err(error)
                if error
                    .downcast_ref::<aileron_portal_client::PortalError>()
                    .is_some_and(|error| error.context_window_exceeded()) =>
            {
                tx.send(ChatEvent::ContextFull(recovery()?))?;
                return Ok(());
            }
            other => other?,
        };
        tx.send(ChatEvent::Response(serde_json::from_str(&content)?))?;
        Ok(())
    };
    match send_turn(&session_handle) {
        Err(e) if used_existing_session && is_session_not_found_message(&e.to_string()) => {
            session_handle = create_chat_session()?;
            send_turn(&session_handle)
        }
        result => result,
    }
}

fn chat_media_files(image: Option<&[u8]>) -> anyhow::Result<Vec<std::fs::File>> {
    image
        .map(media_file_from_bytes)
        .transpose()
        .map(|file| file.into_iter().collect())
}

fn image_mime_type(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
        "image/png"
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        "image/jpeg"
    } else {
        "image/png"
    }
}

fn guided_chat_prompt(memory: &[String], messages: &[ChatMessage], summary: &str) -> String {
    let mut prompt = String::from(
        "Answer the latest user message using the conversation and memory below. Return only the guided JSON fields. Add memory only for durable user facts, preferences, goals, or constraints that would be useful in later turns; otherwise return an empty memory string.\n\nMemory:\n",
    );

    if memory.is_empty() {
        prompt.push_str("- None\n");
    } else {
        for item in memory.iter().rev().take(12).rev() {
            prompt.push_str("- ");
            prompt.push_str(item);
            prompt.push('\n');
        }
    }

    let messages = if summary.is_empty() {
        &messages[messages.len().saturating_sub(12)..]
    } else {
        prompt.push_str("\nSummary of earlier messages:\n");
        prompt.push_str(summary);
        messages
    };
    prompt.push_str("\nConversation:\n");
    for message in messages {
        prompt.push_str(&message.role);
        prompt.push_str(": ");
        prompt.push_str(&message.content);
        prompt.push('\n');
    }

    prompt
}

fn guided_chat_answer_draft(snapshot: &str) -> Option<String> {
    let answer = serde_json::from_str::<serde_json::Value>(snapshot)
        .ok()
        .and_then(|value| {
            value
                .get("answer")
                .and_then(|answer| answer.as_str())
                .map(str::to_string)
        })
        .or_else(|| partial_json_string_field(snapshot, "answer"))?;
    let answer = answer.trim().to_string();
    if answer.is_empty() {
        None
    } else {
        Some(answer)
    }
}

fn partial_json_string_field(input: &str, field: &str) -> Option<String> {
    let needle = format!("\"{field}\"");
    let field_start = input.find(&needle)?;
    let after_field = &input[field_start + needle.len()..];
    let colon = after_field.find(':')?;
    let after_colon = after_field[colon + 1..].trim_start();
    let mut chars = after_colon.chars();
    if chars.next()? != '"' {
        return None;
    }

    let mut value = String::new();
    let mut escaped = false;
    for ch in chars {
        if escaped {
            match ch {
                'n' => value.push('\n'),
                'r' => value.push('\r'),
                't' => value.push('\t'),
                '"' => value.push('"'),
                '\\' => value.push('\\'),
                '/' => value.push('/'),
                other => value.push(other),
            }
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == '"' {
            break;
        } else {
            value.push(ch);
        }
    }

    Some(value)
}

#[derive(Clone, Copy)]
enum SpeechTranscriptMode {
    Replace,
    Append,
}

#[derive(Default)]
struct SpeakerTranscript {
    text: String,
    speakers: Vec<i64>,
}

impl SpeakerTranscript {
    fn append(&mut self, text: &str, spans: &[aileron_portal_client::SpeakerSpan]) {
        if text.is_empty() {
            return;
        }
        let mut speakers: Vec<_> = spans.iter().map(|span| span.speaker_id).collect();
        speakers.sort_unstable();
        speakers.dedup();
        if self.speakers == speakers {
            self.text.push_str(text);
            return;
        }
        if !self.text.is_empty() {
            self.text.push_str("\n\n");
        }
        if !speakers.is_empty() {
            self.text.push_str(if speakers.len() == 1 {
                "Speaker "
            } else {
                "Speakers "
            });
            let labels: Vec<_> = speakers
                .iter()
                .map(|id| (i128::from(*id) + 1).to_string())
                .collect();
            self.text.push_str(&labels.join(", "));
            self.text.push_str(": ");
        }
        self.text.push_str(text.trim_start());
        self.speakers = speakers;
    }
}

fn process_speech_recording(
    path: &Path,
    source_language_hint: &str,
    target_language: Option<&str>,
    stop: Option<&AtomicBool>,
    tx: std::sync::mpsc::Sender<SpeechEvent>,
) -> anyhow::Result<()> {
    let target_language = target_language.map(str::trim);
    let native_english = target_language.is_some_and(|target| {
        target.is_empty()
            || target.eq_ignore_ascii_case("English")
            || target.eq_ignore_ascii_case("en")
    });
    let (speech_use_case, instructions) = if native_english {
        (
            "speech.translate",
            "Translate the provided audio into English accurately.",
        )
    } else {
        (
            "speech.transcribe",
            "Transcribe the provided audio accurately.",
        )
    };

    tx.send(SpeechEvent::Phase(SpeechPhase::CreatingSession))?;
    let session = create_session(ModelPortal::SpokenLanguage, speech_use_case, instructions)?;
    let mut text_session = None;
    let result: anyhow::Result<()> = (|| {
        if let Some(target) = target_language.filter(|_| !native_english) {
            text_session = Some((
                create_session(
                    ModelPortal::Language,
                    "language.translate",
                    "Translate the supplied transcript. Preserve its meaning, names, numbers, and tone. Return only the translation.",
                )
                .map_err(|error| anyhow::anyhow!("Could not open a text translation session for {target}: {error}"))?,
                target,
            ));
        }

        let process_audio = |audio: &[u8], mode: SpeechTranscriptMode| -> anyhow::Result<()> {
            let audio_file = media_file_from_bytes(audio)?;
            let mut transcript = SpeakerTranscript::default();
            block_on(session.transcribe_segments(
                &audio_file,
                speech_options(source_language_hint),
                |segment| {
                    if segment.text.is_empty() {
                        return Ok(());
                    }
                    let spans = if matches!(mode, SpeechTranscriptMode::Replace)
                        && target_language.is_none()
                    {
                        segment.speaker_spans.as_deref().unwrap_or_default()
                    } else {
                        &[]
                    };
                    transcript.append(&segment.text, spans);
                    if text_session.is_none() {
                        mode.send(&tx, &segment.text, &transcript.text)?;
                    }
                    Ok(())
                },
            ))?;
            if let Some((language_session, target)) = &text_session
                && !transcript.text.trim().is_empty()
            {
                tx.send(SpeechEvent::Phase(SpeechPhase::Translating))?;
                let translation = stream_language_text(
                    language_session,
                    &transcript.text,
                    generation_options(4096, source_language_hint, target),
                    None,
                )?;
                let translation = translation.trim();
                anyhow::ensure!(!translation.is_empty(), "Text translation returned no text");
                match mode {
                    SpeechTranscriptMode::Append => {
                        mode.send(&tx, &format!(" {translation}"), "")?
                    }
                    SpeechTranscriptMode::Replace => mode.send(&tx, "", translation)?,
                };
            }
            Ok(())
        };

        if let Some(stop) = stop {
            tx.send(SpeechEvent::Phase(SpeechPhase::LiveRecording))?;
            let mut offset = 0_u64;
            while !stop.load(Ordering::Acquire) {
                let len = match std::fs::metadata(path) {
                    Ok(metadata) => metadata.len(),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        std::thread::sleep(Duration::from_millis(LIVE_SPEECH_POLL_MS));
                        continue;
                    }
                    Err(error) => return Err(error.into()),
                };
                let aligned_len = len - (len % 4);
                if aligned_len.saturating_sub(offset) >= LIVE_SPEECH_MIN_CHUNK_BYTES {
                    let chunk = read_audio_range(path, offset, aligned_len)?;
                    offset = aligned_len;
                    tx.send(SpeechEvent::Phase(SpeechPhase::LiveChunk))?;
                    process_audio(&chunk, SpeechTranscriptMode::Append)?;
                    tx.send(SpeechEvent::Phase(SpeechPhase::LiveRecording))?;
                }
                std::thread::sleep(Duration::from_millis(LIVE_SPEECH_POLL_MS));
            }
            tx.send(SpeechEvent::Phase(SpeechPhase::Finalizing))?;
            tx.send(SpeechEvent::Transcript(String::new()))?;
        } else {
            tx.send(SpeechEvent::Phase(SpeechPhase::LoadingModel))?;
            tx.send(SpeechEvent::Phase(SpeechPhase::Transcribing))?;
        }

        let audio = std::fs::read(path)?;
        anyhow::ensure!(!audio.is_empty(), "recording is empty");
        process_audio(&audio, SpeechTranscriptMode::Replace)
    })();

    let _ = block_on(session.close());
    if let Some((session, _)) = text_session {
        let _ = block_on(session.close());
    }
    result?;
    tx.send(SpeechEvent::Done)?;
    Ok(())
}

impl SpeechTranscriptMode {
    fn send(
        self,
        tx: &std::sync::mpsc::Sender<SpeechEvent>,
        token: &str,
        transcript: &str,
    ) -> anyhow::Result<()> {
        match self {
            Self::Replace => tx.send(SpeechEvent::Transcript(transcript.to_string()))?,
            Self::Append if !token.is_empty() => {
                tx.send(SpeechEvent::AppendTranscript(token.to_string()))?;
            }
            Self::Append => {}
        }
        Ok(())
    }
}

fn read_audio_range(path: &Path, start: u64, end: u64) -> anyhow::Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};

    let len = end.saturating_sub(start);
    let mut file = std::fs::File::open(path)?;
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = vec![0_u8; len as usize];
    file.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn describe_image(
    image: &[u8],
    instructions: &str,
    tx: std::sync::mpsc::Sender<VisionEvent>,
) -> anyhow::Result<()> {
    tx.send(VisionEvent::Phase(VisionPhase::CreatingSession))?;
    let session_handle = create_session(
        ModelPortal::Vision,
        "vision.describe",
        "Describe the provided image clearly and concisely.",
    )?;

    tx.send(VisionEvent::Phase(VisionPhase::LoadingModel))?;
    tx.send(VisionEvent::Phase(VisionPhase::Describing))?;
    let image = media_file_from_bytes(image)?;
    let mut description = String::new();
    block_on(
        session_handle.describe(&image, instructions, execution_options(), |event| {
            if let TextEvent::Token { text: chunk, .. } = event {
                description.push_str(&chunk);
                tx.send(VisionEvent::Description(description.clone()))?;
            }
            Ok(())
        }),
    )?;
    tx.send(VisionEvent::Description(description))?;

    block_on(session_handle.close())?;
    tx.send(VisionEvent::Done)?;
    Ok(())
}

fn ocr_image(
    image: &[u8],
    instructions: &str,
    tx: std::sync::mpsc::Sender<VisionEvent>,
) -> anyhow::Result<()> {
    tx.send(VisionEvent::Phase(VisionPhase::CreatingSession))?;
    let session_handle = create_session(
        ModelPortal::Vision,
        "vision.ocr",
        "Extract all text visible in the provided image exactly as written.",
    )?;

    tx.send(VisionEvent::Phase(VisionPhase::LoadingModel))?;
    tx.send(VisionEvent::Phase(VisionPhase::Ocr))?;
    let image = media_file_from_bytes(image)?;
    let mut text = String::new();
    block_on(
        session_handle.ocr(&image, instructions, execution_options(), |event| {
            if let TextEvent::Token { text: chunk, .. } = event {
                text.push_str(&chunk);
                tx.send(VisionEvent::Ocr(text.clone()))?;
            }
            Ok(())
        }),
    )?;
    tx.send(VisionEvent::Ocr(text))?;

    block_on(session_handle.close())?;
    tx.send(VisionEvent::Done)?;
    Ok(())
}

fn detect_image(
    image: &[u8],
    instructions: &str,
    tx: std::sync::mpsc::Sender<VisionEvent>,
) -> anyhow::Result<()> {
    tx.send(VisionEvent::Phase(VisionPhase::CreatingSession))?;
    let session_handle = create_session(
        ModelPortal::Vision,
        "vision.detect",
        "Identify visible objects and return normalized rectangular boxes.",
    )?;

    tx.send(VisionEvent::Phase(VisionPhase::LoadingModel))?;
    tx.send(VisionEvent::Phase(VisionPhase::Detecting))?;
    let detections = block_on(session_handle.detect(
        &media_file_from_bytes(image)?,
        instructions,
        execution_options(),
    ))?;
    tx.send(VisionEvent::Detections(detections))?;

    block_on(session_handle.close())?;
    tx.send(VisionEvent::Done)?;
    Ok(())
}

fn segment_image(
    image: &[u8],
    instructions: &str,
    points: Vec<VisionPointPromptDbus>,
    tx: std::sync::mpsc::Sender<VisionEvent>,
) -> anyhow::Result<()> {
    tx.send(VisionEvent::Phase(VisionPhase::CreatingSession))?;
    let session_handle = create_session(
        ModelPortal::Vision,
        "vision.segment",
        "Return instance masks for selected image regions.",
    )?;

    tx.send(VisionEvent::Phase(VisionPhase::LoadingModel))?;
    tx.send(VisionEvent::Phase(VisionPhase::Segmenting))?;
    let masks = block_on(session_handle.segment(
        &media_file_from_bytes(image)?,
        instructions,
        segment_options(points),
    ))?;
    tx.send(VisionEvent::Masks(masks))?;

    block_on(session_handle.close())?;
    tx.send(VisionEvent::Done)?;
    Ok(())
}

fn depth_image(
    image: &[u8],
    instructions: &str,
    tx: std::sync::mpsc::Sender<VisionEvent>,
) -> anyhow::Result<()> {
    tx.send(VisionEvent::Phase(VisionPhase::CreatingSession))?;
    let session_handle = create_session(
        ModelPortal::Vision,
        "vision.depth",
        "Estimate a dense distance map in meters for the provided image.",
    )?;

    tx.send(VisionEvent::Phase(VisionPhase::LoadingModel))?;
    tx.send(VisionEvent::Phase(VisionPhase::Depth))?;
    let depth = block_on(session_handle.depth(
        &media_file_from_bytes(image)?,
        instructions,
        execution_options(),
    ))?;
    tx.send(VisionEvent::Depth(depth))?;

    block_on(session_handle.close())?;
    tx.send(VisionEvent::Done)?;
    Ok(())
}

fn embed_text(text: &str, tx: std::sync::mpsc::Sender<EmbedEvent>) -> anyhow::Result<()> {
    tx.send(EmbedEvent::Phase(EmbedPhase::CreatingSession))?;
    let session_handle = create_session(
        ModelPortal::Language,
        "language.embed",
        "Compute an embedding vector for the provided text.",
    )?;

    tx.send(EmbedEvent::Phase(EmbedPhase::LoadingModel))?;
    tx.send(EmbedEvent::Phase(EmbedPhase::Embedding))?;
    let embedding = block_on(session_handle.embed(text, execution_options()))?;
    tx.send(EmbedEvent::Embedding(embedding.vector))?;

    block_on(session_handle.close())?;
    tx.send(EmbedEvent::Done)?;
    Ok(())
}

fn format_detections(detections: &[VisionDetection]) -> String {
    if detections.is_empty() {
        return "No objects returned.".to_string();
    }

    detections
        .iter()
        .enumerate()
        .map(|(idx, detection)| {
            format!(
                "{}. {} ({:.0}%) x={:.3}, y={:.3}, w={:.3}, h={:.3}",
                idx + 1,
                detection.label,
                detection.confidence * 100.0,
                detection.x,
                detection.y,
                detection.width,
                detection.height
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn format_masks(masks: &[VisionMask]) -> String {
    if masks.is_empty() {
        return "No masks returned.".to_string();
    }

    masks
        .iter()
        .enumerate()
        .map(|(idx, mask)| {
            format!(
                "{}. {} ({:.0}%) box=({:.3}, {:.3}, {:.3}, {:.3}) mask={}x{} {} bytes(base64)",
                idx + 1,
                mask.label,
                mask.confidence * 100.0,
                mask.x,
                mask.y,
                mask.width,
                mask.height,
                mask.mask_width,
                mask.mask_height,
                mask.mask_base64.len()
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn format_depth(depth: &VisionDepthMap) -> String {
    let preview = depth
        .values
        .iter()
        .take(16)
        .map(|value| format!("{value:.2} {}", depth.unit))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "{}x{} estimated depth map, range {:.2}..{:.2} {}\nPreview: [{}]",
        depth.width, depth.height, depth.minimum, depth.maximum, depth.unit, preview
    )
}

fn normalize_depth_for_display(value: f64, minimum: f64, maximum: f64) -> f64 {
    if maximum > minimum {
        ((value - minimum) / (maximum - minimum)).clamp(0.0, 1.0)
    } else {
        0.0
    }
}

fn format_embedding(vector: &[f64]) -> String {
    if vector.is_empty() {
        return "Model returned an empty embedding.".to_string();
    }

    let magnitude = vector.iter().map(|v| v * v).sum::<f64>().sqrt();
    let values = vector
        .chunks(4)
        .map(|row| {
            row.iter()
                .map(|v| format!("{v:+.4}"))
                .collect::<Vec<_>>()
                .join(", ")
        })
        .collect::<Vec<_>>()
        .join(",\n ");

    format!(
        "Dimensions: {}\nL2 norm: {:.4}\n\n[{}]",
        vector.len(),
        magnitude,
        values
    )
}

fn media_file_from_bytes(bytes: &[u8]) -> anyhow::Result<std::fs::File> {
    use std::io::{Seek, SeekFrom, Write};
    use std::os::fd::FromRawFd;
    use std::os::raw::{c_char, c_int, c_uint};

    const MFD_ALLOW_SEALING: c_uint = 0x0002;
    const F_ADD_SEALS: c_int = 1033;
    const F_SEAL_SHRINK: c_int = 0x0002;
    const F_SEAL_GROW: c_int = 0x0004;
    const F_SEAL_WRITE: c_int = 0x0008;

    unsafe extern "C" {
        fn memfd_create(name: *const c_char, flags: c_uint) -> c_int;
        fn fcntl(fd: c_int, cmd: c_int, arg: c_int) -> c_int;
    }

    let name = std::ffi::CString::new("aileron-demo-media")?;
    let fd = unsafe { memfd_create(name.as_ptr(), MFD_ALLOW_SEALING) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().into());
    }

    let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
    file.write_all(bytes)?;
    file.seek(SeekFrom::Start(0))?;

    let seals = F_SEAL_GROW | F_SEAL_WRITE | F_SEAL_SHRINK;
    if unsafe { fcntl(fd, F_ADD_SEALS, seals) } < 0 {
        return Err(std::io::Error::last_os_error().into());
    }

    Ok(file)
}

#[cfg(test)]
mod tests {
    #[test]
    fn transcript_labels_returning_speakers_and_preserves_unattributed_text() {
        let span = |speaker_id| aileron_portal_client::SpeakerSpan {
            speaker_id,
            start_ms: 0,
            end_ms: 10,
        };
        let mut transcript = super::SpeakerTranscript::default();
        transcript.append(" First", &[span(0)]);
        transcript.append(" reader.", &[span(0)]);
        transcript.append(" Another.", &[span(1)]);
        transcript.append(" Back.", &[span(0)]);
        transcript.append(" Together.", &[span(1), span(0), span(1)]);
        transcript.append(" Unknown.", &[]);
        transcript.append(" More.", &[]);
        assert_eq!(
            transcript.text,
            "Speaker 1: First reader.\n\nSpeaker 2: Another.\n\nSpeaker 1: Back.\n\nSpeakers 1, 2: Together.\n\nUnknown. More."
        );
        let mut plain = super::SpeakerTranscript::default();
        plain.append(" First", &[]);
        plain.append(" reader.", &[]);
        assert_eq!(plain.text, " First reader.");
    }

    #[test]
    fn embedding_includes_dimensions_beyond_the_first_sixteen() {
        let mut vector = vec![0.0; 16];
        vector.push(-1.0);
        let output = super::format_embedding(&vector);
        assert!(output.starts_with("Dimensions: 17\nL2 norm: 1.0000"));
        assert!(output.ends_with("-1.0000]"));
    }

    use super::{
        DemoMode, VisionDepthMap, concise_error, format_depth, guided_chat_answer_draft,
        is_session_not_found_message, normalize_depth_for_display,
    };
    use hegel::TestCase;
    use hegel::generators as gs;

    #[test]
    fn long_passage_stops_before_a_partial_character() {
        let prefix = "a".repeat(8191);
        assert_eq!(DemoMode::Classify.prompt(&format!("{prefix}é")), prefix);
    }

    #[test]
    fn translates_into_the_requested_language() {
        assert!(
            DemoMode::Translate("German".into())
                .prompt("Hello")
                .contains("into German.")
        );
    }

    #[test]
    fn article_text_preserves_unicode_around_scripts_and_styles() {
        assert_eq!(
            super::strip_html("İ🦀<ScRiPt>hidden</sCrIpT> and K<STYLE>hidden</STYLE> café"),
            "İ🦀 and K café"
        );
    }

    #[test]
    fn html_entities_are_decoded_once() {
        assert_eq!(
            super::decode_html_entities("&lt;&amp;lt; &#65; &amp;#65; &#xzz;".into()),
            "<&lt; A &#65; &#xzz"
        );
    }

    #[test]
    fn metric_depth_is_normalized_only_for_display() {
        assert_eq!(normalize_depth_for_display(2.0, 2.0, 10.0), 0.0);
        assert_eq!(normalize_depth_for_display(6.0, 2.0, 10.0), 0.5);
        assert_eq!(normalize_depth_for_display(10.0, 2.0, 10.0), 1.0);
        assert_eq!(normalize_depth_for_display(4.0, 4.0, 4.0), 0.0);

        let text = format_depth(&VisionDepthMap {
            width: 2,
            height: 1,
            values: vec![2.0, 10.0],
            unit: "meter".to_string(),
            minimum: 2.0,
            maximum: 10.0,
        });
        assert!(text.contains("2.00..10.00 meter"));
        assert!(text.contains("2.00 meter, 10.00 meter"));
    }

    #[test]
    fn explains_missing_portal_systemd_unit() {
        let error = "org.freedesktop.DBus.Error.NameHasNoOwner: Could not activate remote peer 'org.freedesktop.portal.Desktop': activation request failed: unknown unit";

        assert_eq!(
            concise_error(error),
            "xdg-desktop-portal is not available for D-Bus activation. Install and start the patched xdg-desktop-portal with the Aileron portal interfaces enabled."
        );
    }

    #[test]
    fn explains_missing_experimental_model_portals() {
        for interface in [
            "org.freedesktop.portal.experimental.Language1",
            "org.freedesktop.portal.experimental.SpokenLanguage1",
            "org.freedesktop.portal.experimental.Vision1",
        ] {
            let error = format!(
                "org.freedesktop.DBus.Error.UnknownInterface: Unknown interface '{interface}'"
            );
            let explanation = concise_error(&error);
            assert!(explanation.contains(interface));
            assert!(explanation.contains("XDG_DESKTOP_PORTAL_ENABLE_EXPERIMENTAL"));
        }
    }

    #[test]
    fn stale_session_errors_are_detected() {
        let error = "org.freedesktop.DBus.Error.Failed: aileron.Inference.SessionNotFound: Some(SessionNotFound_Args { session_id: \"missing\" })";

        assert!(is_session_not_found_message(error));
        assert!(is_session_not_found_message(
            "org.freedesktop.DBus.Error.Failed: GDBus.Error:org.freedesktop.DBus.Error.Failed: aileron.Inference.SessionNotFound: Some(SessionNotFound_Args { session_id: \"missing\" })"
        ));
        assert!(!is_session_not_found_message(
            "aileron.Inference.GenerationFailed"
        ));
    }

    #[test]
    fn guided_chat_answer_draft_reads_complete_snapshot() {
        assert_eq!(
            guided_chat_answer_draft(r#"{"answer":"Streaming now","memory":"","confidence":88}"#)
                .as_deref(),
            Some("Streaming now")
        );
    }

    #[test]
    fn guided_chat_answer_draft_reads_partial_snapshot() {
        assert_eq!(
            guided_chat_answer_draft(r#"{"answer":"Streaming in fl"#).as_deref(),
            Some("Streaming in fl")
        );
    }

    #[hegel::test]
    fn demo_prompts_include_generated_input_prefix(tc: TestCase) {
        let mode = match tc.draw(gs::integers::<u8>().max_value(5)) {
            0 => DemoMode::Summarize,
            1 => DemoMode::Translate("Spanish".into()),
            2 => DemoMode::Rephrase,
            3 => DemoMode::Classify,
            4 => DemoMode::Extract,
            _ => DemoMode::Analyze,
        };
        let text = tc.draw(gs::sampled_from(vec![
            "short input".to_string(),
            "local models should stay private".to_string(),
            "Aileron routes tasks by use-case".to_string(),
        ]));

        assert!(mode.prompt(&text).contains(&text));
    }
}
