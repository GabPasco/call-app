//! What the chat service needs from the network. The real thing is `call_net::chat`,
//! called directly; tests plug in an in-memory one.

use std::future::Future;
use std::path::Path;
use std::sync::atomic::AtomicU64;

use anyhow::Result;
use call_net::Node;
use call_net::chat::{BlobRequest, ChatEvent, ChatLink};
use call_proto::chat::{BlobHash, ChatFrame};

/// See [`ChatEvent`].
pub enum Event<R> {
    Frame(ChatFrame),
    BlobRequest(R),
}

/// See [`Node`].
pub trait Transport: Clone + Send + Sync + 'static {
    type Link: Link;
    fn id(&self) -> String;
    /// Loopback addresses are fine in tickets (an offline test node).
    fn allow_local(&self) -> bool;
    fn accept(&self) -> impl Future<Output = Result<Option<Self::Link>>> + Send;
    fn dial(&self, target: &str) -> impl Future<Output = Result<Self::Link>> + Send;
    fn set_transfer_limit(&self, kbps: Option<u32>);
}

/// See [`ChatLink`].
pub trait Link: Clone + Send + Sync + 'static {
    type Request: Request;
    fn remote_id(&self) -> String;
    /// Fails with [`call_net::chat::ChatQueueFull`] while too much is waiting to go out.
    fn send(&self, frame: &ChatFrame) -> Result<()>;
    fn flushed(&self) -> impl Future<Output = ()> + Send;
    fn next_event(&self) -> impl Future<Output = Option<Event<Self::Request>>> + Send;
    fn fetch_blob(
        &self,
        hash: BlobHash,
        size: u64,
        part: &Path,
        progress: &AtomicU64,
    ) -> impl Future<Output = Result<()>> + Send;
    fn is_closed(&self) -> bool;
    fn close(&self, reason: &str);
}

/// See [`BlobRequest`].
pub trait Request: Send + 'static {
    fn hash(&self) -> BlobHash;
    fn serve(self, file: &Path) -> impl Future<Output = Result<()>> + Send;
    fn refuse(self);
}

impl Transport for Node {
    type Link = ChatLink;

    fn id(&self) -> String {
        Node::id(self)
    }

    fn allow_local(&self) -> bool {
        !self.uses_relays()
    }

    async fn accept(&self) -> Result<Option<ChatLink>> {
        self.accept_chat().await
    }

    async fn dial(&self, target: &str) -> Result<ChatLink> {
        self.dial_chat(target).await
    }

    fn set_transfer_limit(&self, kbps: Option<u32>) {
        self.set_chat_transfer_limit(kbps);
    }
}

impl Link for ChatLink {
    type Request = BlobRequest;

    fn remote_id(&self) -> String {
        ChatLink::remote_id(self)
    }

    fn send(&self, frame: &ChatFrame) -> Result<()> {
        ChatLink::send(self, frame)
    }

    async fn flushed(&self) {
        ChatLink::flushed(self).await;
    }

    async fn next_event(&self) -> Option<Event<BlobRequest>> {
        Some(match ChatLink::next_event(self).await? {
            ChatEvent::Frame(f) => Event::Frame(f),
            ChatEvent::BlobRequest(r) => Event::BlobRequest(r),
        })
    }

    async fn fetch_blob(
        &self,
        hash: BlobHash,
        size: u64,
        part: &Path,
        progress: &AtomicU64,
    ) -> Result<()> {
        ChatLink::fetch_blob(self, hash, size, part, progress).await
    }

    fn is_closed(&self) -> bool {
        ChatLink::is_closed(self)
    }

    fn close(&self, reason: &str) {
        ChatLink::close(self, reason);
    }
}

impl Request for BlobRequest {
    fn hash(&self) -> BlobHash {
        self.hash
    }

    async fn serve(self, file: &Path) -> Result<()> {
        BlobRequest::serve(self, file).await
    }

    fn refuse(self) {
        BlobRequest::refuse(self);
    }
}
