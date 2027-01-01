//! Chat links between offline nodes in one process, connected over loopback.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use call_net::chat::{
    BlobRequest, ChatEvent, ChatLink, ChatQueueFull, ChatUnsupported, FetchError, MAX_FETCHES, MAX_QUEUED_BYTES,
};
use call_net::{Call, Control, NetEvent, Node};
use call_proto::chat::*;
use sha2::{Digest, Sha256};

const WAIT: Duration = Duration::from_secs(10);

async fn soon<T>(fut: impl Future<Output = T>) -> T {
    tokio::time::timeout(WAIT, fut).await.expect("timed out")
}

/// A connected pair: (host, guest, the host's link, the guest's link).
async fn pair() -> (Node, Node, ChatLink, ChatLink) {
    let host = Node::bind_local(None).await.unwrap();
    let guest = Node::bind_local(None).await.unwrap();
    let (at_host, at_guest) = link(&host, &guest).await;
    (host, guest, at_host, at_guest)
}

async fn link(host: &Node, guest: &Node) -> (ChatLink, ChatLink) {
    let ticket = host.ticket().await.unwrap();
    let (accepted, dialed) = soon(async { tokio::join!(host.accept_chat(), guest.dial_chat(&ticket)) }).await;
    (accepted.unwrap().unwrap(), dialed.unwrap())
}

async fn call(host: &Node, guest: &Node) -> (Call, Call) {
    let ticket = host.ticket().await.unwrap();
    let (accepted, dialed) = soon(async { tokio::join!(host.accept(), guest.dial(&ticket)) }).await;
    (accepted.unwrap().unwrap(), dialed.unwrap())
}

fn text(n: usize, len: usize) -> ChatFrame {
    ChatFrame::Message(WireMessage {
        id: [n as u8; 16],
        target: ChatTarget::Direct,
        sent_at_ms: n as i64,
        text: format!("{n} {}", "x".repeat(len)),
        attachments: vec![],
        reply_to: None,
    })
}

async fn next_frame(link: &ChatLink) -> ChatFrame {
    match soon(link.next_event()).await {
        Some(ChatEvent::Frame(frame)) => frame,
        Some(ChatEvent::BlobRequest(_)) => panic!("expected a frame, got a request"),
        None => panic!("link closed"),
    }
}

async fn next_request(link: &ChatLink) -> BlobRequest {
    match soon(link.next_event()).await {
        Some(ChatEvent::BlobRequest(request)) => request,
        Some(ChatEvent::Frame(frame)) => panic!("expected a request, got {frame:?}"),
        None => panic!("link closed"),
    }
}

/// A directory of its own, deleted at the end.
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("call-net-chat-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Dir(dir)
    }

    /// A file of `len` varied bytes, with its hash.
    fn blob(&self, name: &str, len: usize) -> (PathBuf, Vec<u8>, BlobHash) {
        let data: Vec<u8> = (0..len as u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8).collect();
        let path = self.0.join(name);
        std::fs::write(&path, &data).unwrap();
        let hash = Sha256::digest(&data).into();
        (path, data, hash)
    }

    fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Answers every request on `link` with `file`, noting the offsets asked for.
fn serve_all(link: &ChatLink, file: &Path) -> Arc<std::sync::Mutex<Vec<u64>>> {
    let offsets = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (link, file, seen) = (link.clone(), file.to_path_buf(), offsets.clone());
    tokio::spawn(async move {
        while let Some(event) = link.next_event().await {
            if let ChatEvent::BlobRequest(request) = event {
                seen.lock().unwrap().push(request.offset);
                let file = file.clone();
                tokio::spawn(async move { request.serve(&file).await });
            }
        }
    });
    offsets
}

#[tokio::test(flavor = "multi_thread")]
async fn frames_arrive_in_order_both_ways() {
    let (host, guest, at_host, at_guest) = pair().await;
    assert_eq!(at_host.remote_id(), guest.id());
    assert_eq!(at_guest.remote_id(), host.id());
    assert!(is_endpoint_id(&at_host.remote_id()), "proto and net disagree on ids");

    // Far more than the event queue and the receive windows hold, sent before anyone reads.
    const COUNT: usize = 200;
    for n in 0..COUNT {
        at_host.send(&text(n, 5_000)).unwrap();
        at_guest.send(&text(n, 10)).unwrap();
    }
    for n in 0..COUNT {
        assert_eq!(next_frame(&at_guest).await, text(n, 5_000));
        assert_eq!(next_frame(&at_host).await, text(n, 10));
    }
    soon(at_host.flushed()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn send_refuses_bad_frames_and_a_full_queue() {
    let (_host, _guest, at_host, at_guest) = pair().await;
    assert!(at_host.send(&text(0, MAX_CHAT_TEXT_LEN)).is_err());
    assert!(at_host.send(&ChatFrame::Extension { kind: 1, data: vec![0; MAX_CHAT_FRAME_LEN] }).is_err());

    // Nobody reads at the other end: memory use stops growing at the limit...
    let big = ChatFrame::Extension { kind: 1, data: vec![0; 200_000] };
    let mut sent = 0;
    let error = loop {
        match at_host.send(&big) {
            Ok(()) => sent += 1,
            Err(e) => break e,
        }
        assert!(sent < 2 * MAX_QUEUED_BYTES / 200_000, "the queue has no limit");
    };
    assert!(error.downcast_ref::<ChatQueueFull>().is_some(), "{error:#}");
    // ...and the link works on once the peer catches up.
    for _ in 0..sent {
        assert_eq!(next_frame(&at_guest).await, big);
    }
    soon(at_host.flushed()).await;
    at_host.send(&text(1, 1)).unwrap();
    assert_eq!(next_frame(&at_guest).await, text(1, 1));
}

/// What a newer or hostile peer writes on the frame stream.
#[tokio::test(flavor = "multi_thread")]
async fn unreadable_frames_are_skipped_and_oversized_ones_close() {
    let host = Node::bind_local(None).await.unwrap();
    let rogue = Node::bind_local(None).await.unwrap();
    let accepted = tokio::spawn({
        let host = host.clone();
        async move { host.accept_chat().await }
    });
    let conn = soon(rogue.endpoint().connect(host.endpoint().addr(), CHAT_ALPN)).await.unwrap();
    let (mut send, _recv) = conn.open_bi().await.unwrap();
    send.write_all(b"CHAT").await.unwrap();
    let link = soon(accepted).await.unwrap().unwrap().unwrap();

    // An unknown variant, an empty body and a frame out of bounds, then a good one.
    send.write_all(&[0, 0, 0, 3, 99, 1, 2, 0, 0, 0, 0]).await.unwrap();
    let invalid = ChatFrame::GroupReceived { id: [0; 16], revision: u64::MAX };
    // Same layout as `invalid`: the tag, the id, then the revision as a varint.
    let mut body = vec![4u8];
    body.extend([0; 16]);
    body.extend([0xff; 9]);
    body.push(1);
    assert!(invalid.encode().is_err() && ChatFrame::decode(&body).is_err());
    send.write_all(&(body.len() as u32).to_be_bytes()).await.unwrap();
    send.write_all(&body).await.unwrap();
    send.write_all(&text(1, 1).encode().unwrap()).await.unwrap();
    assert_eq!(next_frame(&link).await, text(1, 1));

    // A nonsense request stream is turned away without bothering the app.
    let (mut junk, mut answer) = conn.open_bi().await.unwrap();
    junk.write_all(&[9; 41]).await.unwrap();
    assert!(soon(answer.read_to_end(10)).await.is_err());

    send.write_all(&[0xff; 4]).await.unwrap();
    assert!(soon(link.next_event()).await.is_none());
    assert!(link.is_closed());
}

#[tokio::test(flavor = "multi_thread")]
async fn call_and_chat_share_two_nodes() {
    let (host, guest, at_host, at_guest) = pair().await;
    let (host_call, guest_call) = call(&host, &guest).await;
    // Once more in the other direction.
    let (second, _second_guest) = link(&guest, &host).await;
    assert_eq!(second.remote_id(), host.id());

    at_guest.send(&text(1, 1)).unwrap();
    guest_call.send_control(Control::Muted(true)).unwrap();
    assert_eq!(next_frame(&at_host).await, text(1, 1));
    assert_eq!(soon(host_call.next_event()).await, Some(NetEvent::Control(Control::Muted(true))));

    // Ending the call leaves the chat alone, and the other way around.
    guest_call.close("bye");
    while soon(host_call.next_event()).await.is_some() {}
    at_host.send(&text(2, 1)).unwrap();
    assert_eq!(next_frame(&at_guest).await, text(2, 1));
}

#[tokio::test(flavor = "multi_thread")]
async fn calls_arrive_while_nobody_takes_chats_and_vice_versa() {
    let host = Node::bind_local(None).await.unwrap();
    let guest = Node::bind_local(None).await.unwrap();
    let ticket = host.ticket().await.unwrap();

    // More chat links than the host keeps waiting, and some that stall in the handshake.
    let first = call(&host, &guest).await;
    let mut links = Vec::new();
    for _ in 0..40 {
        links.push(soon(guest.dial_chat(&ticket)).await.unwrap());
    }
    let mut stalled = Vec::new();
    for _ in 0..30 {
        let addr = host.endpoint().addr();
        stalled.push(soon(guest.endpoint().connect(addr, CHAT_ALPN)).await.unwrap());
    }
    let second = call(&host, &guest).await;
    assert!(!first.0.is_closed() && !second.0.is_closed());

    // Nobody takes this call, yet chat links keep coming (after the ones in the queue).
    let _untaken = soon(guest.dial(&ticket)).await.unwrap();
    drop(stalled);
    let mut taken = 0;
    while let Ok(Ok(Some(_link))) = tokio::time::timeout(Duration::from_millis(300), host.accept_chat()).await {
        taken += 1;
    }
    assert!((1..=40).contains(&taken), "{taken}");
    let (at_host, at_guest) = link(&host, &guest).await;
    at_guest.send(&text(3, 1)).unwrap();
    assert_eq!(next_frame(&at_host).await, text(3, 1));

    let waiting = tokio::spawn({
        let host = host.clone();
        async move { host.accept_chat().await }
    });
    host.shutdown().await;
    assert!(soon(waiting).await.unwrap().unwrap().is_none());
    assert!(soon(host.accept_chat()).await.unwrap().is_none());
    assert!(soon(host.accept()).await.unwrap().is_none());
}

/// Peers that stall at either step of one kind's handshake don't delay the other kind.
#[tokio::test(flavor = "multi_thread")]
async fn stalled_handshakes_only_delay_their_own_kind() {
    let quick = Duration::from_secs(3);
    let scenario = async |stalled_alpn: &'static [u8], in_quic: bool| {
        let host = Node::bind_local(None).await.unwrap();
        let (rogue, guest) = (Node::bind_local(None).await.unwrap(), Node::bind_local(None).await.unwrap());
        // Accept both kinds all along.
        let accepting = tokio::spawn({
            let host = host.clone();
            async move {
                let mut taken = (Vec::new(), Vec::new());
                loop {
                    tokio::select! {
                        call = host.accept() => taken.0.push(call.unwrap().unwrap()),
                        link = host.accept_chat() => taken.1.push(link.unwrap().unwrap()),
                    }
                }
            }
        });
        let host_addr = host.endpoint().addr();
        let host_socket = *host_addr.ip_addrs().next().unwrap();
        let mut kept = Vec::new();
        let mut dials = tokio::task::JoinSet::new();
        if in_quic {
            // A relay that passes on what the dialer sends and swallows every answer.
            let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let one_way = iroh::TransportAddr::Ip(socket.local_addr().unwrap());
            dials.spawn(async move {
                let mut buf = [0; 2048];
                loop {
                    if let Ok((n, from)) = socket.recv_from(&mut buf).await
                        && from != host_socket
                    {
                        let _ = socket.send_to(&buf[..n], host_socket).await;
                    }
                }
            });
            // More than the 32 slots, in case some first packets get lost.
            for _ in 0..48 {
                let addr = iroh::EndpointAddr::from_parts(host_addr.id, [one_way.clone()]);
                let rogue = rogue.clone();
                dials.spawn(async move {
                    let _ = rogue.endpoint().connect(addr, stalled_alpn).await;
                });
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        } else {
            for _ in 0..32 {
                kept.push(soon(rogue.endpoint().connect(host_addr.clone(), stalled_alpn)).await.unwrap());
            }
        }

        let ticket = host.ticket().await.unwrap();
        let chats = stalled_alpn == CHAT_ALPN;
        if chats {
            let call = tokio::time::timeout(quick, guest.dial(&ticket)).await;
            assert!(!call.expect("a call waited for stalled chats").unwrap().is_closed());
        } else {
            let link = tokio::time::timeout(quick, guest.dial_chat(&ticket)).await;
            assert!(!link.expect("a chat waited for stalled calls").unwrap().is_closed());
        }
        // The stalled ones really do fill their own kind's slots.
        let same_kind = async {
            if chats { guest.dial_chat(&ticket).await.map(drop) } else { guest.dial(&ticket).await.map(drop) }
        };
        let same_kind = tokio::time::timeout(Duration::from_secs(1), same_kind).await;
        assert!(same_kind.is_err(), "not stalled: chats {chats}, in QUIC {in_quic}: {same_kind:?}");
        accepting.abort();
        drop((kept, dials));
    };
    tokio::join!(
        scenario(call_proto::ALPN, false),
        scenario(call_proto::ALPN, true),
        scenario(CHAT_ALPN, false),
        scenario(CHAT_ALPN, true),
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_paused_download_ends_with_its_link() {
    for started in [false, true] {
        let (_host, guest, at_host, at_guest) = pair().await;
        let dir = Dir::new(if started { "dead-started" } else { "dead-waiting" });
        let (file, data, hash) = dir.blob("source", 2_000_000);
        serve_all(&at_host, &file);
        let size = data.len() as u64;
        guest.set_chat_transfer_limit(Some(if started { 800 } else { 0 }));
        // One more than can run at once: the last waits for its turn to start.
        let fetches: Vec<_> = (0..=MAX_FETCHES)
            .map(|i| {
                let (link, part) = (at_guest.clone(), dir.join(&format!("part{i}")));
                tokio::spawn(async move { link.fetch_blob(hash, size, &part, &AtomicU64::new(0)).await })
            })
            .collect();
        tokio::time::sleep(Duration::from_millis(500)).await;
        guest.set_chat_transfer_limit(Some(0));
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(fetches.iter().all(|f| !f.is_finished()));

        at_host.close("bye");
        for fetch in fetches {
            let ended = tokio::time::timeout(Duration::from_secs(3), fetch).await;
            assert!(ended.expect("still waiting on a dead link").unwrap().is_err());
        }
        // What arrived is good to resume from. The one that never got a turn left no file.
        let parts: Vec<_> = (0..=MAX_FETCHES).filter_map(|i| std::fs::read(dir.join(&format!("part{i}"))).ok()).collect();
        assert_eq!(parts.len(), MAX_FETCHES);
        assert!(parts.iter().all(|part| data.starts_with(part)));
        assert_eq!(parts.iter().any(|part| !part.is_empty()), started);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn dialing_a_version_without_chat_fails_cleanly() {
    let old = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
        .alpns(vec![call_proto::ALPN.to_vec()])
        .clear_ip_transports()
        .bind_addr("127.0.0.1:0")
        .unwrap()
        .bind()
        .await
        .unwrap();
    // Like the old app's accept loop: log and go on.
    tokio::spawn({
        let old = old.clone();
        async move {
            while let Some(incoming) = old.accept().await {
                let _ = incoming.accept().unwrap().await;
            }
        }
    });
    let ticket = iroh_tickets::endpoint::EndpointTicket::new(old.addr()).to_string();
    let node = Node::bind_local(None).await.unwrap();
    let start = Instant::now();
    let Err(error) = soon(node.dial_chat(&ticket)).await else { panic!("connected") };
    assert!(error.downcast_ref::<ChatUnsupported>().is_some(), "{error:#}");
    assert!(start.elapsed() < Duration::from_secs(3));

    assert!(node.dial_chat("garbage").await.is_err());
    assert!(node.dial_chat(&node.ticket().await.unwrap()).await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn blob_round_trip_while_frames_flow() {
    let (_host, _guest, at_host, at_guest) = pair().await;
    let dir = Dir::new("roundtrip");
    let (file, data, hash) = dir.blob("source", 3_000_000);
    let offsets = serve_all(&at_host, &file);
    let part = dir.join("part");
    let progress = AtomicU64::new(0);
    let fetch = async { soon(at_guest.fetch_blob(hash, data.len() as u64, &part, &progress)).await.unwrap() };
    let chat = async {
        for n in 0..50 {
            at_host.send(&text(n, 100)).unwrap();
            assert_eq!(next_frame(&at_guest).await, text(n, 100));
        }
    };
    tokio::join!(fetch, chat);
    assert!(std::fs::read(&part).unwrap() == data);
    assert_eq!(progress.load(Ordering::Relaxed), data.len() as u64);
    // Already complete: checked and accepted without asking again.
    soon(at_guest.fetch_blob(hash, data.len() as u64, &part, &progress)).await.unwrap();
    assert_eq!(*offsets.lock().unwrap(), [0]);
}

#[tokio::test(flavor = "multi_thread")]
async fn many_fetches_wait_their_turn() {
    let (_host, _guest, at_host, at_guest) = pair().await;
    let dir = Dir::new("many");
    let (file, data, hash) = dir.blob("source", 200_000);
    let offsets = serve_all(&at_host, &file);
    let fetches: Vec<_> = (0..MAX_FETCHES * 3)
        .map(|i| {
            let (link, part, size) = (at_guest.clone(), dir.join(&format!("part{i}")), data.len() as u64);
            tokio::spawn(async move { link.fetch_blob(hash, size, &part, &AtomicU64::new(0)).await })
        })
        .collect();
    for fetch in fetches {
        soon(fetch).await.unwrap().unwrap();
    }
    assert_eq!(offsets.lock().unwrap().len(), MAX_FETCHES * 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn blob_resumes_after_cancel_and_from_a_stale_part() {
    let (_host, guest, at_host, at_guest) = pair().await;
    let dir = Dir::new("resume");
    let (file, data, hash) = dir.blob("source", 400_000);
    let size = data.len() as u64;
    let offsets = serve_all(&at_host, &file);
    let part = dir.join("part");
    let progress = AtomicU64::new(0);

    // Slow enough to cancel on the way (100 KB/s).
    guest.set_chat_transfer_limit(Some(800));
    {
        let fetch = at_guest.fetch_blob(hash, size, &part, &progress);
        assert!(tokio::time::timeout(Duration::from_secs(1), fetch).await.is_err(), "too fast to cancel");
    }
    // A write may still be finishing in the background.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let kept = std::fs::metadata(&part).unwrap().len();
    assert!(kept > 0 && kept < size, "{kept}");
    guest.set_chat_transfer_limit(None);
    soon(at_guest.fetch_blob(hash, size, &part, &progress)).await.unwrap();
    assert!(std::fs::read(&part).unwrap() == data);
    assert_eq!(*offsets.lock().unwrap(), [0, kept]);

    // Longer than the file can be: started over.
    std::fs::write(&part, vec![1; data.len() + 1]).unwrap();
    soon(at_guest.fetch_blob(hash, size, &part, &progress)).await.unwrap();
    assert!(std::fs::read(&part).unwrap() == data);
    assert_eq!(*offsets.lock().unwrap(), [0, kept, 0]);
}

#[tokio::test(flavor = "multi_thread")]
async fn wrong_bytes_are_deleted() {
    let (_host, _guest, at_host, at_guest) = pair().await;
    let dir = Dir::new("corrupt");
    let (file, data, hash) = dir.blob("source", 100_000);
    let size = data.len() as u64;
    serve_all(&at_host, &file);
    let progress = AtomicU64::new(0);
    let is = |e: anyhow::Error, kind| assert_eq!(e.downcast_ref::<FetchError>(), Some(&kind), "{e:#}");

    // The peer sends other bytes than promised.
    let part = dir.join("part");
    is(soon(at_guest.fetch_blob([1; 32], size, &part, &progress)).await.unwrap_err(), FetchError::Corrupt);
    assert!(!part.exists());
    // What we had before was bad: the check covers the whole file.
    std::fs::write(&part, [0xaa; 10]).unwrap();
    is(soon(at_guest.fetch_blob(hash, size, &part, &progress)).await.unwrap_err(), FetchError::Corrupt);
    assert!(!part.exists());
    // The peer's file is larger than promised: never written past the size.
    is(soon(at_guest.fetch_blob(hash, 10, &part, &progress)).await.unwrap_err(), FetchError::Corrupt);
    assert!(std::fs::metadata(&part).unwrap().len() <= 10);
    assert!(at_guest.fetch_blob(hash, MAX_ATTACHMENT_BYTES + 1, &part, &progress).await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn refusals_are_told_apart_from_failures() {
    let (_host, _guest, at_host, at_guest) = pair().await;
    let dir = Dir::new("refuse");
    let fetch = |name: &str| {
        let (link, part) = (at_guest.clone(), dir.join(name));
        tokio::spawn(async move { link.fetch_blob([1; 32], 10, &part, &AtomicU64::new(0)).await })
    };
    let refused = |e: anyhow::Error| assert_eq!(e.downcast_ref::<FetchError>(), Some(&FetchError::Refused), "{e:#}");

    let first = fetch("a");
    let request = next_request(&at_host).await;
    assert_eq!((request.hash, request.offset), ([1; 32], 0));
    request.refuse();
    refused(soon(first).await.unwrap().unwrap_err());

    let second = fetch("b");
    drop(next_request(&at_host).await);
    refused(soon(second).await.unwrap().unwrap_err());

    let third = fetch("c");
    assert!(next_request(&at_host).await.serve(&dir.join("missing")).await.is_err());
    refused(soon(third).await.unwrap().unwrap_err());

    // The link going away is no refusal.
    let fourth = fetch("d");
    let request = next_request(&at_host).await;
    at_host.close("bye");
    let error = soon(fourth).await.unwrap().unwrap_err();
    assert!(error.downcast_ref::<FetchError>().is_none(), "{error:#}");
    assert!(soon(request.serve(&dir.join("missing"))).await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn either_side_can_limit_and_pause() {
    for sender_side in [true, false] {
        let (host, guest, at_host, at_guest) = pair().await;
        let dir = Dir::new(if sender_side { "limit-up" } else { "limit-down" });
        let (file, data, hash) = dir.blob("source", 300_000);
        serve_all(&at_host, &file);
        let limited = if sender_side { &host } else { &guest };
        let part = dir.join("part");
        let progress = Arc::new(AtomicU64::new(0));
        let received = || progress.load(Ordering::Relaxed);

        limited.set_chat_transfer_limit(Some(400)); // 50 KB/s
        let start = Instant::now();
        let fetch = tokio::spawn({
            let (link, part, progress, size) = (at_guest.clone(), part.clone(), progress.clone(), data.len() as u64);
            async move { link.fetch_blob(hash, size, &part, &progress).await }
        });
        tokio::time::sleep(Duration::from_secs(2)).await;
        let rate = received() as f64 / start.elapsed().as_secs_f64();
        assert!((20_000.0..65_000.0).contains(&rate), "{rate:.0} B/s, sender side: {sender_side}");

        limited.set_chat_transfer_limit(Some(0));
        tokio::time::sleep(Duration::from_millis(300)).await;
        let paused_at = received();
        // Text still flows while attachments are paused.
        at_host.send(&text(1, 1_000)).unwrap();
        assert_eq!(next_frame(&at_guest).await, text(1, 1_000));
        tokio::time::sleep(Duration::from_millis(700)).await;
        assert_eq!(received(), paused_at, "went on while paused");
        assert!(!fetch.is_finished());

        limited.set_chat_transfer_limit(None);
        soon(fetch).await.unwrap().unwrap();
        assert!(std::fs::read(&part).unwrap() == data);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn close_delivers_what_was_queued() {
    for by_drop in [false, true] {
        let (_host, _guest, at_host, at_guest) = pair().await;
        const COUNT: usize = 60;
        for n in 0..COUNT {
            at_host.send(&text(n, 500)).unwrap();
        }
        if by_drop {
            drop(at_host);
        } else {
            at_host.close("done");
            at_host.close("again");
            assert!(at_host.is_closed());
            assert!(at_host.send(&text(0, 1)).is_err());
            assert!(soon(at_host.next_event()).await.is_none());
        }
        // Read only after the connection is gone: what had arrived is still delivered.
        let start = Instant::now();
        while !at_guest.is_closed() {
            assert!(start.elapsed() < Duration::from_secs(4), "the peer never saw the close");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        for n in 0..COUNT {
            assert_eq!(next_frame(&at_guest).await, text(n, 500));
        }
        assert!(soon(at_guest.next_event()).await.is_none());
        assert!(at_guest.send(&text(0, 1)).is_err());
    }
}
