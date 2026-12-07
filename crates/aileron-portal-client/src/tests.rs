use super::*;
use crate::request::object_path;
use futures_lite::StreamExt;
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use zbus::{MatchRule, MessageStream, OwnedFd, connection::Builder};

struct TestPortal {
    _bus: Child,
    client: Client,
    service: Connection,
    calls: MessageStream,
}

#[test]
fn recognizes_public_and_wrapped_context_errors() {
    let exceeded = |name: &str, message: &str| {
        PortalError {
            code: 2,
            error_name: Some(name.into()),
            message: Some(message.into()),
        }
        .context_window_exceeded()
    };
    assert!(exceeded(
        "org.freedesktop.portal.Error.ContextWindowExceeded",
        "Too long"
    ));
    assert!(exceeded(
        "org.freedesktop.DBus.Error.Failed",
        "aileron.Inference.ContextWindowExceeded: input exceeds context"
    ));
    assert!(!exceeded(
        "org.freedesktop.DBus.Error.AccessDenied",
        "Model permission denied"
    ));
}

impl TestPortal {
    async fn new() -> Result<Self> {
        let mut bus = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let mut address = String::new();
        BufReader::new(bus.stdout.take().unwrap())
            .read_line(&mut address)
            .await?;
        let service = Builder::address(address.trim()).name(BUS).build().await?;
        let client = Client(Builder::address(address.trim()).build().await?);
        let rule = MatchRule::builder()
            .msg_type(zbus::message::Type::MethodCall)
            .build()?;
        let calls = MessageStream::for_match_rule(rule, &service, None).await?;
        Ok(Self {
            _bus: bus,
            client,
            service,
            calls,
        })
    }

    async fn call(&mut self, interface: &str, member: &str) -> Result<Message> {
        let message = self.calls.next().await.context("missing method call")??;
        assert_eq!(message.header().member().unwrap().as_str(), member);
        assert_eq!(message.header().interface().unwrap().as_str(), interface);
        Ok(message)
    }

    async fn response(&self, path: &OwnedObjectPath, code: u32, values: Options) -> Result<()> {
        self.service
            .emit_signal(
                None::<()>,
                path.as_str(),
                REQUEST,
                "Response",
                &(code, values),
            )
            .await?;
        Ok(())
    }

    async fn session(&mut self) -> Result<Session> {
        let client = self.client.clone();
        let app = client.create_session(
            ModelPortal::Language,
            "",
            "language.analyze",
            "instructions",
        );
        let portal = async {
            let call = self
                .call(ModelPortal::Language.interface(), "CreateSession")
                .await?;
            let (_, _, _, options): (String, String, String, Options) =
                call.body().deserialize()?;
            let request = self.path("request", &options, "handle_token")?;
            let session = self.path("session", &options, "session_handle_token")?;
            let values = Options::from([(
                "session_handle".into(),
                OwnedVariant::try_from(Variant::from(session))?,
            )]);
            self.response(&request, 0, values).await?;
            self.service.reply(&call.header(), &request).await?;
            anyhow::Ok(())
        };
        let (session, ()) = tokio::try_join!(app, portal)?;
        Ok(session)
    }

    fn path(&self, kind: &str, options: &Options, key: &str) -> Result<OwnedObjectPath> {
        let token = <&str>::try_from(&options[key])?;
        object_path(&self.client.0, kind, token)
    }

    async fn generation(&mut self) -> Result<(Message, OwnedObjectPath, OwnedObjectPath)> {
        let call = self
            .call(ModelPortal::Language.interface(), "StreamResponse")
            .await?;
        let (session, _, _, options): (OwnedObjectPath, String, Vec<OwnedFd>, Options) =
            call.body().deserialize()?;
        Ok((
            call,
            self.path("request", &options, "handle_token")?,
            session,
        ))
    }

    async fn token(
        &self,
        request: &OwnedObjectPath,
        session: &OwnedObjectPath,
        text: &str,
    ) -> Result<()> {
        self.service
            .emit_signal(
                None::<()>,
                PATH,
                ModelPortal::Language.interface(),
                "TokenReceived",
                &(request, session, text, true),
            )
            .await?;
        Ok(())
    }
}

#[tokio::test]
async fn annotated_reply_pairs_the_image_with_the_answer() -> Result<()> {
    let mut portal = TestPortal::new().await?;
    let session = portal.session().await?;
    let input = File::open("/dev/null")?;
    let media = [input];
    let app = session.annotate("screenshot", &media, Options::new());
    let service = async {
        let call = portal
            .call(ModelPortal::Language.interface(), "StreamAnnotate")
            .await?;
        let (session, _, files, opts): (OwnedObjectPath, String, Vec<OwnedFd>, Options) =
            call.body().deserialize()?;
        assert_eq!(files.len(), 1);
        let request = portal.path("request", &opts, "handle_token")?;
        portal.service.reply(&call.header(), &request).await?;
        let document = File::open("/dev/zero")?;
        portal
            .service
            .emit_signal(
                None::<()>,
                PATH,
                ModelPortal::Language.interface(),
                "ImageReceived",
                &(&request, &session, "image/svg+xml", Fd::from(&document)),
            )
            .await?;
        portal.token(&request, &session, "Look here").await?;
        portal.response(&request, 0, Options::new()).await
    };
    let (result, ()) = tokio::try_join!(app, service)?;
    assert_eq!(result.answer, "Look here");
    let mut byte = [1];
    std::io::Read::read_exact(&mut &result.image, &mut byte)?;
    assert_eq!(byte, [0]);
    Ok(())
}

#[tokio::test]
async fn spoken_reply_continues_after_final_text_token() -> Result<()> {
    let mut portal = TestPortal::new().await?;
    let session = portal.session().await?;
    let mut events = Vec::new();
    let app = session.respond_spoken("read this", &[], Options::new(), |event| {
        events.push(event);
        Ok(())
    });
    let service = async {
        let call = portal
            .call(ModelPortal::Language.interface(), "StreamSpokenResponse")
            .await?;
        let (session, _, _, opts): (OwnedObjectPath, String, Vec<OwnedFd>, Options) =
            call.body().deserialize()?;
        let request = portal.path("request", &opts, "handle_token")?;
        portal.service.reply(&call.header(), &request).await?;
        portal.token(&request, &session, "Answer").await?;
        for (pcm, done) in [(vec![1u8, 2], false), (vec![], true)] {
            portal
                .service
                .emit_signal(
                    None::<()>,
                    PATH,
                    ModelPortal::Language.interface(),
                    "AudioReceived",
                    &(&request, &session, pcm, 16000u32, 1u32, "s16le", done),
                )
                .await?;
        }
        portal.response(&request, 0, Options::new()).await
    };
    tokio::try_join!(app, service)?;
    assert!(matches!(events.as_slice(), [
        SpokenReplyEvent::Text(TextEvent::Token { text, done: true }),
        SpokenReplyEvent::Audio { pcm, sample_rate: 16000, channels: 1, done: false },
        SpokenReplyEvent::Audio { done: true, .. },
    ] if text == "Answer" && pcm == &[1, 2]));
    Ok(())
}

#[tokio::test]
async fn availability_preserves_unknown_status() -> Result<()> {
    let mut portal = TestPortal::new().await?;
    let client = portal.client.clone();
    let app = client.get_use_case_availability(ModelPortal::Vision, "vision.describe");
    let service = async {
        let call = portal
            .call(ModelPortal::Vision.interface(), "GetUseCaseAvailability")
            .await?;
        let (task, options): (String, Options) = call.body().deserialize()?;
        assert_eq!(task, "vision.describe");
        assert!(options.is_empty());
        portal
            .service
            .reply(&call.header(), &((false, "future_status", "not ready"),))
            .await?;
        anyhow::Ok(())
    };
    let (availability, ()) = tokio::try_join!(app, service)?;
    assert!(!availability.is_available);
    assert_eq!(availability.status, "future_status");
    assert_eq!(availability.reason, "not ready");
    Ok(())
}

#[tokio::test]
async fn embedding_preserves_pipeline_id() -> Result<()> {
    let mut portal = TestPortal::new().await?;
    let session = portal.session().await?;
    let app = session.embed("sample", Options::new());
    let service = async {
        let call = portal
            .call(ModelPortal::Language.interface(), "StreamEmbed")
            .await?;
        let (session, _, options): (OwnedObjectPath, String, Options) =
            call.body().deserialize()?;
        let path = portal.path("request", &options, "handle_token")?;
        portal
            .service
            .emit_signal(
                None::<()>,
                PATH,
                ModelPortal::Language.interface(),
                "EmbeddingReceived",
                &(&path, session, vec![0.25f64], "pipeline-a", true),
            )
            .await?;
        portal.response(&path, 0, Options::new()).await?;
        portal.service.reply(&call.header(), &path).await?;
        anyhow::Ok(())
    };
    let (embedding, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::try_join!(app, service)
    })
    .await??;
    assert_eq!(embedding.vector, [0.25]);
    assert_eq!(embedding.embedding_pipeline_id, "pipeline-a");
    Ok(())
}

#[tokio::test]
async fn fast_portal_can_finish_before_returning_the_handle() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut portal = TestPortal::new().await?;
        let session = portal.session().await?;
        for response_first in [true, false] {
            let mut answer = String::new();
            let app = session.respond("[]", &[], Options::new(), |event| {
                if let TextEvent::Token { text, .. } = event {
                    answer.push_str(&text);
                }
                Ok(())
            });
            let service = async {
                let (call, predicted, session) = portal.generation().await?;
                let request = OwnedObjectPath::try_from(format!("{predicted}/suffix"))?;
                portal
                    .token(&predicted, &session, "occupied request")
                    .await?;
                portal.response(&predicted, 1, Options::new()).await?;
                let other = OwnedObjectPath::try_from("/other")?;
                portal.token(&other, &session, "wrong request").await?;
                portal.token(&request, &other, "wrong session").await?;
                if response_first {
                    portal.response(&request, 0, Options::new()).await?;
                }
                portal.token(&request, &session, "answer").await?;
                if !response_first {
                    portal.response(&request, 0, Options::new()).await?;
                }
                portal.service.reply(&call.header(), &request).await?;
                anyhow::Ok(())
            };
            tokio::try_join!(app, service)?;
            assert_eq!(answer, "answer");
        }
        let session_path = session.handle.path.clone();
        drop(session);
        let close = portal.call(SESSION, "Close").await?;
        assert_eq!(
            close.header().path().unwrap().as_str(),
            session_path.as_str()
        );
        portal.service.reply(&close.header(), &()).await?;
        anyhow::Ok(())
    })
    .await?
}

#[tokio::test]
async fn abandoning_a_call_closes_the_request_without_waiting_for_a_response() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut portal = TestPortal::new().await?;
        let session = portal.session().await?;
        let app = session.respond("[]", &[], Options::new(), |_| Ok(()));
        let (call, path, _) = tokio::select! {
            _ = app => panic!("request completed without a response"),
            call = portal.generation() => call?,
        };
        let exported = OwnedObjectPath::try_from(format!("{path}/suffix"))?;
        portal.service.reply(&call.header(), &exported).await?;
        let close = portal.call(REQUEST, "Close").await?;
        assert_eq!(close.header().path().unwrap().as_str(), exported.as_str());
        portal.service.reply(&close.header(), &()).await?;

        let mut answer = String::new();
        let app = session.respond("[]", &[], Options::new(), |event| {
            if let TextEvent::Token { text, .. } = event {
                answer.push_str(&text);
            }
            Ok(())
        });
        let service = async {
            let (call, path, session) = portal.generation().await?;
            portal.service.reply(&call.header(), &path).await?;
            portal.token(&path, &session, "next answer").await?;
            portal.response(&path, 0, Options::new()).await
        };
        tokio::try_join!(app, service)?;
        assert_eq!(answer, "next answer");
        anyhow::Ok(())
    })
    .await?
}

#[tokio::test]
async fn guided_measurement_reserves_space_for_the_reply() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut portal = TestPortal::new().await?;
        let session = portal.session().await?;
        let fields = vec![("answer".into(), "string".into(), String::new(), true)];
        let media = [File::open("/dev/null")?];
        let input = GuidedInput {
            prompt: "latest message",
            fields: &fields,
            media: &media,
            ..Default::default()
        };
        for (tokens, fits) in [(512_i64, true), (513, false)] {
            let options = Options::from([("maximum_response_tokens".into(), 512_i64.into())]);
            let app = session.guided_request_fits(&input, options);
            let service = async {
                let call = portal
                    .call(ModelPortal::Language.interface(), "MeasureRequest")
                    .await?;
                type MeasureRequest = (
                    OwnedObjectPath,
                    String,
                    Vec<OwnedFd>,
                    bool,
                    Vec<Field>,
                    Vec<(String, String, String)>,
                    Options,
                );
                let (handle, prompt, files, guided, measured_fields, tools, options) =
                    call.body().deserialize::<MeasureRequest>()?;
                assert_eq!(handle, session.handle.path);
                assert_eq!(prompt, input.prompt);
                assert_eq!(files.len(), 1);
                assert!(guided && tools.is_empty());
                assert_eq!(measured_fields, fields);
                assert_eq!(i64::try_from(&options["maximum_response_tokens"])?, 512);
                let path = portal.path("request", &options, "handle_token")?;
                portal.service.reply(&call.header(), &path).await?;
                portal
                    .response(
                        &path,
                        0,
                        Options::from([
                            ("input_tokens".into(), tokens.into()),
                            ("context_window_tokens".into(), 1024_i64.into()),
                            ("requested_output_tokens".into(), 512_i64.into()),
                        ]),
                    )
                    .await
            };
            assert_eq!(tokio::try_join!(app, service)?.0, fits);
        }
        Ok(())
    })
    .await?
}

#[tokio::test]
async fn request_errors_preserve_code_name_and_message() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut portal = TestPortal::new().await?;
        let session = portal.session().await?;
        let app = session.respond("[]", &[], Options::new(), |_| Ok(()));
        let service = async {
            let (call, path, _) = portal.generation().await?;
            portal
                .response(
                    &path,
                    2,
                    Options::from([
                        ("error".into(), string_option("failed")),
                        ("error_name".into(), string_option("ContextWindowExceeded")),
                    ]),
                )
                .await?;
            portal.service.reply(&call.header(), &path).await?;
            anyhow::Ok(())
        };
        let (result, service) = tokio::join!(app, service);
        service?;
        let error = result.unwrap_err().downcast::<PortalError>()?;
        assert_eq!(error.to_string(), "failed");
        assert_eq!(error.code, 2);
        assert_eq!(error.error_name.as_deref(), Some("ContextWindowExceeded"));
        anyhow::Ok(())
    })
    .await?
}

#[tokio::test]
async fn drains_a_burst_larger_than_the_signal_queue_before_the_method_reply() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut portal = TestPortal::new().await?;
        let session = portal.session().await?;
        let mut tokens = 0;
        let app = session.respond("[]", &[], Options::new(), |event| {
            if let TextEvent::Token { text, .. } = event {
                assert_eq!(text, tokens.to_string());
                tokens += 1;
            }
            Ok(())
        });
        let service = async {
            let (call, request, session) = portal.generation().await?;
            for n in 0..1100 {
                portal
                    .service
                    .emit_signal(
                        None::<()>,
                        PATH,
                        ModelPortal::Language.interface(),
                        "TokenReceived",
                        &(&request, &session, n.to_string(), n == 1099),
                    )
                    .await?;
            }
            portal.response(&request, 0, Options::new()).await?;
            portal.service.reply(&call.header(), &request).await?;
            anyhow::Ok(())
        };
        tokio::try_join!(app, service)?;
        assert_eq!(tokens, 1100);
        anyhow::Ok(())
    })
    .await?
}

#[tokio::test]
async fn dropping_create_before_the_method_reply_closes_a_late_session() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut portal = TestPortal::new().await?;
        let client = portal.client.clone();
        let call = tokio::select! {
            _ = client.create_session(ModelPortal::Language, "", "language.analyze", "") => panic!("missing method reply"),
            call = portal.call(ModelPortal::Language.interface(), "CreateSession") => call?,
        };
        let (_, _, _, options): (String, String, String, Options) = call.body().deserialize()?;
        let request = portal.path("request", &options, "handle_token")?;
        let exported = OwnedObjectPath::try_from("/late/session")?;
        let values = Options::from([("session_handle".into(), OwnedVariant::try_from(Variant::from(exported.clone()))?)]);
        portal.response(&request, 0, values).await?;
        portal.service.reply(&call.header(), &request).await?;
        let close = portal.call(SESSION, "Close").await?;
        assert_eq!(close.header().path().unwrap().as_str(), exported.as_str());
        portal.service.reply(&close.header(), &()).await?;
        anyhow::Ok(())
    }).await?
}

#[tokio::test]
async fn dropping_create_cancels_the_exported_request_without_a_response() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut portal = TestPortal::new().await?;
        let client = portal.client.clone();
        let call = tokio::select! {
            _ = client.create_session(ModelPortal::Language, "", "language.analyze", "") => panic!("missing method reply"),
            call = portal.call(ModelPortal::Language.interface(), "CreateSession") => call?,
        };
        let (_, _, _, options): (String, String, String, Options) = call.body().deserialize()?;
        let request = portal.path("request", &options, "handle_token")?;
        portal.service.reply(&call.header(), &request).await?;
        let close = portal.call(REQUEST, "Close").await?;
        assert_eq!(close.header().path().unwrap().as_str(), request.as_str());
        portal.service.reply(&close.header(), &()).await?;
        let _next_session = portal.session().await?;
        anyhow::Ok(())
    }).await?
}
