//! Private daemon/runtime Varlink interface on a connected Unix stream.

#[cfg(feature = "python")]
mod python;

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use rustix::fs::{MemfdFlags, SealFlags, fcntl_add_seals, fcntl_get_seals, memfd_create};
use rustix::io::retry_on_intr;
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, recv, recvmsg, sendmsg,
};
use serde_json::{Value, json};
use std::fs::File;
use std::io::{IoSlice, IoSliceMut, Write};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::FileExt;
use std::os::unix::net::UnixStream;

pub const INTERFACE: &str = include_str!("../aileron.Runtime.varlink");
const RUNTIME_INTERFACE_NAME: &str = "aileron.Runtime";
const GET_INFO_METHOD: &str = "org.varlink.service.GetInfo";
const MAX_FRAME: usize = 128 << 20;
pub const MAX_MEDIA: usize = 64 << 20;
const MAX_REPLY_IMAGE: usize = 8 << 20;
pub const MAX_REPLY_IMAGES: usize = 8;
pub const MAX_ENCODED_REPLY_IMAGE: usize = MAX_REPLY_IMAGE.div_ceil(3) * 4;
const MAX_FDS: usize = 253; // Linux SCM_MAX_FD
const MAX_TOTAL: usize = 512 << 20;

pub fn endpoint() -> Result<&'static UnixStream> {
    static SOCKET: std::sync::LazyLock<std::io::Result<UnixStream>> =
        std::sync::LazyLock::new(|| {
            let socket = UnixStream::from(std::io::stdin().as_fd().try_clone_to_owned()?);
            socket.peer_addr()?;
            Ok(socket)
        });
    SOCKET
        .as_ref()
        .map_err(|e| anyhow::anyhow!("expected a connected Varlink socket on fd 0: {e}"))
}

fn seals() -> SealFlags {
    SealFlags::WRITE | SealFlags::SHRINK | SealFlags::GROW
}

#[derive(Default)]
pub struct Attachments(Vec<File>);

impl Attachments {
    pub fn add(&mut self, data: &[u8]) -> Result<Value> {
        ensure!(
            data.len() <= MAX_MEDIA && self.0.len() < MAX_FDS,
            "attachment limit exceeded"
        );
        let total = self.0.iter().try_fold(data.len() as u64, |sum, file| {
            Ok::<_, std::io::Error>(sum + file.metadata()?.len())
        })?;
        ensure!(total <= MAX_TOTAL as u64, "attachment budget exceeded");
        let mut file = File::from(memfd_create(
            "aileron-media",
            MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
        )?);
        file.write_all(data)?;
        fcntl_add_seals(&file, seals() | SealFlags::SEAL)?;
        let index = self.0.len();
        self.0.push(file);
        Ok(json!({"fd":index,"size":data.len()}))
    }

    fn validate(&self) -> Result<()> {
        let mut total = 0;
        for f in &self.0 {
            ensure!(fcntl_get_seals(f)?.contains(seals()), "unsealed attachment");
            let size = usize::try_from(f.metadata()?.len())?;
            ensure!(size <= MAX_MEDIA, "oversized attachment");
            total += size;
            ensure!(total <= MAX_TOTAL, "attachment budget exceeded");
        }
        Ok(())
    }

    pub fn read(&self, field: &Value, limit: usize) -> Result<Vec<u8>> {
        let index = field["fd"].as_u64().context("missing fd index")?;
        let f = self
            .0
            .get(usize::try_from(index)?)
            .context("invalid fd index")?;
        let length = f.metadata()?.len();
        let size = field["size"].as_u64().context("missing attachment size")?;
        let offset = match field.get("offset").filter(|value| !value.is_null()) {
            None => {
                ensure!(size == length, "invalid attachment size");
                0
            }
            Some(offset) => offset.as_u64().context("invalid attachment offset")?,
        };
        ensure!(
            size <= limit as u64 && offset.checked_add(size).is_some_and(|end| end <= length),
            "invalid attachment size"
        );
        let mut bytes = vec![0; size as usize];
        f.read_exact_at(&mut bytes, offset)?;
        Ok(bytes)
    }
}

pub fn write_frame(socket: &UnixStream, value: &Value, files: &Attachments) -> Result<()> {
    let mut bytes = serde_json::to_vec(value)?;
    ensure!(bytes.len() < MAX_FRAME, "oversized Varlink frame");
    bytes.push(0);
    let mut socket = socket;
    if files.0.is_empty() {
        socket.write_all(&bytes)?;
    } else {
        let fds: Vec<BorrowedFd> = files.0.iter().map(AsFd::as_fd).collect();
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_FDS))];
        let mut control = SendAncillaryBuffer::new(&mut space);
        ensure!(
            control.push(SendAncillaryMessage::ScmRights(&fds)),
            "too many descriptors"
        );
        let sent = retry_on_intr(|| {
            sendmsg(
                socket,
                &[IoSlice::new(&bytes)],
                &mut control,
                SendFlags::NOSIGNAL,
            )
        })?;
        ensure!(sent > 0, "socket closed during send");
        socket.write_all(&bytes[sent..])?;
    }
    Ok(())
}

pub fn read_frame(socket: &UnixStream) -> Result<Option<(Value, Attachments)>> {
    read_frame_after(socket, || Ok(()))
}

/// Probe a ready runtime, waiting for readability before each read.
/// Returns `false` if a valid reply omits `aileron.Runtime`, or an error if
/// the probe cannot obtain a valid reply.
pub fn probe_runtime(
    socket: &UnixStream,
    wait_for_readable: impl FnMut() -> Result<()>,
) -> Result<bool> {
    write_frame(
        socket,
        &json!({"method": GET_INFO_METHOD}),
        &Attachments::default(),
    )?;
    let (reply, _) = read_frame_after(socket, wait_for_readable)?
        .context("runtime closed the protocol socket")?;
    ensure!(
        reply.is_object() && reply["parameters"].is_object(),
        "invalid Varlink GetInfo reply"
    );
    let reply: varlink::Reply =
        serde_json::from_value(reply).context("invalid Varlink GetInfo reply")?;
    ensure!(
        reply.error.is_none() && reply.continues != Some(true),
        "invalid Varlink GetInfo reply"
    );
    let info: varlink::ServiceInfo =
        serde_json::from_value(reply.parameters.context("invalid Varlink GetInfo reply")?)
            .context("invalid Varlink GetInfo reply")?;
    Ok(info
        .interfaces
        .iter()
        .any(|name| name == RUNTIME_INTERFACE_NAME))
}

fn read_frame_after(
    socket: &UnixStream,
    mut before_read: impl FnMut() -> Result<()>,
) -> Result<Option<(Value, Attachments)>> {
    let mut bytes = Vec::new();
    let mut files = Attachments::default();
    let mut buf = [0; 8192];
    loop {
        before_read()?;
        // Never consume another frame's descriptors, even when the kernel
        // combines consecutive writes in one stream read.
        let (n, _) = retry_on_intr(|| recv(socket, &mut buf[..], RecvFlags::PEEK))?;
        if n == 0 {
            ensure!(bytes.is_empty(), "EOF in Varlink frame");
            return Ok(None);
        }
        let count = buf[..n].iter().position(|b| *b == 0).map_or(n, |i| i + 1);
        ensure!(bytes.len() + count <= MAX_FRAME, "oversized Varlink frame");
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_FDS))];
        let mut control = RecvAncillaryBuffer::new(&mut space);
        let msg = retry_on_intr(|| {
            recvmsg(
                socket,
                &mut [IoSliceMut::new(&mut buf[..count])],
                &mut control,
                RecvFlags::CMSG_CLOEXEC,
            )
        })?;
        ensure!(
            msg.bytes > 0 && !msg.flags.contains(ReturnFlags::CTRUNC),
            "truncated descriptor message"
        );
        for item in control.drain() {
            if let RecvAncillaryMessage::ScmRights(fds) = item {
                files.0.extend(fds.map(File::from));
            }
        }
        ensure!(files.0.len() <= MAX_FDS, "too many descriptors");
        bytes.extend_from_slice(&buf[..msg.bytes]);
        if bytes.last() == Some(&0) {
            files.validate()?;
            bytes.pop();
            return Ok(Some((serde_json::from_slice(&bytes)?, files)));
        }
    }
}

fn input_media(request: &mut Value, mut visit: impl FnMut(&mut Value) -> Result<()>) -> Result<()> {
    visit_fields(request, &mut visit)?;
    visit_messages(request, &mut visit)?;
    if let Some(context) = request.get_mut("tool_context") {
        visit_messages(context, &mut visit)?;
        if let Some(rounds) = context.get_mut("rounds").and_then(Value::as_array_mut) {
            for round in rounds {
                if let Some(followup) = round.get_mut("followup") {
                    visit_messages(followup, &mut visit)?;
                }
            }
        }
    }
    Ok(())
}

fn visit_fields(
    object: &mut Value,
    visit: &mut impl FnMut(&mut Value) -> Result<()>,
) -> Result<()> {
    for key in ["audio", "image"] {
        if let Some(value) = object.get_mut(key) {
            visit(value)?;
        }
    }
    Ok(())
}

fn visit_messages(
    request: &mut Value,
    visit: &mut impl FnMut(&mut Value) -> Result<()>,
) -> Result<()> {
    if let Some(messages) = request.get_mut("input").and_then(Value::as_array_mut) {
        for message in messages {
            if let Some(parts) = message.get_mut("content").and_then(Value::as_array_mut) {
                for part in parts {
                    visit_fields(part, visit)?;
                }
            }
        }
    }
    Ok(())
}

pub enum InputMedia<'a> {
    Audio(&'a [u8]),
    Image(&'a [u8]),
}

#[allow(
    non_snake_case,
    non_camel_case_types,
    dead_code,
    unused_imports,
    clippy::too_many_arguments
)]
mod idl {
    include!(concat!(env!("OUT_DIR"), "/aileron.Runtime.rs"));
}

struct Method {
    operation: &'static str,
    name: &'static str,
    streaming: bool,
    validate: fn(&Value) -> Result<()>,
}

const fn method<T: serde::de::DeserializeOwned>(
    operation: &'static str,
    name: &'static str,
    streaming: bool,
) -> Method {
    Method {
        operation,
        name,
        streaming,
        validate: |value| {
            let mut unknown = None;
            let _: T = serde_ignored::deserialize(value, |path| unknown = Some(path.to_string()))?;
            if let Some(path) = unknown {
                bail!("unknown runtime parameter: {path}");
            }
            Ok(())
        },
    }
}

const METHODS: &[Method] = &[
    method::<idl::Capabilities_Args>("capabilities", "aileron.Runtime.Capabilities", false),
    method::<idl::MeasureRequest_Args>("measure_request", "aileron.Runtime.MeasureRequest", false),
    method::<idl::Generate_Args>("generate", "aileron.Runtime.Generate", true),
    method::<idl::GenerateStructured_Args>(
        "generate_structured",
        "aileron.Runtime.GenerateStructured",
        true,
    ),
    method::<idl::GenerateStructuredStream_Args>(
        "generate_structured_stream",
        "aileron.Runtime.GenerateStructuredStream",
        true,
    ),
    method::<idl::Classify_Args>("classify", "aileron.Runtime.Classify", false),
    method::<idl::Embed_Args>("embed", "aileron.Runtime.Embed", false),
    method::<idl::Transcribe_Args>("transcribe", "aileron.Runtime.Transcribe", true),
    method::<idl::Describe_Args>("describe", "aileron.Runtime.Describe", true),
    method::<idl::Ocr_Args>("ocr", "aileron.Runtime.Ocr", true),
    method::<idl::Detect_Args>("detect", "aileron.Runtime.Detect", false),
    method::<idl::Segment_Args>("segment", "aileron.Runtime.Segment", false),
    method::<idl::Depth_Args>("depth", "aileron.Runtime.Depth", false),
];

fn call_frame(mut request: Value) -> Result<Value> {
    let kind = request
        .get("type")
        .and_then(Value::as_str)
        .context("missing runtime operation")?;
    let method = METHODS
        .iter()
        .find(|m| m.operation == kind)
        .context("unknown runtime operation")?;
    request.as_object_mut().unwrap().remove("type");
    let mut frame = json!({"method":method.name,"parameters":request});
    if method.streaming {
        frame["more"] = true.into();
    }
    Ok(frame)
}

fn attach_bytes(
    files: &mut Attachments,
    packed: Option<&mut Vec<u8>>,
    data: &[u8],
) -> Result<Value> {
    let Some(packed) = packed else {
        return files.add(data);
    };
    ensure!(data.len() <= MAX_MEDIA, "oversized attachment");
    if packed.len() + data.len() > MAX_MEDIA {
        files.add(packed)?;
        packed.clear();
    }
    let reference = json!({"fd":files.0.len(),"offset":packed.len(),"size":data.len()});
    packed.extend_from_slice(data);
    Ok(reference)
}

pub fn prepare_call(
    mut request: Value,
    raw: Option<InputMedia<'_>>,
) -> Result<(Value, Attachments)> {
    let mut files = Attachments::default();
    // SCM_MAX_FD limits ancillary descriptors, not the number of input parts.
    // Pack small inputs into bounded files only when one fd per part won't fit.
    let mut count = usize::from(raw.is_some());
    input_media(&mut request, |field| {
        count += usize::from(field.is_string());
        Ok(())
    })?;
    let mut packed = (count > MAX_FDS).then(Vec::new);
    input_media(&mut request, |field| {
        if let Some(encoded) = field.as_str() {
            let data = STANDARD.decode(encoded)?;
            *field = attach_bytes(&mut files, packed.as_mut(), &data)?;
        }
        Ok(())
    })?;
    if let Some(packed) = packed {
        files.add(&packed)?;
    }
    match raw {
        Some(InputMedia::Audio(data)) => request["audio"] = files.add(data)?,
        Some(InputMedia::Image(data)) => request["image"] = files.add(data)?,
        None => (),
    }
    Ok((call_frame(request)?, files))
}

pub fn call(socket: &UnixStream, request: Value, raw: Option<InputMedia<'_>>) -> Result<()> {
    let (frame, files) = prepare_call(request, raw)?;
    write_frame(socket, &frame, &files)
}

pub fn next_request(socket: &UnixStream) -> Result<Option<(Value, Attachments)>> {
    loop {
        let (mut frame, files) = match read_frame(socket) {
            Ok(Some(frame)) => frame,
            Ok(None) => return Ok(None),
            Err(error) if error.is::<serde_json::Error>() => {
                reply(
                    socket,
                    json!({"id":"unknown","error":"invalid_request","reason":error.to_string()}),
                )?;
                continue;
            }
            Err(error) => return Err(error),
        };
        if frame["oneway"] == true {
            continue;
        }
        let response = if let Some(method) = METHODS
            .iter()
            .find(|m| frame["method"].as_str() == Some(m.name))
        {
            if method.streaming && frame["more"] != true {
                json!({"error":"org.varlink.service.ExpectedMore"})
            } else if frame["parameters"].is_object() {
                let mut request = frame["parameters"].take();
                if let Err(error) = (method.validate)(&request) {
                    reply(
                        socket,
                        json!({"id":request["id"].as_str().unwrap_or("unknown"),"error":"invalid_input","reason":error.to_string()}),
                    )?;
                    continue;
                }
                request
                    .as_object_mut()
                    .unwrap()
                    .retain(|_, value| !value.is_null());
                request["type"] = method.operation.into();
                return Ok(Some((request, files)));
            } else {
                json!({"error":"org.varlink.service.InvalidParameter","parameters":{"parameter":"parameters"}})
            }
        } else {
            match frame["method"].as_str() {
                Some(GET_INFO_METHOD) => json!({"parameters": varlink::ServiceInfo {
                    vendor: "Aileron".into(),
                    product: "Aileron runtime".into(),
                    version: env!("CARGO_PKG_VERSION").into(),
                    url: "https://github.com/razzeee/aileron".into(),
                    interfaces: vec!["org.varlink.service".into(), RUNTIME_INTERFACE_NAME.into()],
                }}),
                Some("org.varlink.service.GetInterfaceDescription")
                    if frame["parameters"]["interface"] == RUNTIME_INTERFACE_NAME =>
                {
                    json!({"parameters":{"description":INTERFACE}})
                }
                Some("org.varlink.service.GetInterfaceDescription")
                    if frame["parameters"]["interface"] == "org.varlink.service" =>
                {
                    json!({"parameters":{"description":include_str!("../org.varlink.service.varlink")}})
                }
                Some("org.varlink.service.GetInterfaceDescription") => {
                    json!({"error":"org.varlink.service.InterfaceNotFound","parameters":{"interface":frame["parameters"]["interface"]}})
                }
                _ => {
                    json!({"error":"org.varlink.service.MethodNotFound","parameters":{"method":frame["method"]}})
                }
            }
        };
        write_frame(socket, &response, &Attachments::default())?;
    }
}

/// Decoded request for model adapters. Preserve binary top-level media rather
/// than re-encoding it before handing it to the model.
pub struct RuntimeInput {
    pub request: Value,
    pub audio: Option<Vec<u8>>,
    pub image: Option<Vec<u8>>,
}

impl RuntimeInput {
    fn decode(mut request: Value, files: Attachments, mut remaining: usize) -> Result<Self> {
        let mut read = |field: &Value| -> Result<Vec<u8>> {
            let bytes = files.read(field, MAX_MEDIA.min(remaining))?;
            remaining -= bytes.len();
            Ok(bytes)
        };
        let mut take = |key: &str| -> Result<Option<Vec<u8>>> {
            if request[key].is_object() {
                return Ok(Some(read(&request[key].take())?));
            }
            Ok(None)
        };
        let audio = take("audio")?;
        let image = take("image")?;
        input_media(&mut request, |field| {
            if !field.is_null() {
                ensure!(
                    field.is_object(),
                    "input media must be sent in a sealed attachment"
                );
                *field = Value::String(STANDARD.encode(read(field)?));
            }
            Ok(())
        })?;
        Ok(Self {
            request,
            audio,
            image,
        })
    }
}

pub fn next_input(socket: &UnixStream) -> Result<Option<RuntimeInput>> {
    while let Some((request, files)) = next_request(socket)? {
        let id = request["id"].as_str().unwrap_or("unknown").to_owned();
        match RuntimeInput::decode(request, files, MAX_TOTAL) {
            Ok(input) => return Ok(Some(input)),
            Err(error) => reply(
                socket,
                json!({"id":id,"error":"invalid_input","reason":error.to_string()}),
            )?,
        }
    }
    Ok(None)
}

pub fn reply(socket: &UnixStream, mut event: Value) -> Result<()> {
    let mut files = Attachments::default();
    ensure!(event.get("audio").is_none(), "unexpected audio output");
    if let Some(encoded) = event.as_object_mut().and_then(|e| e.remove("image_base64")) {
        let encoded = encoded.as_str().context("invalid image output")?;
        ensure!(
            encoded.len() <= MAX_ENCODED_REPLY_IMAGE,
            "oversized image output"
        );
        let bytes = STANDARD.decode(encoded)?;
        validate_image(&event, &bytes)?;
        event["image"] = files.add(&bytes)?;
    }
    if let Some(masks) = event.get_mut("masks").and_then(Value::as_array_mut) {
        let mut packed = (masks.len() > MAX_FDS).then(Vec::new);
        for mask in masks {
            let encoded = mask
                .as_object_mut()
                .and_then(|m| m.remove("mask_base64"))
                .context("missing mask PNG")?;
            let png = STANDARD.decode(encoded.as_str().context("invalid mask PNG")?)?;
            mask["mask"] = attach_bytes(&mut files, packed.as_mut(), &png)?;
        }
        if let Some(packed) = packed {
            files.add(&packed)?;
        }
    }
    if let Some(result) = event["result"]
        .as_str()
        .filter(|s| s.len() > 16384 && s.len() <= MAX_MEDIA)
    {
        event["result_fd"] = files.add(result.as_bytes())?;
        event.as_object_mut().unwrap().remove("result");
    }
    let failed = event.get("error").is_some();
    if failed {
        event["done"] = true.into();
    }
    let continues = !failed && event["done"] != true;
    let mut frame = json!({"parameters":event});
    if failed {
        frame["error"] = "aileron.Runtime.Failed".into();
    }
    if continues {
        frame["continues"] = true.into();
    }
    write_frame(socket, &frame, &files)
}

fn validate_image(event: &Value, bytes: &[u8]) -> Result<()> {
    ensure!(
        bytes.len() <= MAX_REPLY_IMAGE
            && match event["mime_type"].as_str() {
                Some("image/png") => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
                Some("image/jpeg") => bytes.starts_with(b"\xff\xd8\xff"),
                _ => false,
            },
        "invalid reply image format or size"
    );
    ensure!(
        event["done"] != true
            && event
                .as_object()
                .unwrap()
                .keys()
                .all(|key| matches!(key.as_str(), "id" | "mime_type" | "done")),
        "expected a standalone image event"
    );
    Ok(())
}

pub fn next_event(socket: &UnixStream) -> Result<Value> {
    let (mut frame, files) = read_frame(socket)?.context("runtime closed before terminal reply")?;
    if let Some(error) = frame.get("error")
        && error != "aileron.Runtime.Failed"
    {
        bail!("runtime Varlink error: {error}");
    }
    let mut event = frame
        .get_mut("parameters")
        .filter(|v| v.is_object())
        .context("missing runtime event")?
        .take();
    ensure!(
        match event.get("error") {
            Some(code) =>
                frame.get("error").is_some() && code.as_str().is_some_and(|s| !s.is_empty()),
            None => frame.get("error").is_none(),
        },
        "inconsistent Varlink error"
    );
    ensure!(event.get("audio").is_none(), "unexpected audio output");
    ensure!(
        event.get("image_base64").is_none(),
        "image must be a sealed attachment"
    );
    if let Some(reference) = event.as_object_mut().unwrap().remove("image") {
        let bytes = files.read(&reference, MAX_REPLY_IMAGE)?;
        validate_image(&event, &bytes)?;
        event["image_base64"] = STANDARD.encode(bytes).into();
    }
    if let Some(masks) = event.get_mut("masks").and_then(Value::as_array_mut) {
        let mut remaining = MAX_TOTAL;
        for mask in masks {
            let fields = mask.as_object_mut().context("invalid mask")?;
            ensure!(
                !fields.contains_key("mask_base64"),
                "mask PNG must be sent in a sealed attachment"
            );
            let reference = fields.remove("mask").context("missing mask attachment")?;
            let png = files.read(&reference, remaining.min(MAX_MEDIA))?;
            remaining -= png.len();
            fields.insert("mask_base64".into(), STANDARD.encode(png).into());
        }
    }
    if let Some(reference) = event.as_object_mut().unwrap().remove("result_fd") {
        ensure!(event.get("result").is_none(), "ambiguous structured result");
        event["result"] = String::from_utf8(files.read(&reference, MAX_MEDIA)?)?.into();
    }
    ensure!(
        (frame["continues"] == true) != (event["done"] == true)
            && (frame.get("error").is_none() || event["done"] == true),
        "inconsistent terminal event"
    );
    Ok(event)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_probe_rejects_malformed_get_info_replies() {
        let parameters = json!({
            "vendor":"Test", "product":"Test runtime", "version":"1",
            "url":"https://example.org", "interfaces":["org.varlink.service"]
        });
        for reply in [
            json!({"parameters":{
                "vendor":"Test", "product":"Test runtime", "version":"1",
                "url":"https://example.org", "interfaces":[42]
            }}),
            json!({"parameters":["Test","Test runtime","1","https://example.org",["org.varlink.service"]]}),
            json!([null, null, parameters]),
        ] {
            let (client, server) = UnixStream::pair().unwrap();
            write_frame(&server, &reply, &Attachments::default()).unwrap();
            assert_eq!(
                probe_runtime(&client, || Ok(())).unwrap_err().to_string(),
                "invalid Varlink GetInfo reply"
            );
        }
    }

    #[test]
    fn adjacent_frames_keep_their_own_descriptors() {
        let (sender, receiver) = UnixStream::pair().unwrap();
        for data in [None, Some(b"first".as_slice()), Some(b"second"), None] {
            let mut files = Attachments::default();
            let value = data
                .map(|bytes| files.add(bytes).unwrap())
                .unwrap_or(Value::Null);
            write_frame(&sender, &value, &files).unwrap();
        }
        drop(sender);
        for data in [None, Some(b"first".as_slice()), Some(b"second"), None] {
            let (value, files) = read_frame(&receiver).unwrap().unwrap();
            if let Some(data) = data {
                assert_eq!(files.read(&value, MAX_MEDIA).unwrap(), data);
            } else {
                assert!(files.0.is_empty());
                assert_eq!(value, Value::Null);
            }
        }
        assert!(read_frame(&receiver).unwrap().is_none());
    }

    #[test]
    fn mutable_or_incorrectly_sized_fds_are_rejected() {
        let (sender, receiver) = UnixStream::pair().unwrap();
        let unsealed = memfd_create("test", MemfdFlags::ALLOW_SEALING).unwrap();
        write_frame(
            &sender,
            &Value::Null,
            &Attachments(vec![File::from(unsealed)]),
        )
        .unwrap();
        assert!(read_frame(&receiver).is_err());
        let mut files = Attachments::default();
        let mut reference = files.add(b"pcm").unwrap();
        reference["offset"] = Value::Null;
        assert_eq!(files.read(&reference, MAX_MEDIA).unwrap(), b"pcm");
        reference["size"] = 2.into();
        assert!(files.read(&reference, MAX_MEDIA).is_err());
        reference["size"] = 3.into();
        assert!(files.read(&reference, 2).is_err());
    }

    #[test]
    fn optional_reasoning_accepts_null() {
        let (client, server) = UnixStream::pair().unwrap();
        for value in [Value::Null, json!(false), json!(true)] {
            call(
                &client,
                json!({"id":"one","type":"generate","include_reasoning":value}),
                None,
            )
            .unwrap();
            let (request, _) = next_request(&server).unwrap().unwrap();
            assert_eq!(
                request.get("include_reasoning"),
                value.as_bool().map(|_| &value)
            );
        }
    }

    #[test]
    fn decoded_media_budget_counts_each_reference() {
        let decode = |budget| {
            let mut files = Attachments::default();
            let reference = files.add(b"pcm").unwrap();
            let request = json!({"audio":reference,"input":[{"content":[{"image":reference}]}]});
            RuntimeInput::decode(request, files, budget)
        };
        assert!(decode(5).is_err());
        assert_eq!(decode(6).unwrap().audio.unwrap(), b"pcm");
    }

    #[test]
    fn reply_images_require_a_separate_sealed_frame() {
        let (sender, receiver) = UnixStream::pair().unwrap();
        let image = json!({"id":"one","mime_type":"image/png","image_base64":"iVBORw0KGgo="});
        reply(&sender, image.clone()).unwrap();
        let (frame, files) = read_frame(&receiver).unwrap().unwrap();
        let part: idl::Generate_Reply =
            serde_json::from_value(frame["parameters"].clone()).unwrap();
        assert!(part.image.is_some());
        assert!(frame["parameters"].get("image_base64").is_none());
        write_frame(&sender, &frame, &files).unwrap();
        assert_eq!(next_event(&receiver).unwrap(), image);

        write_frame(
            &sender,
            &json!({"continues":true,"parameters":image}),
            &Attachments::default(),
        )
        .unwrap();
        assert!(next_event(&receiver).is_err());
        for (field, value) in [
            ("done", json!(true)),
            ("token", json!("ambiguous")),
            ("mime_type", json!("image/jpeg")),
        ] {
            let mut invalid = frame.clone();
            invalid["parameters"][field] = value;
            write_frame(&sender, &invalid, &files).unwrap();
            assert!(next_event(&receiver).is_err());
        }
    }

    #[test]
    fn generate_reply_supports_tool_calls() {
        let reply: idl::Generate_Reply = serde_json::from_value(json!({"id":"one", "done":true, "tool_calls":[{"id":"call","name":"lookup","arguments_json":"{}"}]})).unwrap();
        assert_eq!(reply.tool_calls.unwrap()[0].name, "lookup");
    }

    #[test]
    fn unary_detect_does_not_forward_streaming_generation_options() {
        let (client, server) = UnixStream::pair().unwrap();
        call(
            &client,
            json!({"id":"one", "type":"detect", "include_reasoning":true}),
            Some(InputMedia::Image(b"test")),
        )
        .unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        assert!(next_request(&server).unwrap().is_none());
        let event = next_event(&client).unwrap();
        assert_eq!(event["error"], "invalid_input");
        assert_eq!(event["id"], "one");
    }

    #[test]
    fn many_media_parts_share_a_sealed_file() {
        let parts: Vec<_> = (0..=MAX_FDS)
            .map(|i| json!({"image": STANDARD.encode([i as u8])}))
            .collect();
        let (frame, files) = prepare_call(
            json!({"type":"generate","input":[{"content": parts}]}),
            None,
        )
        .unwrap();
        assert_eq!(files.0.len(), 1);
        for (i, part) in frame["parameters"]["input"][0]["content"]
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
        {
            assert_eq!(files.read(&part["image"], 1).unwrap(), [i as u8]);
        }
    }

    #[test]
    fn structured_result_larger_than_one_attachment_stays_inline() {
        let (sender, receiver) = UnixStream::pair().unwrap();
        let writer = std::thread::spawn(move || {
            let result = "x".repeat(MAX_MEDIA + 1);
            reply(&sender, json!({"result": result, "done": true})).unwrap();
        });
        let (frame, files) = read_frame(&receiver).unwrap().unwrap();
        writer.join().unwrap();
        assert!(files.0.is_empty());
        let result = frame["parameters"]["result"].as_str().unwrap();
        assert_eq!(result.len(), MAX_MEDIA + 1);
        assert!(result.bytes().all(|byte| byte == b'x'));
    }

    #[test]
    fn malformed_streams_do_not_become_successful_replies() {
        let (mut sender, receiver) = UnixStream::pair().unwrap();
        for frame in [
            json!({"parameters":"invalid"}),
            json!({"continues":true,"parameters":{"audio":"AQI="}}),
            json!({"error":"aileron.Runtime.Failed","parameters":{"error":"invalid_audio"}}),
            json!({"error":"aileron.Runtime.Failed","parameters":{"error":null,"embedding":[1.0],"done":true}}),
            json!({"continues":true,"parameters":{"done":true}}),
        ] {
            write_frame(&sender, &frame, &Attachments::default()).unwrap();
            assert!(next_event(&receiver).is_err());
        }
        sender.write_all(b"{").unwrap();
        drop(sender);
        assert!(read_frame(&receiver).is_err());
    }
}
