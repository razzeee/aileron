use crate::{BUS, Options, PATH, PortalError, REQUEST, string_option};
use anyhow::{Context, Result, ensure};
use futures_lite::StreamExt;
use serde::Serialize;
use std::{collections::VecDeque, num::NonZeroUsize, time::Duration};
use uuid::Uuid;
use zbus::{Connection, DynamicType, MatchRule, Message, MessageStream, OwnedObjectPath};

const MAX_EARLY_BYTES: usize = 128 * 1024 * 1024;

pub(crate) struct Handle {
    connection: Connection,
    pub(crate) path: OwnedObjectPath,
    interface: &'static str,
    runtime: tokio::runtime::Handle,
    armed: bool,
}

impl Handle {
    pub(crate) fn new(
        connection: &Connection,
        path: OwnedObjectPath,
        interface: &'static str,
    ) -> Self {
        Self {
            connection: connection.clone(),
            path,
            interface,
            runtime: tokio::runtime::Handle::current(),
            armed: true,
        }
    }

    pub(crate) async fn close(mut self) -> Result<()> {
        close(&self.connection, &self.path, self.interface).await?;
        self.disarm();
        Ok(())
    }

    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }
}

async fn close(connection: &Connection, path: &OwnedObjectPath, interface: &str) -> Result<()> {
    tokio::time::timeout(
        Duration::from_secs(2),
        connection.call_method(Some(BUS), path.as_str(), Some(interface), "Close", &()),
    )
    .await??;
    Ok(())
}

impl Drop for Handle {
    fn drop(&mut self) {
        if self.armed {
            let connection = self.connection.clone();
            let path = self.path.clone();
            let interface = self.interface;
            self.runtime.spawn(async move {
                let _ = close(&connection, &path, interface).await;
            });
        }
    }
}

pub(crate) fn token() -> String {
    Uuid::new_v4().simple().to_string()
}

pub(crate) fn object_path(
    connection: &Connection,
    kind: &str,
    token: &str,
) -> Result<OwnedObjectPath> {
    let sender = connection
        .unique_name()
        .context("portal connection has no unique bus name")?
        .as_str()
        .trim_start_matches(':')
        .replace('.', "_");
    Ok(OwnedObjectPath::try_from(format!(
        "{PATH}/{kind}/{sender}/{token}"
    ))?)
}

pub(crate) struct Request {
    handle: Handle,
    owner: zbus::names::OwnedUniqueName,
    interface: &'static str,
    signals: MessageStream,
    early: VecDeque<Message>,
}

fn matches_prediction(path: &str, prediction: &OwnedObjectPath) -> bool {
    path == prediction.as_str()
        || path
            .strip_prefix(prediction.as_str())
            .is_some_and(|suffix| suffix.starts_with('/'))
}

fn is_for_request(message: &Message, request: &OwnedObjectPath, interface: &str) -> bool {
    let header = message.header();
    let path = header.path().map(|p| p.as_str());
    if path.is_some_and(|path| matches_prediction(path, request)) {
        return true;
    }
    path == Some(PATH)
        && header.interface().is_some_and(|i| i.as_str() == interface)
        && message
            .body()
            .deserialize_ignore_signature::<zbus::ObjectPath<'_>>()
            .is_ok_and(|id| matches_prediction(id.as_str(), request))
}

impl Request {
    pub(crate) async fn start<B: Serialize + DynamicType + Send + Sync + 'static>(
        connection: &Connection,
        interface: &'static str,
        method: &'static str,
        mut options: Options,
        body: impl FnOnce(Options) -> B,
    ) -> Result<Self> {
        let token = token();
        let path = object_path(connection, "request", &token)?;
        options.insert("handle_token".into(), string_option(&token));

        // One subscription preserves ordering between model signals and Response,
        // including signals sent before the method reply.
        let rule = MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender(BUS)
            .path_namespace(PATH)
            .build()?;
        let mut signals =
            MessageStream::for_match_rule(rule, connection, NonZeroUsize::new(1024)).await?;
        let body = body(options);
        let connection = connection.clone();
        // If the caller cancels during the method call, finish reading the reply
        // so that Drop closes the exported handle, not another request at the prediction.
        let finish_call = async move {
            let call = connection.call_method(Some(BUS), PATH, Some(interface), method, &body);
            tokio::pin!(call);
            let mut early = VecDeque::new();
            let mut queued_bytes = 0;
            let reply = loop {
                tokio::select! {
                    biased;
                    reply = &mut call => break reply?,
                    message = signals.next() => {
                        let message = message.context("portal closed before returning a request handle")??;
                        if queued_bytes <= MAX_EARLY_BYTES && is_for_request(&message, &path, interface) {
                            queued_bytes += message.data().len();
                            if queued_bytes <= MAX_EARLY_BYTES {
                                early.push_back(message);
                            }
                        }
                    }
                }
            };
            let returned: OwnedObjectPath = reply.body().deserialize()?;
            ensure!(
                matches_prediction(returned.as_str(), &path),
                "unexpected portal request handle: {returned}"
            );
            let handle = Handle::new(&connection, returned, REQUEST);
            ensure!(
                queued_bytes <= MAX_EARLY_BYTES,
                "portal sent too much data before returning the request handle"
            );
            let owner = reply
                .header()
                .sender()
                .context("portal reply has no sender")?
                .to_owned()
                .into();
            Ok(Self {
                handle,
                owner,
                interface,
                signals,
                early,
            })
        };
        tokio::spawn(finish_call).await?
    }

    pub(crate) async fn response(&mut self) -> Result<Options> {
        let (_, values) = self.receive(Some(()), None, |_, _, _| Ok(None)).await?;
        Ok(values)
    }

    pub(crate) async fn response_until_cancelled(
        mut self,
        cancelled: impl Future<Output = ()>,
    ) -> Result<Options> {
        let connection = self.handle.connection.clone();
        let path = self.handle.path.clone();
        let cancel = async {
            cancelled.await;
            close(&connection, &path, REQUEST).await
        };
        tokio::select! {
            biased;
            response = self.response() => response,
            result = cancel => {
                if let Err(error) = result {
                    // A completed request is already unexported. Its Response
                    // carries the actual session path, which can differ from our token.
                    return tokio::time::timeout(Duration::from_secs(2), self.response())
                        .await.unwrap_or(Err(error));
                }
                self.handle.disarm();
                anyhow::bail!("portal request cancelled")
            }
        }
    }

    pub(crate) async fn stream<T>(
        mut self,
        after_response_timeout: Option<Duration>,
        model: impl FnMut(&str, &Message, &OwnedObjectPath) -> Result<Option<T>>,
    ) -> Result<(T, Options)> {
        self.receive(None, after_response_timeout, model).await
    }

    async fn receive<T>(
        &mut self,
        mut terminal: Option<T>,
        after_response_timeout: Option<Duration>,
        mut model: impl FnMut(&str, &Message, &OwnedObjectPath) -> Result<Option<T>>,
    ) -> Result<(T, Options)> {
        let mut response = None;
        let mut deadline = None;
        loop {
            let next = async {
                match self.early.pop_front() {
                    Some(message) => Some(Ok(message)),
                    None => self.signals.next().await,
                }
            };
            let message = if let Some(deadline) = deadline {
                tokio::time::timeout_at(deadline, next)
                    .await
                    .context("vision depth request completed without a depth signal")?
            } else {
                next.await
            }
            .context("portal closed before completing the request")??;
            let header = message.header();
            let member = header
                .member()
                .map(|name| name.as_str())
                .unwrap_or_default();
            let path = header.path().map(|p| p.as_str());
            let interface = header.interface().map(|i| i.as_str());
            if header
                .sender()
                .is_none_or(|sender| sender.as_str() != self.owner.as_str())
            {
                continue;
            }
            if path == Some(self.handle.path.as_str())
                && interface == Some(REQUEST)
                && member == "Response"
            {
                self.handle.disarm();
                let (code, values): (u32, Options) = message.body().deserialize()?;
                if code != 0 {
                    let string = |key| {
                        values
                            .get(key)
                            .and_then(|v| <&str>::try_from(v).ok())
                            .map(str::to_owned)
                    };
                    return Err(PortalError {
                        code,
                        error_name: string("error_name"),
                        message: string("error"),
                    }
                    .into());
                }
                response = Some(values);
                deadline = after_response_timeout.map(|t| tokio::time::Instant::now() + t);
            } else if terminal.is_none() && path == Some(PATH) && interface == Some(self.interface)
            {
                terminal = model(member, &message, &self.handle.path)?;
            }
            if response.is_some()
                && let Some(value) = terminal.take()
            {
                return Ok((value, response.take().unwrap()));
            }
            tokio::task::yield_now().await;
        }
    }
}
