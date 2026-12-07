//! Tokio client for the experimental Language1, SpokenLanguage1 and Vision1 desktop portals.
//! Dropping an in-flight call cancels its request. Sessions close on drop; use
//! [`Session::close`] to wait for the portal to acknowledge closure.
mod request;
#[cfg(test)]
mod tests;
mod types;

use anyhow::{Context, Result};
use request::{Handle, Request, token};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, fs::File, time::Duration};
pub use types::*;
use zbus::{
    Connection, DynamicType, Fd, Message, OwnedObjectPath, OwnedVariant, Proxy, Type, Variant,
};

const BUS: &str = "org.freedesktop.portal.Desktop";
const PATH: &str = "/org/freedesktop/portal/desktop";
const REQUEST: &str = "org.freedesktop.portal.Request";
const SESSION: &str = "org.freedesktop.portal.Session";

pub type Options = HashMap<String, OwnedVariant>;
pub type Field = (String, String, String, bool);

pub fn string_option(value: &str) -> OwnedVariant {
    OwnedVariant::try_from(Variant::from(value)).expect("strings are valid option values")
}

#[derive(Clone, Copy)]
pub enum ModelPortal {
    Language,
    SpokenLanguage,
    Vision,
}

impl ModelPortal {
    pub fn interface(self) -> &'static str {
        match self {
            Self::Language => "org.freedesktop.portal.experimental.Language1",
            Self::SpokenLanguage => "org.freedesktop.portal.experimental.SpokenLanguage1",
            Self::Vision => "org.freedesktop.portal.experimental.Vision1",
        }
    }
}

#[derive(Clone)]
pub struct Client(Connection);

impl Client {
    pub async fn connect() -> Result<Self> {
        Ok(Self(Connection::session().await?))
    }

    /// Register the application identity when running outside a sandbox.
    pub async fn register_host_app(&self, app_id: &str) -> Result<()> {
        self.0
            .call_method(
                Some(BUS),
                PATH,
                Some("org.freedesktop.host.portal.Registry"),
                "Register",
                &(app_id, Options::new()),
            )
            .await?;
        Ok(())
    }

    pub async fn version(&self, portal: ModelPortal) -> Result<u32> {
        let proxy = Proxy::new(&self.0, BUS, PATH, portal.interface()).await?;
        Ok(proxy.get_property("version").await?)
    }

    pub async fn get_use_case_availability(
        &self,
        portal: ModelPortal,
        use_case: &str,
    ) -> Result<Availability> {
        let reply = self
            .0
            .call_method(
                Some(BUS),
                PATH,
                Some(portal.interface()),
                "GetUseCaseAvailability",
                &(use_case, Options::new()),
            )
            .await?;
        let (availability,): (Availability,) = reply.body().deserialize()?;
        Ok(availability)
    }

    pub async fn create_session(
        &self,
        portal: ModelPortal,
        parent_window: &str,
        use_case: &str,
        instructions: &str,
    ) -> Result<Session> {
        let client = self.clone();
        let parent_window = parent_window.to_owned();
        let use_case = use_case.to_owned();
        let instructions = instructions.to_owned();
        let (mut sender, receiver) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            if sender.is_closed() {
                return;
            }
            let result = async {
                let options =
                    Options::from([("session_handle_token".into(), string_option(&token()))]);
                let request = Request::start(
                    &client.0,
                    portal.interface(),
                    "CreateSession",
                    options,
                    |options| (parent_window, use_case, instructions, options),
                )
                .await?;
                let mut values = request.response_until_cancelled(sender.closed()).await?;
                let path = values
                    .remove("session_handle")
                    .context("CreateSession response omitted session_handle")?
                    .try_into()?;
                let handle = Handle::new(&client.0, path, SESSION);
                Ok(Session {
                    client,
                    portal,
                    handle,
                })
            }
            .await;
            let _ = sender.send(result);
        });
        receiver.await?
    }
}

pub struct Session {
    client: Client,
    portal: ModelPortal,
    handle: Handle,
}

pub enum TextEvent {
    Loading(String),
    Reasoning(String),
    Token { text: String, done: bool },
}

pub enum SpokenReplyEvent {
    Text(TextEvent),
    /// Interleaved signed 16-bit little-endian PCM. The terminal chunk is empty.
    Audio {
        pcm: Vec<u8>,
        sample_rate: u32,
        channels: u32,
        done: bool,
    },
}

pub struct AnnotatedReply {
    pub answer: String,
    /// A sealed, self-contained SVG document.
    pub image: File,
}

#[derive(Default)]
pub struct GuidedInput<'a> {
    pub prompt: &'a str,
    pub media: &'a [File],
    pub fields: &'a [Field],
    pub tools: &'a [ToolDefinition],
    pub tool_results: Option<&'a [ToolResult]>,
}

pub enum GuidedOutput {
    Snapshot(String),
    ToolCalls(Vec<ToolCall>),
}

fn media_fds(media: &[File]) -> Result<Vec<Fd<'static>>> {
    media
        .iter()
        .map(|file| Ok(Fd::from(file).try_to_owned()?))
        .collect()
}

pub struct ReasoningCapabilities {
    pub thinking_modes: Vec<String>,
    pub reasoning_efforts: Vec<String>,
    pub reasoning_output: bool,
}

impl Session {
    pub async fn close(self) -> Result<()> {
        self.handle.close().await
    }

    async fn request<B: Serialize + DynamicType + Send + Sync + 'static>(
        &self,
        method: &'static str,
        options: Options,
        body: impl FnOnce(Options) -> B,
    ) -> Result<Request> {
        Request::start(
            &self.client.0,
            self.portal.interface(),
            method,
            options,
            body,
        )
        .await
    }

    pub async fn reasoning_capabilities(&self) -> Result<ReasoningCapabilities> {
        let mut result = self
            .request("GetReasoningCapabilities", Options::new(), |o| {
                (self.handle.path.clone(), o)
            })
            .await?
            .response()
            .await?;
        Ok(ReasoningCapabilities {
            thinking_modes: result
                .remove("thinking_modes")
                .context("missing thinking modes")?
                .try_into()?,
            reasoning_efforts: result
                .remove("reasoning_efforts")
                .context("missing effort levels")?
                .try_into()?,
            reasoning_output: result
                .remove("reasoning_output")
                .context("missing reasoning output capability")?
                .try_into()?,
        })
    }

    pub async fn classify(
        &self,
        text: &str,
        questions_json: &str,
        options: Options,
    ) -> Result<String> {
        let mut result = self
            .request("StreamClassify", options, |o| {
                (
                    self.handle.path.clone(),
                    text.to_owned(),
                    questions_json.to_owned(),
                    o,
                )
            })
            .await?
            .response()
            .await?;
        Ok(result
            .remove("answers_json")
            .context("classification returned no answers")?
            .try_into()?)
    }

    async fn generation_request(
        &self,
        method: &'static str,
        input_json: &str,
        media: &[File],
        options: Options,
    ) -> Result<Request> {
        let files = media_fds(media)?;
        self.request(method, options, |o| {
            (self.handle.path.clone(), input_json.to_owned(), files, o)
        })
        .await
    }

    pub async fn respond(
        &self,
        input_json: &str,
        media: &[File],
        options: Options,
        receive: impl FnMut(TextEvent) -> Result<()>,
    ) -> Result<Options> {
        let request = self
            .generation_request("StreamResponse", input_json, media, options)
            .await?;
        self.text(request, "TokenReceived", receive).await
    }

    /// Answer a question and highlight regions of the prompt's PNG screenshot.
    /// Requires Language1 version 4.
    pub async fn annotate(
        &self,
        input_json: &str,
        media: &[File],
        options: Options,
    ) -> Result<AnnotatedReply> {
        let request = self
            .generation_request("StreamAnnotate", input_json, media, options)
            .await?;
        let mut image = None;
        let (reply, _) = request
            .stream(Some(Duration::from_secs(10)), |member, msg, request| {
                if member == "ImageReceived" {
                    let (id, session, mime, fd): (
                        OwnedObjectPath,
                        OwnedObjectPath,
                        String,
                        zbus::OwnedFd,
                    ) = msg.body().deserialize()?;
                    if id == *request && session == self.handle.path {
                        anyhow::ensure!(
                            mime == "image/svg+xml" && image.is_none(),
                            "unexpected annotation image"
                        );
                        image = Some(File::from(std::os::fd::OwnedFd::from(fd)));
                    }
                } else if member == "TokenReceived"
                    && let Some((answer, true)) = self.chunk::<String>(msg, request)?
                {
                    return Ok(Some(AnnotatedReply {
                        answer,
                        image: image
                            .take()
                            .context("annotation answer arrived without an image")?,
                    }));
                }
                Ok(None)
            })
            .await?;
        Ok(reply)
    }

    pub async fn transcribe(
        &self,
        audio: &File,
        options: Options,
        receive: impl FnMut(TextEvent) -> Result<()>,
    ) -> Result<Options> {
        let audio = Fd::from(audio).try_to_owned()?;
        let request = self
            .request("StreamTranscribe", options, |o| {
                (self.handle.path.clone(), audio, o)
            })
            .await?;
        self.text(request, "TranscriptionReceived", receive).await
    }

    /// Stream a text answer followed by its speech synthesis in one Language1 v5 request.
    pub async fn respond_spoken(
        &self,
        input_json: &str,
        media: &[File],
        options: Options,
        mut receive: impl FnMut(SpokenReplyEvent) -> Result<()>,
    ) -> Result<Options> {
        let request = self
            .generation_request("StreamSpokenResponse", input_json, media, options)
            .await?;
        let (_, values) = request
            .stream(Some(Duration::from_secs(10)), |member, msg, request| {
                if member == "AudioReceived" {
                    let (id, session, pcm, sample_rate, channels, format, done): (
                        OwnedObjectPath,
                        OwnedObjectPath,
                        Vec<u8>,
                        u32,
                        u32,
                        String,
                        bool,
                    ) = msg.body().deserialize()?;
                    if id == *request && session == self.handle.path {
                        anyhow::ensure!(
                            format == "s16le",
                            "unsupported spoken reply sample format"
                        );
                        receive(SpokenReplyEvent::Audio {
                            pcm,
                            sample_rate,
                            channels,
                            done,
                        })?;
                        return Ok(done.then_some(()));
                    }
                } else if let Some(event) =
                    self.text_event("TokenReceived", member, msg, request)?
                {
                    receive(SpokenReplyEvent::Text(event))?;
                }
                Ok(None)
            })
            .await?;
        Ok(values)
    }

    async fn text(
        &self,
        request: Request,
        signal: &str,
        mut receive: impl FnMut(TextEvent) -> Result<()>,
    ) -> Result<Options> {
        let (_, values) = request
            .stream(None, |member, msg, request| {
                if let Some(event) = self.text_event(signal, member, msg, request)? {
                    let done = matches!(event, TextEvent::Token { done: true, .. });
                    receive(event)?;
                    return Ok(done.then_some(()));
                }
                Ok(None)
            })
            .await?;
        Ok(values)
    }

    fn text_event(
        &self,
        signal: &str,
        member: &str,
        msg: &Message,
        request: &OwnedObjectPath,
    ) -> Result<Option<TextEvent>> {
        if member == signal {
            return Ok(self
                .chunk::<String>(msg, request)?
                .map(|(text, done)| TextEvent::Token { text, done }));
        }
        if matches!(member, "ModelLoading" | "ReasoningReceived") {
            let (id, session, text): (OwnedObjectPath, OwnedObjectPath, String) =
                msg.body().deserialize()?;
            if id == *request && session == self.handle.path {
                return Ok(Some(if member == "ModelLoading" {
                    TextEvent::Loading(text)
                } else {
                    TextEvent::Reasoning(text)
                }));
            }
        }
        Ok(None)
    }

    fn chunk<T: for<'de> Deserialize<'de> + Type>(
        &self,
        msg: &Message,
        request: &OwnedObjectPath,
    ) -> Result<Option<(T, bool)>> {
        let (id, session, value, done): (OwnedObjectPath, OwnedObjectPath, T, bool) =
            msg.body().deserialize()?;
        Ok((id == *request && session == self.handle.path).then_some((value, done)))
    }

    /// Check whether an initial guided prompt leaves room for the requested reply.
    pub async fn guided_request_fits(
        &self,
        input: &GuidedInput<'_>,
        options: Options,
    ) -> Result<bool> {
        anyhow::ensure!(
            input.tool_results.is_none(),
            "cannot measure a tool continuation"
        );
        let files = media_fds(input.media)?;
        let mut result = self
            .request("MeasureRequest", options, |o| {
                (
                    self.handle.path.clone(),
                    input.prompt.to_owned(),
                    files,
                    true,
                    input.fields.to_vec(),
                    input.tools.to_vec(),
                    o,
                )
            })
            .await?
            .response()
            .await?;
        let mut count = |key| -> Result<i64> {
            Ok(result
                .remove(key)
                .with_context(|| format!("missing {key}"))?
                .try_into()?)
        };
        let input = count("input_tokens")?;
        let output = count("requested_output_tokens")?;
        let window = count("context_window_tokens")?;
        anyhow::ensure!(
            input >= 0 && output > 0 && window > 0,
            "invalid token counts"
        );
        Ok(input <= window - output)
    }

    pub async fn guided(
        &self,
        input: GuidedInput<'_>,
        options: Options,
        mut snapshot: impl FnMut(&str) -> Result<()>,
    ) -> Result<GuidedOutput> {
        let files = media_fds(input.media)?;
        let path = self.handle.path.clone();
        let request = if let Some(results) = input.tool_results {
            self.request("StreamSubmitToolResultsGuided", options, |o| {
                (
                    path,
                    input.prompt.to_owned(),
                    files,
                    results.to_vec(),
                    input.fields.to_vec(),
                    input.tools.to_vec(),
                    o,
                )
            })
            .await?
        } else {
            self.request("StreamRespondGuided", options, |o| {
                (
                    path,
                    input.prompt.to_owned(),
                    files,
                    input.fields.to_vec(),
                    input.tools.to_vec(),
                    o,
                )
            })
            .await?
        };
        let (output, _) = request
            .stream(None, |member, msg, id| {
                match member {
                    "GuidedSnapshotReceived" => {
                        if let Some((text, done)) = self.chunk::<String>(msg, id)? {
                            snapshot(&text)?;
                            return Ok(done.then_some(GuidedOutput::Snapshot(text)));
                        }
                    }
                    "GuidedToolCallsReceived" => {
                        if let Some((calls, true)) = self.chunk(msg, id)? {
                            return Ok(Some(GuidedOutput::ToolCalls(calls)));
                        }
                    }
                    _ => {}
                }
                Ok(None)
            })
            .await?;
        Ok(output)
    }

    pub async fn embed(&self, text: &str, options: Options) -> Result<Embedding> {
        let request = self
            .request("StreamEmbed", options, |o| {
                (self.handle.path.clone(), text.to_owned(), o)
            })
            .await?;
        let (embedding, _) = request
            .stream(None, |member, msg, request| {
                if member != "EmbeddingReceived" {
                    return Ok(None);
                }
                let (id, session, vector, embedding_pipeline_id, done): (
                    OwnedObjectPath,
                    OwnedObjectPath,
                    Vec<f64>,
                    String,
                    bool,
                ) = msg.body().deserialize()?;
                Ok(
                    (id == *request && session == self.handle.path && done).then_some(Embedding {
                        vector,
                        embedding_pipeline_id,
                    }),
                )
            })
            .await?;
        Ok(embedding)
    }

    async fn vision_request(
        &self,
        method: &'static str,
        image: &File,
        instructions: &str,
        options: Options,
    ) -> Result<Request> {
        let image = Fd::from(image).try_to_owned()?;
        self.request(method, options, |o| {
            (self.handle.path.clone(), image, instructions.to_owned(), o)
        })
        .await
    }

    pub async fn describe(
        &self,
        image: &File,
        instructions: &str,
        options: Options,
        receive: impl FnMut(TextEvent) -> Result<()>,
    ) -> Result<Options> {
        let request = self
            .vision_request("StreamDescribe", image, instructions, options)
            .await?;
        self.text(request, "VisionTextReceived", receive).await
    }

    pub async fn ocr(
        &self,
        image: &File,
        instructions: &str,
        options: Options,
        receive: impl FnMut(TextEvent) -> Result<()>,
    ) -> Result<Options> {
        let request = self
            .vision_request("StreamOcr", image, instructions, options)
            .await?;
        self.text(request, "VisionTextReceived", receive).await
    }

    async fn vision_result<T: for<'de> Deserialize<'de> + Type>(
        &self,
        request: Request,
        signal: &str,
        timeout: Option<Duration>,
    ) -> Result<T> {
        let (value, _) = request
            .stream(timeout, |member, msg, id| {
                if member == signal
                    && let Some((value, true)) = self.chunk(msg, id)?
                {
                    return Ok(Some(value));
                }
                Ok(None)
            })
            .await?;
        Ok(value)
    }

    pub async fn detect(
        &self,
        image: &File,
        instructions: &str,
        options: Options,
    ) -> Result<Vec<VisionDetection>> {
        let request = self
            .vision_request("StreamDetect", image, instructions, options)
            .await?;
        self.vision_result(request, "VisionDetectionsReceived", None)
            .await
    }

    pub async fn segment(
        &self,
        image: &File,
        instructions: &str,
        options: Options,
    ) -> Result<Vec<VisionMask>> {
        let request = self
            .vision_request("StreamSegment", image, instructions, options)
            .await?;
        self.vision_result(request, "VisionMasksReceived", None)
            .await
    }

    pub async fn depth(
        &self,
        image: &File,
        instructions: &str,
        options: Options,
    ) -> Result<VisionDepthMap> {
        let request = self
            .vision_request("StreamDepth", image, instructions, options)
            .await?;
        self.vision_result(
            request,
            "VisionDepthReceived",
            Some(Duration::from_secs(10)),
        )
        .await
    }
}
