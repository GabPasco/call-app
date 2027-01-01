//! Accepts the endpoint's incoming connections and hands them out by ALPN: calls to
//! [`Node::accept`], chat links to [`Node::accept_chat`].
//!
//! One task runs the handshakes, started by the first accept of either kind. They run
//! side by side, so a peer that stalls can't hold up others joining a group call at the
//! same moment. Calls and chat links have separate limits and queues: whatever happens
//! to one (peers that stall, an app that doesn't take them) leaves the other alone.

use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Context, Result, anyhow, bail};
use call_proto::chat::CHAT_ALPN;
use iroh::Endpoint;
use iroh::endpoint::{Connection, Incoming, RecvStream, SendStream, ServerConfig, VarInt};
use tokio::sync::mpsc;
use tokio::task::{AbortHandle, JoinError, JoinSet};
use tracing::{debug, info, warn};

use crate::chat::{self, ChatLink, Transfers};
use crate::{CONTROL_PREAMBLE, Call, MAX_PENDING_HANDSHAKES, Node, PREAMBLE_TIMEOUT, tasks};

/// Finished connections of one kind waiting for the app to take them; more are closed.
const QUEUE_CAP: usize = 32;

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

/// Ends, dropping the queues and every handshake in progress, when the endpoint closes.
async fn run(endpoint: Endpoint, chat_config: Arc<ServerConfig>, transfers: Arc<Transfers>, queues: Queues) {
    // Connections whose kind isn't settled yet, then the handshakes of each kind.
    let mut connecting: JoinSet<Result<Connection>> = JoinSet::new();
    let mut calls: JoinSet<Result<Call>> = JoinSet::new();
    let mut chats: JoinSet<Result<ChatLink>> = JoinSet::new();
    loop {
        tokio::select! {
            incoming = endpoint.accept(), if connecting.len() + calls.len() < MAX_PENDING_HANDSHAKES => {
                let Some(incoming) = incoming else { return };
                connecting.spawn(connect(incoming, chat_config.clone()));
            }
            Some(done) = connecting.join_next() => match finished(done) {
                Some(conn) if conn.alpn() == CHAT_ALPN => {
                    if chats.len() < MAX_PENDING_HANDSHAKES {
                        chats.spawn(accept_chat(conn, transfers.clone()));
                    } else {
                        debug!("too many chat handshakes, closing one");
                        conn.close(VarInt::from_u32(tasks::CLOSE_NORMAL), b"busy");
                    }
                }
                Some(conn) => {
                    calls.spawn(accept_call(conn));
                }
                None => {}
            },
            Some(done) = calls.join_next() => {
                if let Some(call) = finished(done)
                    && let Err(e) = queues.calls.try_send(call)
                {
                    warn!("incoming calls are not being taken, closing one");
                    e.into_inner().close("busy");
                }
            }
            Some(done) = chats.join_next() => {
                if let Some(link) = finished(done)
                    && let Err(e) = queues.chats.try_send(link)
                {
                    debug!("incoming chat links are not being taken, closing one");
                    e.into_inner().close("busy");
                }
            }
        }
    }
}

fn finished<T>(done: Result<Result<T>, JoinError>) -> Option<T> {
    match done {
        Ok(Ok(conn)) => return Some(conn),
        Ok(Err(e)) => warn!("rejected incoming connection: {e:#}"),
        Err(e) => warn!("incoming handshake failed: {e}"),
    }
    None
}

/// Finish the QUIC handshake. The ALPN is read ahead from the first packet to choose the
/// QUIC settings; in the unlikely case that it can't be, a chat connection just runs with
/// a call's (larger) receive windows.
async fn connect(incoming: Incoming, chat_config: Arc<ServerConfig>) -> Result<Connection> {
    let is_chat = incoming
        .decrypt()
        .and_then(|initial| initial.alpns())
        .is_some_and(|mut alpns| alpns.any(|a| a.is_ok_and(|a| a == CHAT_ALPN)));
    let accepted = if is_chat { incoming.accept_with(chat_config) } else { incoming.accept() };
    let conn = tokio::time::timeout(PREAMBLE_TIMEOUT, accepted.context("accepting connection")?)
        .await
        .map_err(|_| anyhow!("handshake timed out"))?
        .context("handshake failed")?;
    if !is_chat && conn.alpn() == CHAT_ALPN {
        debug!("chat connection accepted with a call's settings");
    }
    Ok(conn)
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
