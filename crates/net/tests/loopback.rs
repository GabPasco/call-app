//! Offline nodes in one process, connected over loopback.

use std::time::Duration;

use call_net::{AudioPacket, Call, Control, EncodedFrame, NetEvent, Node, PathKind};
use crossbeam_channel::Receiver;

const WAIT: Duration = Duration::from_secs(10);

fn init_tracing() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "call_net=debug".into()),
        )
        .with_test_writer()
        .try_init();
}

/// Poll a crossbeam receiver from async code without blocking the runtime.
async fn recv<T>(rx: &Receiver<T>) -> T {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        if let Ok(v) = rx.try_recv() {
            return v;
        }
        assert!(tokio::time::Instant::now() < deadline, "timed out waiting for a message");
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

/// Collect everything that arrives until the channel stays quiet for `quiet`.
async fn drain<T>(rx: &Receiver<T>, quiet: Duration) -> Vec<T> {
    let mut out = Vec::new();
    let mut last = tokio::time::Instant::now();
    loop {
        match rx.try_recv() {
            Ok(v) => {
                out.push(v);
                last = tokio::time::Instant::now();
            }
            Err(_) => {
                if last.elapsed() > quiet {
                    return out;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        }
    }
}

async fn control(call: &Call) -> Control {
    match recv(&call.events()).await {
        NetEvent::Control(c) => c,
        other => panic!("expected control message, got {other:?}"),
    }
}

async fn closed(call: &Call) -> String {
    loop {
        match recv(&call.events()).await {
            NetEvent::Closed { reason } => return reason,
            NetEvent::Control(_) => continue,
        }
    }
}

/// Returns (dialer node, acceptor node, dialer call, acceptor call).
async fn pair() -> (Node, Node, Call, Call) {
    init_tracing();
    let host = Node::bind_local(None).await.unwrap();
    let guest = Node::bind_local(None).await.unwrap();
    let ticket = host.ticket().await.unwrap();
    let accept = tokio::spawn({
        let host = host.clone();
        async move { host.accept().await }
    });
    let dialer = tokio::time::timeout(WAIT, guest.dial(&ticket)).await.unwrap().unwrap();
    let acceptor = tokio::time::timeout(WAIT, accept).await.unwrap().unwrap().unwrap().unwrap();
    assert_eq!(dialer.remote_id(), host.id());
    assert_eq!(acceptor.remote_id(), guest.id());
    (guest, host, dialer, acceptor)
}

fn frame(id: u32, keyframe: bool, len: usize) -> EncodedFrame {
    EncodedFrame {
        frame_id: id,
        timestamp_ms: id * 33,
        keyframe,
        codec: Default::default(),
        data: (0..len).map(|i| (i as u32).wrapping_mul(31).wrapping_add(id) as u8).collect(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn control_roundtrip_both_ways() {
    let (_g, _h, a, b) = pair().await;
    let hello_a = Control::hello(call_proto::PROTOCOL_VERSION, "alice".into());
    let hello_b = Control::hello(call_proto::PROTOCOL_VERSION, "bob".into());
    a.send_control(hello_a.clone()).unwrap();
    assert_eq!(control(&b).await, hello_a);
    b.send_control(hello_b.clone()).unwrap();
    b.send_control(Control::Ping(7)).unwrap();
    b.send_control(Control::Muted(true)).unwrap();
    assert_eq!(control(&a).await, hello_b);
    assert_eq!(control(&a).await, Control::Ping(7));
    assert_eq!(control(&a).await, Control::Muted(true));
    a.send_control(Control::Pong(7)).unwrap();
    assert_eq!(control(&b).await, Control::Pong(7));

    let stats = a.stats();
    assert_eq!(stats.path, PathKind::Direct);
    assert!(stats.sent_packets > 0);
    assert!(stats.sent_bytes > 0 && stats.recv_bytes > 0);
    assert!(stats.congestion_window > 0);
    assert!(stats.rtt_ms < 1000);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn audio_datagram_roundtrip() {
    let (_g, _h, a, b) = pair().await;
    let rx = b.audio_rx();
    // Datagrams are unreliable, so send a few and check what arrives is intact.
    for seq in 0..20u16 {
        a.send_audio(&AudioPacket { seq, timestamp: seq as u32 * 960, data: vec![seq as u8; 80] });
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    let first = recv(&rx).await;
    let mut got = vec![first];
    got.extend(drain(&rx, Duration::from_millis(200)).await);
    assert!(got.len() >= 10, "only {} of 20 datagrams arrived", got.len());
    for p in &got {
        assert_eq!(p.timestamp, p.seq as u32 * 960);
        assert_eq!(p.data, vec![p.seq as u8; 80]);
    }
    // Oversized packets are dropped silently, not panicking or erroring.
    a.send_audio(&AudioPacket { seq: 99, timestamp: 0, data: vec![0; 64 * 1024] });
    // And the other direction works too.
    b.send_audio(&AudioPacket { seq: 1, timestamp: 2, data: vec![3] });
    assert_eq!(recv(&a.audio_rx()).await, AudioPacket { seq: 1, timestamp: 2, data: vec![3] });
    assert!(drain(&rx, Duration::from_millis(100)).await.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn share_audio_has_its_own_channel() {
    let (_g, _h, a, b) = pair().await;
    let (voice, share) = (b.audio_rx(), b.share_audio_rx());
    // Datagrams are unreliable: send a few of each and check nothing crosses over.
    for seq in 0..10u16 {
        a.send_audio(&AudioPacket { seq, timestamp: 0, data: vec![1] });
        a.send_share_audio(&AudioPacket { seq, timestamp: 0, data: vec![2; 300] });
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    let mut got_share = vec![recv(&share).await];
    got_share.extend(drain(&share, Duration::from_millis(200)).await);
    let got_voice = drain(&voice, Duration::from_millis(50)).await;
    assert!(got_share.len() >= 5, "only {} of 10 share datagrams arrived", got_share.len());
    assert!(got_share.iter().all(|p| p.data == vec![2; 300]));
    assert!(!got_voice.is_empty() && got_voice.iter().all(|p| p.data == vec![1]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn video_frame_roundtrip() {
    let (_g, _h, a, b) = pair().await;
    let rx = b.video_rx();
    // Pause between frames so each one is acknowledged before the next is sent
    // (a large unacknowledged frame can be reset by the next one if it backs up the link).
    let ack_pause = Duration::from_millis(100);
    let small = frame(0, true, 1_000);
    a.send_video(small.clone());
    assert_eq!(recv(&rx).await, small);
    tokio::time::sleep(ack_pause).await;

    let big = frame(1, false, 1024 * 1024);
    a.send_video(big.clone());
    assert_eq!(recv(&rx).await, big);
    tokio::time::sleep(ack_pause).await;

    let big_key = frame(2, true, 3 * 1024 * 1024);
    a.send_video(big_key.clone());
    assert_eq!(recv(&rx).await, big_key);
    tokio::time::sleep(ack_pause).await;

    // Reverse direction.
    let back = frame(5, false, 10_000);
    b.send_video(back.clone());
    assert_eq!(recv(&a.video_rx()).await, back);
    assert_eq!(a.stats().video_frames_dropped, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn video_drops_old_frames_when_backlogged() {
    let (_g, _h, a, b) = pair().await;
    let rx = b.video_rx();
    // Queue 30 large delta frames at once: older ones must be dropped, the newest delivered.
    let frames: Vec<_> = (0..30).map(|id| frame(id, false, 512 * 1024)).collect();
    for f in frames {
        a.send_video(f);
    }
    let first = recv(&rx).await;
    let mut got = vec![first];
    got.extend(drain(&rx, Duration::from_millis(500)).await);
    let ids: Vec<u32> = got.iter().map(|f| f.frame_id).collect();
    assert_eq!(*ids.last().unwrap(), 29, "newest frame must arrive, got {ids:?}");
    assert!(ids.len() < 30, "expected some frames dropped, got {ids:?}");
    for f in &got {
        assert_eq!(*f, frame(f.frame_id, false, 512 * 1024), "corrupt frame");
    }
    let dropped = a.stats().video_frames_dropped;
    assert!(dropped > 0);
    // A frame reset after it arrived but before it was acknowledged counts as dropped
    // although the peer got it, so this is a lower bound.
    assert!(dropped as usize + ids.len() >= 30, "ids {ids:?}, dropped {dropped}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn video_keeps_inflight_keyframe() {
    let (_g, _h, a, b) = pair().await;
    let rx = b.video_rx();
    // A big keyframe followed by small deltas: the keyframe must not be dropped
    // by the deltas, and the newest delta must arrive.
    let key = frame(0, true, 4 * 1024 * 1024);
    let deltas: Vec<_> = (1..=10).map(|id| frame(id, false, 50_000)).collect();
    a.send_video(key.clone());
    for f in deltas {
        tokio::time::sleep(Duration::from_millis(1)).await;
        a.send_video(f);
    }
    let first = recv(&rx).await;
    let mut got = vec![first];
    got.extend(drain(&rx, Duration::from_millis(500)).await);
    let ids: Vec<u32> = got.iter().map(|f| f.frame_id).collect();
    assert!(ids.contains(&0), "keyframe must be delivered, got {ids:?}");
    assert!(ids.contains(&10), "newest frame must be delivered, got {ids:?}");
    assert_eq!(got.iter().find(|f| f.frame_id == 0).unwrap(), &key);
    let dropped = a.stats().video_frames_dropped;
    assert!(dropped as usize + ids.len() >= 11, "ids {ids:?}, dropped {dropped}");

    // A new keyframe does replace an in-flight keyframe.
    let (k1, k2) = (frame(20, true, 4 * 1024 * 1024), frame(21, true, 1000));
    a.send_video(k1);
    a.send_video(k2);
    let got = drain(&rx, Duration::from_millis(500)).await;
    let ids: Vec<u32> = got.iter().map(|f| f.frame_id).collect();
    assert_eq!(ids.last(), Some(&21), "got {ids:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn close_delivers_closed_on_both_sides() {
    let (_g, _h, a, b) = pair().await;
    a.send_control(Control::Bye).unwrap();
    a.close("hung up");
    a.close("again"); // idempotent
    assert!(a.is_closed());
    assert!(a.send_control(Control::Ping(1)).is_err());

    // The Bye queued before close() is flushed first.
    assert_eq!(control(&b).await, Control::Bye);
    assert_eq!(recv(&b.events()).await, NetEvent::Closed { reason: "hung up".into() });
    assert_eq!(recv(&a.events()).await, NetEvent::Closed { reason: "hung up".into() });
    assert!(b.is_closed());
    // Media calls after close are harmless no-ops.
    a.send_audio(&AudioPacket { seq: 0, timestamp: 0, data: vec![1] });
    a.send_video(frame(0, true, 10));
    b.close("late");

    // Exactly one Closed, nothing after it.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(a.events().try_recv().is_err());
    assert!(b.events().try_recv().is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn acceptor_close_and_drop() {
    let (_g, _h, a, b) = pair().await;
    b.close("busy");
    assert_eq!(closed(&a).await, "busy");
    assert_eq!(closed(&b).await, "busy");

    // Dropping every handle of a call closes it for the peer.
    let (_g, _h, a, b) = pair().await;
    let events = b.events();
    drop(a);
    match recv(&events).await {
        NetEvent::Closed { reason } => assert_eq!(reason, "call dropped"),
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dial_rejects_garbage_and_accept_ends_on_shutdown() {
    init_tracing();
    let host = Node::bind_local(None).await.unwrap();
    let guest = Node::bind_local(Some([7; 32])).await.unwrap();
    assert_eq!(guest.secret_key(), [7; 32]);
    assert!(guest.dial("not a ticket").await.is_err());
    assert!(host.dial(&host.ticket().await.unwrap()).await.is_err(), "dialing self");

    let accept = tokio::spawn({
        let host = host.clone();
        async move { host.accept().await }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    host.shutdown().await;
    let res = tokio::time::timeout(WAIT, accept).await.unwrap().unwrap().unwrap();
    assert!(res.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rejects_connection_without_preamble() {
    init_tracing();
    let host = Node::bind_local(None).await.unwrap();
    let rogue = Node::bind_local(None).await.unwrap();
    let ticket: iroh_tickets::endpoint::EndpointTicket = host.ticket().await.unwrap().parse().unwrap();
    let accept = tokio::spawn({
        let host = host.clone();
        async move { host.accept().await }
    });
    // Connect at the QUIC level and send a wrong preamble.
    let conn = rogue.endpoint().connect(ticket, call_proto::ALPN).await.unwrap();
    let (mut send, _recv) = conn.open_bi().await.unwrap();
    send.write_all(b"NOPE").await.unwrap();
    let err = conn.closed().await;
    assert!(matches!(err, iroh::endpoint::ConnectionError::ApplicationClosed(_)), "{err:?}");
    // The listener keeps going and still accepts a proper call afterwards.
    let call = rogue.dial(&host.ticket().await.unwrap()).await.unwrap();
    let incoming = tokio::time::timeout(WAIT, accept).await.unwrap().unwrap().unwrap().unwrap();
    call.send_control(Control::Ping(3)).unwrap();
    assert_eq!(control(&incoming).await, Control::Ping(3));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stalled_connection_does_not_block_others() {
    init_tracing();
    let host = Node::bind_local(None).await.unwrap();
    let stalled = Node::bind_local(None).await.unwrap();
    let guest = Node::bind_local(None).await.unwrap();
    let ticket = host.ticket().await.unwrap();
    let accept = tokio::spawn({
        let host = host.clone();
        async move { host.accept().await }
    });
    // Connects but never opens the control stream.
    let addr: iroh_tickets::endpoint::EndpointTicket = ticket.parse().unwrap();
    let _conn = stalled.endpoint().connect(addr, call_proto::ALPN).await.unwrap();
    let start = std::time::Instant::now();
    let _call = guest.dial(&ticket).await.unwrap();
    let incoming = tokio::time::timeout(WAIT, accept).await.unwrap().unwrap().unwrap().unwrap();
    assert_eq!(incoming.remote_id(), guest.id());
    assert!(start.elapsed() < call_net::PREAMBLE_TIMEOUT / 2, "took {:?}", start.elapsed());
}

/// Three people in one call: every pair has its own connection, all of them busy with
/// control messages, voice and video at once, and nothing crosses over.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn full_mesh_of_three() {
    const PACKETS: u16 = 50;
    const FRAMES: u32 = 10;
    init_tracing();
    let mut nodes = Vec::new();
    for _ in 0..3 {
        nodes.push(Node::bind_local(None).await.unwrap());
    }
    // `links[i]` holds node i's calls, by the index of the node at the other end.
    let mut links: Vec<Vec<(usize, Call)>> = vec![Vec::new(); 3];
    for (a, b) in [(0, 1), (0, 2), (1, 2)] {
        let ticket = nodes[b].ticket().await.unwrap();
        let accept = tokio::spawn({
            let node = nodes[b].clone();
            async move { node.accept().await }
        });
        let dialed = tokio::time::timeout(WAIT, nodes[a].dial(&ticket)).await.unwrap().unwrap();
        let accepted = tokio::time::timeout(WAIT, accept).await.unwrap().unwrap().unwrap().unwrap();
        assert_eq!(dialed.remote_id(), nodes[b].id());
        assert_eq!(accepted.remote_id(), nodes[a].id());
        links[a].push((b, dialed));
        links[b].push((a, accepted));
    }

    // What node `from` sends is recognizable by its content.
    let voice = |from: usize, seq: u16| AudioPacket {
        seq,
        timestamp: u32::from(seq) * 960,
        data: vec![from as u8 + 1; 80],
    };
    let video = |from: usize, id: u32| frame(from as u32 * 1000 + id, id == 0, 20_000);

    let senders: Vec<_> = links
        .iter()
        .enumerate()
        .map(|(me, calls)| {
            let calls: Vec<Call> = calls.iter().map(|(_, c)| c.clone()).collect();
            tokio::spawn(async move {
                for call in &calls {
                    call.send_control(Control::hello(call_proto::PROTOCOL_VERSION, format!("node {me}"))).unwrap();
                }
                for seq in 0..PACKETS {
                    for call in &calls {
                        call.send_audio(&voice(me, seq));
                        if seq % 5 == 0 {
                            call.send_video(video(me, u32::from(seq) / 5));
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                for call in &calls {
                    call.send_control(Control::Ping(me as u64)).unwrap();
                }
            })
        })
        .collect();
    for s in senders {
        s.await.unwrap();
    }

    for (me, calls) in links.iter().enumerate() {
        for (peer, call) in calls {
            let hello = Control::hello(call_proto::PROTOCOL_VERSION, format!("node {peer}"));
            assert_eq!(control(call).await, hello, "node {me}");
            assert_eq!(control(call).await, Control::Ping(*peer as u64), "node {me}");
            // Voice is unreliable, but loopback loses next to nothing.
            let got = drain(&call.audio_rx(), Duration::from_millis(100)).await;
            assert!(got.len() >= usize::from(PACKETS) / 2, "node {me} got {} from {peer}", got.len());
            assert!(got.iter().all(|p| *p == voice(*peer, p.seq)), "node {me} heard someone else");
            let got = drain(&call.video_rx(), Duration::from_millis(100)).await;
            assert!(got.len() >= FRAMES as usize / 2, "node {me} got {} frames from {peer}", got.len());
            assert!(got.iter().all(|f| *f == video(*peer, f.frame_id % 1000)), "node {me}");
        }
    }

    // One person leaving ends only their own connections.
    for (_, call) in &links[2] {
        call.close("left");
    }
    for calls in &links[..2] {
        let (_, gone) = calls.iter().find(|(p, _)| *p == 2).unwrap();
        assert_eq!(closed(gone).await, "left");
    }
    let (_, a) = links[0].iter().find(|(p, _)| *p == 1).unwrap();
    let (_, b) = links[1].iter().find(|(p, _)| *p == 0).unwrap();
    a.send_control(Control::Ping(99)).unwrap();
    assert_eq!(control(b).await, Control::Ping(99));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn video_rejected_while_accept_video_false_and_next_event_works() {
    init_tracing();
    let (_na, _nb, a, b) = pair().await;
    // Block video before any stream arrives (pre-auth / unwatched peer).
    b.set_accept_video(false);
    a.send_video(frame(0, true, 20_000));
    a.send_video(frame(1, false, 20_000));
    let blocked = drain(&b.video_rx(), Duration::from_millis(200)).await;
    assert!(blocked.is_empty(), "expected no frames while accept_video=false, got {}", blocked.len());

    // Once enabled, subsequent video frames flow normally.
    b.set_accept_video(true);
    a.send_video(frame(2, true, 20_000));
    let got = drain(&b.video_rx(), Duration::from_millis(500)).await;
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].frame_id, 2);

    // Async `next_event` delivers control messages and the terminal `Closed` event.
    a.send_control(Control::Ping(123)).unwrap();
    let ev = tokio::time::timeout(WAIT, b.next_event()).await.unwrap().unwrap();
    assert_eq!(ev, NetEvent::Control(Control::Ping(123)));
    a.close("bye");
    let end = tokio::time::timeout(WAIT, b.next_event()).await.unwrap().unwrap();
    assert!(matches!(end, NetEvent::Closed { reason } if reason == "bye"));
    assert_eq!(tokio::time::timeout(WAIT, b.next_event()).await.unwrap(), None);
}

/// After a stall everything arrives at once: more frames than the app's channel holds
/// (16) wait for it instead of being dropped, which would cost a keyframe.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_burst_of_frames_waits_for_the_app() {
    let (_na, _nb, a, b) = pair().await;
    for id in 0..40 {
        // Apart, so that the sender doesn't thin out its own queue.
        a.send_video(frame(id, id == 0, 200));
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let mut got: Vec<u32> = drain(&b.video_rx(), Duration::from_millis(300)).await.iter().map(|f| f.frame_id).collect();
    got.sort();
    let sent = 40 - a.stats().video_frames_dropped as usize;
    assert_eq!(b.diagnostics().video_rx_dropped, 0);
    assert_eq!(got.len(), sent, "{got:?}");
    assert!(sent > 20, "only {sent} sent");
}
