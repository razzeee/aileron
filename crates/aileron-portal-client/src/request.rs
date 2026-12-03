use crate::{BUS, Options, PATH, REQUEST, string_option};
use anyhow::{Context, Result, ensure};
use futures_lite::StreamExt;
use serde::Serialize;
use std::{num::NonZeroUsize, time::Duration};
use uuid::Uuid;
use zbus::{Connection, DynamicType, MatchRule, Message, MessageStream, OwnedObjectPath};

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
}

impl Request {
    pub(crate) async fn start<B: Serialize + DynamicType>(
        connection: &Connection,
        interface: &'static str,
        method: &str,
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
        let signals =
            MessageStream::for_match_rule(rule, connection, NonZeroUsize::new(1024)).await?;
        let mut handle = Handle::new(connection, path, REQUEST);
        let reply = connection
            .call_method(Some(BUS), PATH, Some(interface), method, &body(options))
            .await?;
        let returned: OwnedObjectPath = reply.body().deserialize()?;
        if returned != handle.path {
            handle.path = returned;
            anyhow::bail!("unexpected portal request handle: {}", handle.path);
        }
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
        })
    }

    pub(crate) async fn response(self) -> Result<Options> {
        let (_, values) = self.receive(Some(()), None, |_, _, _| Ok(None)).await?;
        Ok(values)
    }

    pub(crate) async fn stream<T>(
        self,
        after_response_timeout: Option<Duration>,
        model: impl FnMut(&str, &Message, &OwnedObjectPath) -> Result<Option<T>>,
    ) -> Result<(T, Options)> {
        self.receive(None, after_response_timeout, model).await
    }

    async fn receive<T>(
        mut self,
        mut terminal: Option<T>,
        after_response_timeout: Option<Duration>,
        mut model: impl FnMut(&str, &Message, &OwnedObjectPath) -> Result<Option<T>>,
    ) -> Result<(T, Options)> {
        let mut response = None;
        let mut deadline = None;
        loop {
            let next = self.signals.next();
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
                ensure!(
                    code == 0,
                    "{}",
                    values
                        .get("error")
                        .and_then(|v| <&str>::try_from(v).ok())
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("portal request failed with response {code}"))
                );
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
