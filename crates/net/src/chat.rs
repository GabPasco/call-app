//! Chat transport: a second ALPN on the same endpoint. A [`ChatLink`] carries
//! [`ChatFrame`]s and serves/fetches attachments; it has nothing to do with [`crate::Call`].
//!
//! CONTRACT: used by `call-app`'s chat service. Keep signatures; adding items is fine.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;

use anyhow::{Result, bail};
use call_proto::chat::{BlobHash, ChatFrame};

use crate::Node;

/// What arrives on a [`ChatLink`].
pub enum ChatEvent {
    Frame(ChatFrame),
    /// The peer wants an attachment. Dropping the request refuses it.
    BlobRequest(BlobRequest),
}

/// One established chat connection. Cheap to clone; closes when the last clone drops.
#[derive(Clone)]
pub struct ChatLink {
    _todo: Arc<()>,
}

impl ChatLink {
    /// The peer's (cryptographically verified) endpoint id.
    pub fn remote_id(&self) -> String {
        String::new()
    }

    /// Queue a frame. Never blocks. Errors if closed or the frame is too large.
    pub fn send(&self, _frame: &ChatFrame) -> Result<()> {
        bail!("not implemented")
    }

    /// Next event; `None` once the connection is closed and drained. Undecodable
    /// frames are skipped, not fatal. Call from one task only.
    pub async fn next_event(&self) -> Option<ChatEvent> {
        None
    }

    /// Download a blob into `part`, resuming from the bytes already there. Writes at
    /// most `size` bytes, adds the total on disk to `progress` as it goes (absolute
    /// value), and returns once `part` holds exactly `size` bytes with SHA-256 `hash`.
    /// On a hash mismatch `part` is deleted. Dropping the future cancels; the partial
    /// file stays for resuming.
    pub async fn fetch_blob(
        &self,
        _hash: BlobHash,
        _size: u64,
        _part: &Path,
        _progress: &AtomicU64,
    ) -> Result<()> {
        bail!("not implemented")
    }

    pub fn is_closed(&self) -> bool {
        true
    }

    pub fn close(&self, _reason: &str) {}
}

/// An incoming request for an attachment.
pub struct BlobRequest {
    pub hash: BlobHash,
    pub offset: u64,
}

impl BlobRequest {
    /// Stream the file from `offset` to its end, under the node's chat rate limit.
    pub async fn serve(self, _file: &Path) -> Result<()> {
        bail!("not implemented")
    }

    /// Tell the peer we don't have it (or they may not have it).
    pub fn refuse(self) {}
}

impl Node {
    /// Next incoming chat connection; `None` once the node is shut down.
    /// Independent of [`Node::accept`], which only ever returns calls. Both must be polled.
    pub async fn accept_chat(&self) -> Result<Option<ChatLink>> {
        Ok(None)
    }

    /// Open a chat connection to a ticket or bare id (like [`Node::dial`]).
    pub async fn dial_chat(&self, _target: &str) -> Result<ChatLink> {
        bail!("not implemented")
    }

    /// Limit attachment traffic over all chat links together, per direction, so it
    /// leaves room for a call. `None`: only the per-connection cap. `Some(0)`: pause.
    /// Takes effect on running transfers. Frames (text) are never limited.
    pub fn set_chat_transfer_limit(&self, _kbps: Option<u32>) {}
}
