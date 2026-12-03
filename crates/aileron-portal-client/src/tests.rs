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
                let (call, request, session) = portal.generation().await?;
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
        let close = portal.call(REQUEST, "Close").await?;
        assert_eq!(close.header().path().unwrap().as_str(), path.as_str());
        portal.service.reply(&close.header(), &()).await?;
        portal.service.reply(&call.header(), &path).await?;

        let app = session.respond("[]", &[], Options::new(), |_| Ok(()));
        let service = async {
            let (call, path, _) = portal.generation().await?;
            portal
                .response(
                    &path,
                    2,
                    Options::from([("error".into(), string_option("failed"))]),
                )
                .await?;
            portal.service.reply(&call.header(), &path).await?;
            anyhow::Ok(())
        };
        let (result, service) = tokio::join!(app, service);
        service?;
        assert_eq!(result.unwrap_err().to_string(), "failed");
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
