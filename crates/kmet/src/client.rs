//! Local in-process op/event channel between the TUI and the `FreeHand` loop.

use std::{fmt, sync::Arc, time::Duration};

use ante_llm::client::ChatClient;
use ante_protocol_shape::{EventMsg, Evt, Id, Op, OpMsg, op_msg};
use tokio::sync::mpsc;

const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

/// The local agent loop is gone and no longer accepts ops.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Closed;

impl fmt::Display for Closed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("connection closed")
    }
}

impl std::error::Error for Closed {}

/// Sends ops to the local agent loop.
#[derive(Clone)]
pub(crate) struct OpSender {
    inner: mpsc::Sender<OpMsg>,
}

impl OpSender {
    pub(crate) const fn new(inner: mpsc::Sender<OpMsg>) -> Self {
        Self { inner }
    }

    async fn send(&self, msg: OpMsg) -> Result<(), Closed> {
        self.inner.send(msg).await.map_err(|_| Closed)
    }
}

/// One local UI connection to the `FreeHand` agent loop.
pub(crate) struct Client {
    sender: OpSender,
    receiver: mpsc::UnboundedReceiver<EventMsg>,
    backend: Option<Arc<dyn ChatClient>>,
    closed: bool,
}

impl Client {
    pub(crate) fn from_parts(
        sender: OpSender,
        receiver: mpsc::UnboundedReceiver<EventMsg>,
    ) -> Self {
        Self {
            sender,
            receiver,
            backend: None,
            closed: false,
        }
    }

    pub(crate) fn with_backend(mut self, backend: Arc<dyn ChatClient>) -> Self {
        self.backend = Some(backend);
        self
    }

    pub(crate) fn backend(&self) -> Option<Arc<dyn ChatClient>> {
        self.backend.clone()
    }

    /// Stamp and send one op, returning its id.
    pub(crate) async fn send(&self, op: Op) -> Result<Id, Closed> {
        let msg = op_msg(op);
        let id = msg.id;
        self.sender.send(msg).await?;
        Ok(id)
    }

    /// Wait for the next event, or `None` when the agent loop has stopped.
    pub(crate) async fn next_event(&mut self) -> Option<EventMsg> {
        self.receiver.recv().await
    }

    /// Stop the agent loop and wait for its final `Goodbye`.
    pub(crate) async fn close(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        let sender = &self.sender;
        let receiver = &mut self.receiver;
        let _ = tokio::time::timeout(CLOSE_TIMEOUT, async {
            let _ = sender.send(op_msg(Op::Shutdown)).await;
            while let Some(msg) = receiver.recv().await {
                if matches!(msg.event, Evt::Goodbye) {
                    break;
                }
            }
        })
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;

    #[tokio::test(start_paused = true)]
    async fn close_times_out_when_goodbye_never_arrives() {
        let (op_tx, _op_rx) = mpsc::channel(1);
        let (_event_tx, event_rx) = mpsc::unbounded_channel();
        let mut client = Client::from_parts(OpSender::new(op_tx), event_rx);
        client.close().await;
        assert!(client.closed);
    }
}
