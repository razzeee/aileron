use futures_lite::StreamExt;
use serde::Serialize;
use zbus::proxy::SignalStream;
use zbus::wire::DynamicDeserialize;
use zbus::{AsyncDrop, Connection, DynamicType, Message, Proxy, Result, block_on};

// Keep the existing synchronous workers on a shared runtime that continues
// processing D-Bus traffic between calls (zbus's tokio-multithread feature).
pub(super) struct BlockingProxy<'a>(Proxy<'a>);

impl<'a> BlockingProxy<'a> {
    pub(super) fn new(
        connection: &Connection,
        bus: &'a str,
        path: &'a str,
        interface: &'a str,
    ) -> Result<Self> {
        block_on(Proxy::new(connection, bus, path, interface)).map(Self)
    }

    pub(super) fn call<B, R>(&self, method: &str, body: &B) -> Result<R>
    where
        B: Serialize + DynamicType,
        R: for<'de> DynamicDeserialize<'de>,
    {
        block_on(self.0.call(method, body))
    }

    pub(super) fn call_method<B: Serialize + DynamicType>(
        &self,
        method: &str,
        body: &B,
    ) -> Result<Message> {
        block_on(self.0.call_method(method, body))
    }

    pub(super) fn destination(&self) -> &zbus::names::BusName<'a> {
        self.0.destination()
    }

    pub(super) fn receive_signal(&self, name: &'static str) -> Result<SignalIterator> {
        block_on(self.0.receive_signal(name)).map(|stream| SignalIterator(Some(stream)))
    }

    pub(super) fn receive_all_signals(&self) -> Result<SignalIterator> {
        block_on(self.0.receive_all_signals()).map(|stream| SignalIterator(Some(stream)))
    }
}

pub(super) struct SignalIterator(Option<SignalStream<'static>>);

impl SignalIterator {
    pub(super) async fn next_async(&mut self) -> Option<Message> {
        self.0.as_mut()?.next().await
    }
}

impl Iterator for SignalIterator {
    type Item = Message;

    fn next(&mut self) -> Option<Self::Item> {
        block_on(self.next_async())
    }
}

impl Drop for SignalIterator {
    fn drop(&mut self) {
        if let Some(stream) = self.0.take() {
            block_on(stream.async_drop());
        }
    }
}
