//! Local dialog requests from a Bash child.

use std::{
    collections::HashSet,
    io::{self, BufRead, Read, Write},
    os::unix::net::UnixStream as BlockingStream,
    path::PathBuf,
    time::Duration,
};

use ante_protocol_shape::Id;
use anyhow::{Context, Result, ensure};
use crossterm::event::{KeyCode, KeyEvent};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    sync::{mpsc, oneshot, watch},
    task::JoinHandle,
    time::timeout,
};

pub(crate) const ENV: &str = "KMET_DIALOG_SOCKET";
pub(crate) const CALL_ENV: &str = "KMET_DIALOG_CALL";
const LIMIT: usize = 16 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Deserialize, Serialize, Debug)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Choice {
        question: String,
        options: Vec<OptionItem>,
    },
    Flashcard {
        front: String,
        back: String,
    },
}

#[derive(Deserialize, Serialize, Debug)]
#[serde(deny_unknown_fields)]
struct OptionItem {
    id: String,
    label: String,
}

#[derive(Clone, Copy, Deserialize, Serialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Rating {
    Again,
    Good,
}

#[derive(Deserialize, Serialize, Debug, PartialEq, Eq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(crate) enum Reply {
    Selected { id: String },
    Rated { rating: Rating },
    Cancelled,
    Error { message: String },
}

fn valid_text(text: &str, max: usize) -> bool {
    !text.trim().is_empty()
        && text.len() <= max
        && !text.chars().any(|c| c.is_control() && c != '\n')
}

fn parse(bytes: &[u8]) -> Result<Request> {
    ensure!(bytes.len() <= LIMIT, "dialog request exceeds {LIMIT} bytes");
    let request = serde_json::from_slice(bytes).context("invalid dialog JSON")?;
    match &request {
        Request::Choice { question, options } => {
            ensure!(valid_text(question, 4000), "invalid question text");
            ensure!(
                (2..=8).contains(&options.len()),
                "a choice needs 2 to 8 options"
            );
            let mut ids = HashSet::new();
            for item in options {
                ensure!(
                    !item.id.is_empty()
                        && item.id.len() <= 64
                        && item
                            .id
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
                    "invalid option ID"
                );
                ensure!(ids.insert(&item.id), "duplicate option ID");
                ensure!(
                    valid_text(&item.label, 512) && !item.label.contains('\n'),
                    "invalid option label"
                );
            }
        }
        Request::Flashcard { front, back } => ensure!(
            valid_text(front, 4000) && valid_text(back, 4000),
            "invalid flashcard text"
        ),
    }
    Ok(request)
}

pub(crate) fn run_cli() -> Result<()> {
    let endpoint = std::env::var_os(ENV)
        .filter(|path| !path.is_empty())
        .context("no live Kmet dialog is available")?;
    let token = std::env::var(CALL_ENV).context("no active Kmet Bash call")?;
    let token: Id = token.parse().context("invalid Kmet Bash call ID")?;
    let mut bytes = Vec::new();
    io::stdin()
        .lock()
        .take((LIMIT + 1) as u64)
        .read_to_end(&mut bytes)?;
    let request = parse(&bytes)?;
    let mut bytes = serde_json::to_vec(&request)?;
    ensure!(
        bytes.len() <= LIMIT,
        "encoded dialog request exceeds {LIMIT} bytes"
    );
    bytes.push(b'\n');
    let mut stream = BlockingStream::connect(endpoint).context("connect to Kmet dialog")?;
    writeln!(stream, "{token}")?;
    stream.write_all(&bytes)?;
    let mut bytes = Vec::new();
    io::BufReader::new(&mut stream)
        .take((LIMIT + 2) as u64)
        .read_until(b'\n', &mut bytes)?;
    ensure!(
        bytes.last() == Some(&b'\n'),
        "Kmet dialog closed without a reply"
    );

    let reply: Reply = serde_json::from_slice(&bytes).context("invalid reply from Kmet dialog")?;
    if let Reply::Error { message } = reply {
        anyhow::bail!("{message}");
    }
    let mut stdout = io::stdout().lock();
    serde_json::to_writer(&mut stdout, &reply)?;
    writeln!(stdout)?;
    Ok(())
}

pub(crate) struct Socket {
    task: JoinHandle<()>,
    dir: tempfile::TempDir,
    active: watch::Sender<Option<Id>>,
}

impl Socket {
    pub(crate) fn start(tx: mpsc::Sender<Dialog>) -> Result<Self> {
        let dir = tempfile::Builder::new()
            .prefix("kmet-dialog-")
            .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .tempdir_in("/tmp")?;
        let listener = UnixListener::bind(dir.path().join("dialog.sock"))?;
        let (active, calls) = watch::channel(None);
        let task = tokio::spawn(serve(listener, tx, calls));
        Ok(Self { task, dir, active })
    }

    pub(crate) fn begin_call(&self) -> Call<'_> {
        let id = Id::op();
        self.active.send_replace(Some(id));
        Call { socket: self, id }
    }

    pub(crate) fn path(&self) -> PathBuf {
        self.dir.path().join("dialog.sock")
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub(crate) struct Call<'a> {
    socket: &'a Socket,
    pub(crate) id: Id,
}

impl Drop for Call<'_> {
    fn drop(&mut self) {
        self.socket.active.send_replace(None);
    }
}

async fn serve(
    listener: UnixListener,
    tx: mpsc::Sender<Dialog>,
    calls: watch::Receiver<Option<Id>>,
) {
    while let Ok((stream, _)) = listener.accept().await {
        let mut connection = std::pin::pin!(handle_connection(stream, &tx, calls.clone()));
        loop {
            tokio::select! {
                biased;
                () = &mut connection => break,
                incoming = listener.accept() => {
                    let Ok((stream, _)) = incoming else { return };
                    let _ = stream.try_write(b"{\"status\":\"error\",\"message\":\"a dialog request is already active\"}\n");
                }
            }
        }
    }
}

async fn read_request(stream: &mut BufReader<UnixStream>) -> Result<(Id, Request)> {
    let mut token = String::new();
    (&mut *stream).take(64).read_line(&mut token).await?;
    let id = token
        .strip_suffix('\n')
        .context("missing dialog call ID")?
        .parse()
        .context("invalid dialog call ID")?;
    let mut bytes = Vec::new();
    stream
        .take((LIMIT + 2) as u64)
        .read_until(b'\n', &mut bytes)
        .await?;
    ensure!(
        bytes.pop() == Some(b'\n'),
        "dialog request is too large or incomplete"
    );
    Ok((id, parse(&bytes)?))
}

async fn handle_connection(
    stream: UnixStream,
    tx: &mpsc::Sender<Dialog>,
    mut calls: watch::Receiver<Option<Id>>,
) {
    let mut stream = BufReader::new(stream);
    let response = match timeout(IO_TIMEOUT, read_request(&mut stream)).await {
        Ok(Ok((id, request))) if *calls.borrow_and_update() == Some(id) => {
            let (reply, receiver) = oneshot::channel();
            if tx
                .try_send(Dialog {
                    request,
                    reply,
                    selected: 0,
                    revealed: false,
                    scroll: 0,
                })
                .is_err()
            {
                Reply::Error {
                    message: "Kmet UI is unavailable or busy".into(),
                }
            } else {
                let mut byte = [0];
                tokio::select! {
                    biased;
                    _ = calls.changed() => return,
                    _ = stream.read(&mut byte) => return,
                    result = receiver => result.unwrap_or(Reply::Cancelled),
                }
            }
        }
        Ok(Ok(_)) => Reply::Error {
            message: "Kmet Bash call is no longer active".into(),
        },
        Ok(Err(error)) => Reply::Error {
            message: error.to_string(),
        },
        Err(_) => Reply::Error {
            message: "timed out reading dialog request".into(),
        },
    };
    let mut stream = stream.into_inner();
    if let Ok(mut bytes) = serde_json::to_vec(&response) {
        bytes.push(b'\n');
        let _ = timeout(IO_TIMEOUT, stream.write_all(&bytes)).await;
    }
}

pub(crate) struct Dialog {
    request: Request,
    reply: oneshot::Sender<Reply>,
    selected: usize,
    revealed: bool,
    scroll: u16,
}

impl Dialog {
    pub(crate) fn is_closed(&self) -> bool {
        self.reply.is_closed()
    }

    pub(crate) fn reject(self) {
        let _ = self.reply.send(Reply::Error {
            message: "the TUI already has a modal open".into(),
        });
    }

    pub(crate) fn finish(self, reply: Reply) {
        let _ = self.reply.send(reply);
    }

    pub(crate) fn key(&mut self, key: KeyEvent) -> Option<Reply> {
        if key.code == KeyCode::Esc {
            return Some(Reply::Cancelled);
        }
        if !key.modifiers.is_empty() {
            return None;
        }
        match key.code {
            KeyCode::PageDown => self.scroll = self.scroll.saturating_add(3),
            KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(3),
            KeyCode::Up | KeyCode::Down => {
                let count = match &self.request {
                    Request::Choice { options, .. } => options.len(),
                    Request::Flashcard { .. } if self.revealed => 2,
                    Request::Flashcard { .. } => return None,
                };
                self.selected = if key.code == KeyCode::Down {
                    (self.selected + 1) % count
                } else {
                    (self.selected + count - 1) % count
                };
            }
            KeyCode::Enter => match &self.request {
                Request::Choice { options, .. } => {
                    return Some(Reply::Selected {
                        id: options[self.selected].id.clone(),
                    });
                }
                Request::Flashcard { .. } if self.revealed => {
                    return Some(Reply::Rated {
                        rating: [Rating::Again, Rating::Good][self.selected],
                    });
                }
                Request::Flashcard { .. } => {
                    self.revealed = true;
                    self.scroll = 0;
                }
            },
            _ => {}
        }
        None
    }

    pub(crate) fn content(&self) -> (&str, &str, Vec<&str>) {
        match &self.request {
            Request::Choice { question, options } => (
                "Choice question",
                question,
                options.iter().map(|option| option.label.as_str()).collect(),
            ),
            Request::Flashcard { front, back } => {
                if self.revealed {
                    ("Flashcard answer", back, vec!["Again", "Good"])
                } else {
                    ("Flashcard", front, Vec::new())
                }
            }
        }
    }

    pub(crate) fn selected(&self) -> usize {
        self.selected
    }
    pub(crate) fn scroll(&mut self, max: u16) -> u16 {
        self.scroll = self.scroll.min(max);
        self.scroll
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHOICE: &[u8] = br#"{"type":"choice","question":"Pick one","options":[{"id":"a","label":"First"},{"id":"b","label":"Second"}]}"#;
    const CARD: &[u8] = br#"{"type":"flashcard","front":"Capital of France?","back":"Paris"}"#;

    async fn send(path: &std::path::Path, id: Id, request: &[u8]) -> Result<UnixStream> {
        let mut stream = UnixStream::connect(path).await?;
        stream.write_all(format!("{id}\n").as_bytes()).await?;
        stream.write_all(request).await?;
        stream.write_all(b"\n").await?;
        Ok(stream)
    }

    async fn reply(stream: UnixStream) -> Result<Reply> {
        let mut bytes = Vec::new();
        timeout(
            IO_TIMEOUT,
            BufReader::new(stream).read_until(b'\n', &mut bytes),
        )
        .await??;
        Ok(serde_json::from_slice(&bytes)?)
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::from(code)
    }

    #[test]
    fn rejects_invalid_dialog_requests() {
        assert!(parse(CHOICE).is_ok());
        assert!(parse(CARD).is_ok());
        assert!(parse(&vec![b' '; LIMIT + 1]).is_err());
        assert!(parse(br#"{"type":"flashcard","front":"\u001b","back":"a"}"#).is_err());
        assert!(parse(br#"{"type":"flashcard","front":"a","back":"b","command":"x"}"#).is_err());
        assert!(parse(br#"{"type":"choice","question":"q","options":[{"id":"a","label":"1"},{"id":"a","label":"2"}]}"#).is_err());
    }

    #[tokio::test]
    async fn dialog_socket_round_trip_and_cleanup() -> Result<()> {
        let (tx, mut rx) = mpsc::channel(1);
        let socket = Socket::start(tx)?;
        let path = socket.path();
        let call = socket.begin_call();
        let first = send(&path, call.id, CHOICE).await?;
        let mut dialog = timeout(IO_TIMEOUT, rx.recv())
            .await?
            .context("choice missing")?;
        let second = UnixStream::connect(&path).await?;
        assert!(matches!(reply(second).await?, Reply::Error { .. }));
        assert_eq!(dialog.key(key(KeyCode::Down)), None);
        let selection = dialog
            .key(key(KeyCode::Enter))
            .context("selection missing")?;
        dialog.finish(selection);
        assert_eq!(reply(first).await?, Reply::Selected { id: "b".into() });

        let card = send(&path, call.id, CARD).await?;
        let mut dialog = timeout(IO_TIMEOUT, rx.recv())
            .await?
            .context("card missing")?;
        assert_ne!(dialog.content().1, "Paris");
        assert_eq!(dialog.key(key(KeyCode::Enter)), None);
        assert_eq!(dialog.content().1, "Paris");
        dialog.key(key(KeyCode::Down));
        let rating = dialog.key(key(KeyCode::Enter)).context("rating missing")?;
        dialog.finish(rating);
        assert_eq!(
            reply(card).await?,
            Reply::Rated {
                rating: Rating::Good
            }
        );

        let card = send(&path, call.id, CARD).await?;
        let mut dialog = timeout(IO_TIMEOUT, rx.recv())
            .await?
            .context("card missing")?;
        let cancel = dialog
            .key(key(KeyCode::Esc))
            .context("cancellation missing")?;
        dialog.finish(cancel);
        assert_eq!(reply(card).await?, Reply::Cancelled);

        let card = send(&path, call.id, CARD).await?;
        let dialog = timeout(IO_TIMEOUT, rx.recv())
            .await?
            .context("card missing")?;
        drop(card);
        timeout(IO_TIMEOUT, async {
            while !dialog.is_closed() {
                tokio::task::yield_now().await;
            }
        })
        .await?;

        let card = send(&path, call.id, CARD).await?;
        let dialog = timeout(IO_TIMEOUT, rx.recv())
            .await?
            .context("card missing")?;
        let old_id = call.id;
        drop(call);
        assert!(path.exists());
        timeout(IO_TIMEOUT, async {
            while !dialog.is_closed() {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        drop(card);

        let call = socket.begin_call();
        assert_eq!(socket.path(), path);
        assert!(matches!(
            reply(send(&path, old_id, CARD).await?).await?,
            Reply::Error { .. }
        ));
        assert!(rx.try_recv().is_err());
        let card = send(&path, call.id, CARD).await?;
        let dialog = timeout(IO_TIMEOUT, rx.recv())
            .await?
            .context("card missing")?;
        dialog.finish(Reply::Cancelled);
        assert_eq!(reply(card).await?, Reply::Cancelled);
        drop(call);
        drop(socket);
        assert!(!path.exists());
        Ok(())
    }
}
