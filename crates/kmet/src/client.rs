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

/// Local notice that does not go through the shared Ante event protocol.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Notice {
    /// A validated display summary for one Bash tool call.
    ToolSummary {
        /// Session that owns the tool call.
        session_id: Id,
        /// Tool call id to update.
        tool_use_id: String,
        /// One-line summary text.
        summary: String,
    },
    /// Session became writable or read-only for this Kmet instance.
    SessionMode {
        /// Session whose mode changed.
        session_id: Id,
        /// True when another Kmet instance owns the active session lock.
        read_only: bool,
    },
}

/// One event consumed by the TUI loop.
pub(crate) enum ClientEvent {
    /// Agent protocol event, or `None` when the event channel closed.
    Agent(Option<EventMsg>),
    /// Kmet-local notice.
    Notice(Notice),
}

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
    notices: Option<mpsc::UnboundedReceiver<Notice>>,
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
            notices: None,
            backend: None,
            closed: false,
        }
    }

    /// Attach the local notice channel owned by this agent session.
    pub(crate) fn with_notices(mut self, notices: mpsc::UnboundedReceiver<Notice>) -> Self {
        self.notices = Some(notices);
        self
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

    /// Wait for the next agent event and discard local notices.
    pub(crate) async fn next_event(&mut self) -> Option<EventMsg> {
        loop {
            let Self {
                receiver, notices, ..
            } = self;
            if let Some(notice_rx) = notices.as_mut() {
                tokio::select! {
                    message = receiver.recv() => return message,
                    note = notice_rx.recv() => {
                        if note.is_none() {
                            *notices = None;
                        }
                    }
                }
            } else {
                return receiver.recv().await;
            }
        }
    }

    /// Wait for the next TUI event, including local notices.
    pub(crate) async fn next_ui_event(&mut self) -> ClientEvent {
        loop {
            let Self {
                receiver, notices, ..
            } = self;
            if let Some(notice_rx) = notices.as_mut() {
                tokio::select! {
                    message = receiver.recv() => return ClientEvent::Agent(message),
                    note = notice_rx.recv() => {
                        if let Some(note) = note {
                            return ClientEvent::Notice(note);
                        }
                        *notices = None;
                    }
                }
            } else {
                return ClientEvent::Agent(receiver.recv().await);
            }
        }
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
