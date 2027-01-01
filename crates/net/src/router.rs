//! Accepts the endpoint's incoming connections and hands them out by ALPN: calls to
//! [`Node::accept`], chat links to [`Node::accept_chat`].
//!
//! One task runs the handshakes, started by the first accept of either kind. They run
//! side by side, so a peer that stalls can't hold up others joining a group call at the
//! same moment. The kind is known from a connection's first packet, and calls and chat
//! links have separate limits and queues from there on: whatever happens to one (peers
//! that stall, an app that doesn't take them) leaves the other alone.

use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Context, Result, anyhow, bail};
use call_proto::chat::CHAT_ALPN;
use iroh::Endpoint;
use iroh::endpoint::{Connection, Incoming, RecvStream, SendStream, ServerConfig, VarInt};
use tokio::sync::{Semaphore, mpsc};
use tokio::task::{AbortHandle, JoinError, JoinSet};
use tracing::{debug, info, warn};

use crate::chat::{self, ChatLink, Transfers};
use crate::{CONTROL_PREAMBLE, Call, MAX_PENDING_HANDSHAKES, Node, PREAMBLE_TIMEOUT, tasks};

/// Finished connections of one kind waiting for the app to take them; more are closed.
const QUEUE_CAP: usize = 32;
/// Connections of one kind in their handshake ([`MAX_PENDING_HANDSHAKES`]) or waiting for
/// that; more are refused. If all of them stall, the last in line starts after about a
/// minute, when its dialer has given up ([`crate::DIAL_TIMEOUT`]).
const MAX_INCOMING: usize = 4 * MAX_PENDING_HANDSHAKES;

pub(crate) struct Router {
    calls: tokio::sync::Mutex<mpsc::Receiver<Call>>,
    chats: tokio::sync::Mutex<mpsc::Receiver<ChatLink>>,
    /// Taken by the task when it starts.
    queues: Mutex<Option<Queues>>,
    task: OnceLock<AbortHandle>,
}

struct Queues {
    calls: mpsc::Sender<Call>,
    chats: mpsc::Sender<ChatLink>,
}

impl Default for Router {
    fn default() -> Self {
        let (calls_tx, calls) = mpsc::channel(QUEUE_CAP);
        let (chats_tx, chats) = mpsc::channel(QUEUE_CAP);
        Self {
            calls: calls.into(),
            chats: chats.into(),
            queues: Mutex::new(Some(Queues { calls: calls_tx, chats: chats_tx })),
            task: OnceLock::new(),
        }
    }
}

impl Drop for Router {
    fn drop(&mut self) {
        // The task holds the endpoint, which must go away with the last `Node`.
        if let Some(task) = self.task.get() {
            task.abort();
        }
    }
}

impl Router {
    /// `None` once the node is shut down.
    pub(crate) async fn next_call(&self, node: &Node) -> Option<Call> {
        self.start(node);
        // One that already closed is handed out too: its events say who it was.
        let call = self.calls.lock().await.recv().await;
        call.filter(|_| !node.endpoint.is_closed())
    }

    /// `None` once the node is shut down.
    pub(crate) async fn next_chat(&self, node: &Node) -> Option<ChatLink> {
        self.start(node);
        let mut chats = self.chats.lock().await;
        loop {
            // Links may have closed while they waited here.
            match chats.recv().await {
                Some(link) if link.is_closed() && !node.endpoint.is_closed() => {}
                link => return link.filter(|_| !node.endpoint.is_closed()),
            }
        }
    }

    fn start(&self, node: &Node) {
        let Some(queues) = self.queues.lock().expect("poisoned").take() else { return };
        // Chat connections get their own QUIC settings (small receive windows).
        let chat_config = node
            .endpoint
            .create_server_config_builder(vec![CHAT_ALPN.to_vec()])
            .set_transport_config(node.chat_transport.clone())
            .build();
        let task = tokio::spawn(run(
            node.endpoint.clone(),
            Arc::new(chat_config),
            node.chat_transfers.clone(),
            queues,
        ));
        let _ = self.task.set(task.abort_handle());
    }
}

/// A finished connection.
enum Link {
    Call(Call),
    Chat(ChatLink),
}

/// The handshakes of one kind.
struct Handshakes {
    tasks: JoinSet<Result<Link>>,
    running: Arc<Semaphore>,
}

impl Handshakes {
    fn new() -> Self {
        Self { tasks: JoinSet::new(), running: Arc::new(Semaphore::new(MAX_PENDING_HANDSHAKES)) }
    }

    /// `config`: QUIC settings other than the endpoint's own.
    fn start(&mut self, incoming: Incoming, config: Option<Arc<ServerConfig>>, transfers: Arc<Transfers>) {
        if self.tasks.len() >= MAX_INCOMING {
            debug!("too many incoming connections, refusing one");
            incoming.refuse();
            return;
        }
        let running = self.running.clone();
        self.tasks.spawn(async move {
            let _permit = running.acquire().await?;
            handshake(incoming, config, transfers).await
        });
    }
}

/// Ends, dropping the queues and every handshake in progress, when the endpoint closes.
async fn run(endpoint: Endpoint, chat_config: Arc<ServerConfig>, transfers: Arc<Transfers>, queues: Queues) {
    let mut calls = Handshakes::new();
    let mut chats = Handshakes::new();
    loop {
        tokio::select! {
            incoming = endpoint.accept() => {
                let Some(incoming) = incoming else { return };
                if offers_chat(&incoming) {
                    chats.start(incoming, Some(chat_config.clone()), transfers.clone());
                } else {
                    calls.start(incoming, None, transfers.clone());
                }
            }
            Some(done) = calls.tasks.join_next() => queues.deliver(done),
            Some(done) = chats.tasks.join_next() => queues.deliver(done),
        }
    }
}

impl Queues {
    fn deliver(&self, done: Result<Result<Link>, JoinError>) {
        match done {
            Ok(Ok(Link::Call(call))) => {
                if let Err(e) = self.calls.try_send(call) {
                    warn!("incoming calls are not being taken, closing one");
                    e.into_inner().close("busy");
                }
            }
            Ok(Ok(Link::Chat(link))) => {
                if let Err(e) = self.chats.try_send(link) {
                    debug!("incoming chat links are not being taken, closing one");
                    e.into_inner().close("busy");
                }
            }
            Ok(Err(e)) => warn!("rejected incoming connection: {e:#}"),
            Err(e) => warn!("incoming handshake failed: {e}"),
        }
    }
}

/// Whether the first packet of a connection asks for chat.
fn offers_chat(incoming: &Incoming) -> bool {
    incoming
        .decrypt()
        .and_then(|initial| initial.alpns())
        .is_some_and(|mut alpns| alpns.any(|a| a.is_ok_and(|a| a == CHAT_ALPN)))
}

/// Finish the QUIC handshake and our own. The negotiated ALPN decides: in the unlikely
/// case that it couldn't be read ahead, a chat connection counts as a call until here
/// and runs with a call's (larger) receive windows.
async fn handshake(
    incoming: Incoming,
    config: Option<Arc<ServerConfig>>,
    transfers: Arc<Transfers>,
) -> Result<Link> {
    let accepted = match config {
        Some(config) => incoming.accept_with(config),
        None => incoming.accept(),
    };
    let conn = tokio::time::timeout(PREAMBLE_TIMEOUT, accepted.context("accepting connection")?)
        .await
        .map_err(|_| anyhow!("handshake timed out"))?
        .context("handshake failed")?;
    if conn.alpn() == CHAT_ALPN {
        accept_chat(conn, transfers).await.map(Link::Chat)
    } else {
        accept_call(conn).await.map(Link::Call)
    }
}

async fn accept_call(conn: Connection) -> Result<Call> {
    let (send, recv) = accept_stream(&conn, CONTROL_PREAMBLE).await?;
    info!(remote = %conn.remote_id().fmt_short(), "call connected (incoming)");
    Ok(Call::start(conn, send, recv))
}

async fn accept_chat(conn: Connection, transfers: Arc<Transfers>) -> Result<ChatLink> {
    chat::limit_streams(&conn);
    let (send, recv) = accept_stream(&conn, chat::CHAT_PREAMBLE).await?;
    info!(remote = %conn.remote_id().fmt_short(), "chat connected (incoming)");
    Ok(ChatLink::start(conn, send, recv, transfers))
}

/// Wait for the dialer's first stream, which must start with `expected`. Closes the
/// connection on failure.
async fn accept_stream(conn: &Connection, expected: &[u8; 4]) -> Result<(SendStream, RecvStream)> {
    let fut = async {
        let (send, mut recv) = conn.accept_bi().await.context("accepting control stream")?;
        let mut preamble = [0u8; 4];
        recv.read_exact(&mut preamble).await.context("reading control preamble")?;
        if &preamble != expected {
            bail!("bad control preamble {preamble:?}");
        }
        anyhow::Ok((send, recv))
    };
    let res = tokio::time::timeout(PREAMBLE_TIMEOUT, fut)
        .await
        .unwrap_or_else(|_| Err(anyhow!("peer did not open the control stream within {PREAMBLE_TIMEOUT:?}")));
    if res.is_err() {
        conn.close(VarInt::from_u32(tasks::CLOSE_PROTOCOL_ERROR), b"protocol error");
    }
    res
}
