// Copyright 2026 Boxy (bboxy450) and contributors.
// SPDX-License-Identifier: LicenseRef-bboxy450-Software-License-1.0-Draft
// Project: bboxy450-harness — https://github.com/bboxy450/bboxy450-harness
// License: https://github.com/bboxy450/bboxy450-harness/blob/main/LICENSE
// Credit copied/adapted/translated reuse accurately; independent inspiration credit requested.
// Policy: https://github.com/bboxy450/bboxy450-harness/blob/main/ATTRIBUTION.md
mod support;
use bboxy450_harness::{
    gateway::{
        Gateway, Subscribe,
        unix::{ClientError, UnixClient, UnixServer},
    },
    protocol::*,
};
use std::{
    os::unix::fs::PermissionsExt,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixListener,
};
#[tokio::test]
async fn transport_replay_and_duplicate_admission_equal_inproc() {
    let s = support::session(vec![support::sse("text")], false).await;
    let path = s.temp.path().join("sock");
    let server = UnixServer::bind(path.clone(), s.gateway.clone())
        .await
        .unwrap();
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let req = Subscribe {
        session: s.gateway.hello().meta.session,
        after: None,
        ephemeral: false,
        tail: None,
        before: None,
    };
    let (client, mut sub) = UnixClient::connect(&path, req).await.unwrap();
    let op = support::prompt(&s.gateway, "remote");
    let ack = client.send(op.clone()).await.unwrap();
    assert_eq!(ack.op_id, op.op_id);
    assert!(s.gateway.send(op.clone()).unwrap().duplicate);
    assert!(client.send(op).await.unwrap().duplicate);
    let events = support::end(&mut sub).await;
    bboxy450_harness::protocol::laws::check_authored(&events).unwrap();
    client.close();
    server.close().await.unwrap();
    support::close(s).await;
}
#[tokio::test]
async fn withheld_ack_times_out_without_blocking_envelopes_and_same_id_is_safe() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("mock.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let events = include_str!("fixtures/protocol/all-items.jsonl")
        .lines()
        .map(|l| serde_json::from_str::<Envelope>(l).unwrap())
        .collect::<Vec<_>>();
    let meta = if let Event::SessionStarted { meta } = &events[0].event {
        meta.clone()
    } else {
        panic!()
    };
    let hello = bboxy450_harness::gateway::Hello {
        v: PROTOCOL,
        epoch: Epoch(1),
        head: Seq(0),
        meta: meta.clone(),
        start: None,
    };
    let effects = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let n = effects.clone();
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let (r, mut w) = socket.into_split();
        let mut r = BufReader::new(r).lines();
        r.next_line().await.unwrap();
        w.write_all((serde_json::to_string(&hello).unwrap() + "\n").as_bytes())
            .await
            .unwrap();
        let first: OpEnvelope =
            serde_json::from_str(&r.next_line().await.unwrap().unwrap()).unwrap();
        n.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        for e in &events {
            w.write_all((serde_json::to_string(e).unwrap() + "\n").as_bytes())
                .await
                .unwrap();
        }
        let second: OpEnvelope =
            serde_json::from_str(&r.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(first.op_id, second.op_id);
        let ack =
            serde_json::json!({"op_id":second.op_id,"ack":{"op_id":second.op_id,"duplicate":true}});
        w.write_all((ack.to_string() + "\n").as_bytes())
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
    });
    let (client, mut sub) = UnixClient::connect(
        &path,
        Subscribe {
            session: meta.session,
            after: None,
            ephemeral: false,
            tail: None,
            before: None,
        },
    )
    .await
    .unwrap();
    let op = OpEnvelope {
        v: PROTOCOL,
        session: meta.session,
        op_id: OpId::new(),
        op: Op::Compact,
    };
    let c = client.clone();
    let intent = op.clone();
    let start = Instant::now();
    let send = tokio::spawn(async move { c.send(intent).await });
    let transcript = support::end(&mut sub).await;
    assert!(!transcript.is_empty());
    assert!(start.elapsed() < Duration::from_secs(1));
    assert_eq!(
        send.await.unwrap(),
        Err(ClientError::Timeout { op_id: op.op_id })
    );
    assert!(start.elapsed() < Duration::from_millis(5100));
    assert!(client.send(op).await.unwrap().duplicate);
    assert_eq!(effects.load(std::sync::atomic::Ordering::SeqCst), 1);
    client.close();
    server.await.unwrap();
}
#[tokio::test]
async fn disconnection_resolves_all_pending_sends() {
    let t = tempfile::tempdir().unwrap();
    let path = t.path().join("sock");
    let listener = UnixListener::bind(&path).unwrap();
    let meta = support::meta(t.path().into());
    let hello = bboxy450_harness::gateway::Hello {
        v: PROTOCOL,
        epoch: Epoch(1),
        head: Seq(0),
        meta: meta.clone(),
        start: None,
    };
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let (r, mut w) = socket.into_split();
        let mut r = BufReader::new(r).lines();
        r.next_line().await.unwrap();
        w.write_all((serde_json::to_string(&hello).unwrap() + "\n").as_bytes())
            .await
            .unwrap();
        r.next_line().await.unwrap();
        r.next_line().await.unwrap();
    });
    let (c, _) = UnixClient::connect(
        &path,
        Subscribe {
            session: meta.session,
            after: None,
            ephemeral: false,
            tail: None,
            before: None,
        },
    )
    .await
    .unwrap();
    let op = |id| OpEnvelope {
        v: PROTOCOL,
        session: meta.session,
        op_id: id,
        op: Op::Compact,
    };
    let (a, b) = tokio::join!(c.send(op(OpId::new())), c.send(op(OpId::new())));
    assert_eq!(a, Err(ClientError::Disconnected));
    assert_eq!(b, Err(ClientError::Disconnected));
    server.await.unwrap();
}

// The term delivery consumer requests ephemeral=false and expires at 20s.
// Exercise the existing real 15s actor timer, without requests or fake activity.
// An optional separately built term probe supplies actual-consumer evidence;
// the canonical test always verifies the same false-subscription wire boundary.
#[tokio::test]
async fn idle_durable_subscriber_keeps_transport_fresh_without_semantic_activity() {
    let s = support::session(vec![], false).await;
    let path = s.temp.path().join("idle.sock");
    let server = UnixServer::bind(path.clone(), s.gateway.clone())
        .await
        .unwrap();
    let hello = s.gateway.hello();
    let log = s
        .temp
        .path()
        .join("sessions")
        .join(format!("{}.jsonl", hello.meta.session));
    let before = std::fs::read(&log).unwrap();
    let (client, mut sub) = UnixClient::connect(
        &path,
        Subscribe {
            session: hello.meta.session,
            after: Some((hello.epoch, hello.head)),
            ephemeral: false,
            tail: None,
            before: None,
        },
    )
    .await
    .unwrap();
    let probe = std::env::var_os("BBOXY_TERM_HEARTBEAT_PROBE").map(|executable| {
        let mut command = tokio::process::Command::new(executable);
        command
            .arg(&path)
            .kill_on_drop(true)
            .stdout(std::process::Stdio::piped());
        for key in [
            "BBOXY_CAPABILITY",
            "BBOXY_CAPABILITY_FILE",
            "BBOXY_SEAT_ID",
            "BBOXY_SOCK",
        ] {
            command.env_remove(key);
        }
        command.spawn().unwrap()
    });
    let start = Instant::now();
    let deadline = tokio::time::sleep(Duration::from_secs(21));
    tokio::pin!(deadline);
    let mut heartbeats = 0;
    let mut last_frame = start;
    loop {
        tokio::select! {
            _ = &mut deadline => break,
            event = sub.recv() => {
                let event = event.expect("silent subscriber must remain connected");
                assert_eq!(event.session, hello.meta.session);
                assert_eq!(event.epoch, hello.epoch);
                assert!(event.seq.is_none());
                assert!(event.cause.is_none());
                assert!(matches!(event.event, Event::Status { phase: Phase::Idle }));
                assert!(last_frame.elapsed() < Duration::from_secs(20), "heartbeat exceeded consumer freshness bound");
                last_frame = Instant::now();
                heartbeats += 1;
            }
        }
    }
    assert!(start.elapsed() > Duration::from_secs(20));
    assert!(
        heartbeats > 0,
        "durable-only subscriber filtered the idle heartbeat"
    );
    assert!(last_frame.elapsed() < Duration::from_secs(20));
    assert_eq!(
        std::fs::read(&log).unwrap(),
        before,
        "transport heartbeat must not fabricate durable semantic activity"
    );
    assert_eq!(s.gateway.hello().head, hello.head);
    if let Some(probe) = probe {
        let output = tokio::time::timeout(Duration::from_secs(5), probe.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        assert!(
            output.status.success(),
            "actual term consumer failed: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        println!(
            "actual term consumer: {}",
            String::from_utf8_lossy(&output.stdout)
        );
    }
    println!(
        "idle socket: elapsed={:?}, heartbeats={heartbeats}, ephemeral=false, unchanged durable semantic activity",
        start.elapsed()
    );
    client.close();
    server.close().await.unwrap();
    support::close(s).await;
}

#[cfg(feature = "test-fixtures")]
#[tokio::test]
async fn transport_status_bypasses_only_the_item_ephemeral_filter() {
    let own = tempfile::tempdir().unwrap();
    let meta = support::meta(own.path().into());
    let (gateway, publish) = bboxy450_harness::gateway::InProc::fixture(meta.clone(), Epoch(1));
    let mut sub = gateway
        .subscribe(Subscribe {
            session: meta.session,
            after: None,
            ephemeral: false,
            tail: None,
            before: None,
        })
        .unwrap();
    let item = ItemId::new();
    for event in [
        Event::ItemSnapshot {
            item,
            partial: Item::AgentMessage {
                markdown: "filtered".into(),
            },
        },
        Event::Status { phase: Phase::Idle },
    ] {
        publish(Envelope {
            v: PROTOCOL,
            session: meta.session,
            epoch: Epoch(1),
            seq: None,
            at: Seq(0),
            ts_ms: 0,
            cause: None,
            event,
            raw: None,
            native: None,
            ext: Default::default(),
        });
    }
    let event = tokio::time::timeout(Duration::from_secs(1), sub.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(event.event, Event::Status { .. }));
    assert!(
        tokio::time::timeout(Duration::from_millis(100), sub.recv())
            .await
            .is_err()
    );
}
