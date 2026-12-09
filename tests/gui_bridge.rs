// Copyright 2026 Boxy (bboxy450) and contributors.
// SPDX-License-Identifier: LicenseRef-bboxy450-Software-License-1.0-Draft
// Project: bboxy450-harness — https://github.com/bboxy450/bboxy450-harness
// License: https://github.com/bboxy450/bboxy450-harness/blob/main/LICENSE
// Credit copied/adapted/translated reuse accurately; independent inspiration credit requested.
// Policy: https://github.com/bboxy450/bboxy450-harness/blob/main/ATTRIBUTION.md

mod support;
use bboxy450_harness::{
    frontends::gui::{bridge::Bridge, model::TurnState},
    protocol::*,
};
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
#[derive(Default)]
struct Wake(AtomicUsize);
impl bbt_rt::Waker for Wake {
    fn wake(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

// The UI thread registration lasts for the process, just as it does in the app.
fn in_private_ui_process(case: &str) -> bool {
    const CASE: &str = "BBOXY_GUI_BRIDGE_TEST_CASE";
    if std::env::var(CASE).as_deref() == Ok(case) {
        return true;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", case, "--nocapture"])
        .env(CASE, case)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.lines().any(|line| line == "running 1 test"),
        "{case} in private UI process exited {}\n{stdout}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    false
}

async fn wait(bridge: &mut Bridge, predicate: impl Fn(&Bridge) -> bool) {
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            bridge.drain(Duration::from_micros(300));
            if predicate(bridge) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("GUI wait timed out: {:?}", bridge.state.transcript));
}
#[tokio::test]
async fn standalone_start_resolves_profile_and_missing_profile_keeps_notice() {
    use bboxy450_harness::{
        engine::Config,
        policy::Policy,
        provider::{FailedProvider, ProviderError, profile::Unattended},
        redact::Set,
    };
    for configured in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let profiles = temp.path().join("profiles");
        std::fs::create_dir(&profiles).unwrap();
        if configured {
            std::fs::write(
                profiles.join("own-profile.md"),
                "---\nname: own-profile\nmodel: fixture-model\nendpoint: http://127.0.0.1:1/v1/chat/completions\napi_key: '!printf fixture-token'\n---\n",
            )
            .unwrap();
        }
        let mut meta = support::meta(temp.path().into());
        meta.profile = Some("own-profile".into());
        let mut bridge = Bridge::new(Arc::new(Wake::default()));
        bridge.create(Config {
            meta,
            profiles,
            sessions: temp.path().join("sessions"),
            provider: Arc::new(FailedProvider(ProviderError::new(
                ErrorClass::Config,
                "profile not loaded",
            ))),
            model: "unconfigured".into(),
            profile_error: Some("profile not loaded".into()),
            policy: Policy::new(Unattended::Deny),
            redactor: Set::default(),
            max_rounds: 50,
        });
        wait(&mut bridge, |b| {
            b.state.ready
                && if configured {
                    b.state.transcript.profile
                        == Some(("own-profile".into(), "fixture-model".into()))
                } else {
                    b.state.transcript.items.values().any(|row| {
                        matches!(&row.body, Item::Notice { text, .. } if text == "profile could not be resolved")
                    })
                }
        })
        .await;
        assert!(bridge.state.error.is_none());
        bridge.send(Op::Close).unwrap();
        wait(&mut bridge, |b| b.state.transcript.closed).await;
        tokio::time::timeout(Duration::from_secs(8), bridge.detach().unwrap())
            .await
            .unwrap()
            .unwrap();
    }
}
#[tokio::test]
async fn background_subscription_and_detach_preserves_run() {
    let mut provider =
        bboxy450_harness::provider::ScriptedProvider::new(vec![support::sse("text")]);
    provider.delay = Duration::from_millis(5);
    let s = support::with_provider(Arc::new(provider), true).await;
    let mut observer = support::subscribe(&s.gateway, false);
    let wake = Arc::new(Wake::default());
    let mut bridge = Bridge::new(wake.clone());
    bridge.attach(s.gateway.clone());
    wait(&mut bridge, |b| b.state.ready).await;
    bridge
        .send(Op::UserTurn {
            blocks: vec![InputBlock::Text {
                text: "hello".into(),
            }],
            mode: TurnMode::Queue,
        })
        .unwrap();
    wait(&mut bridge, |b| {
        b.state
            .transcript
            .turns
            .values()
            .any(|s| matches!(s, TurnState::Running))
    })
    .await;
    let detached = bridge.detach().unwrap();
    let events = support::end(&mut observer).await;
    assert!(events.iter().any(|e| matches!(
        e.event,
        Event::TurnEnded {
            reason: StopReason::EndTurn,
            ..
        }
    )));
    assert!(
        !events
            .iter()
            .any(|e| matches!(e.event, Event::SessionClosed))
    );
    tokio::time::timeout(Duration::from_secs(8), detached)
        .await
        .unwrap()
        .unwrap();
    assert!(wake.0.load(Ordering::Relaxed) > 0);
    support::close(s).await;
}

#[cfg(feature = "test-fixtures")]
#[tokio::test]
async fn unix_and_inproc_views_equal_every_ir_v1_fixture() {
    use bboxy450_harness::gateway::{InProc, unix::UnixServer};
    let mut fixtures = std::fs::read_dir("tests/fixtures/ir-v1")
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|s| s == "jsonl"))
        .collect::<Vec<_>>();
    fixtures.sort();
    let lock: serde_json::Value =
        serde_json::from_str(include_str!("../verification/protocol-v1.lock.json")).unwrap();
    let mut locked = lock["corpus"]
        .as_object()
        .unwrap()
        .keys()
        .map(std::path::PathBuf::from)
        .collect::<Vec<_>>();
    locked.sort();
    assert_eq!(
        fixtures, locked,
        "every locked IR v1 fixture must be covered"
    );
    for path in fixtures {
        let events = std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str::<Envelope>(l).unwrap())
            .collect::<Vec<_>>();
        laws::check_transcript(&events).unwrap();
        let Event::SessionStarted { meta } = &events[0].event else {
            panic!("fixture has no session");
        };
        let (gateway, publish) = InProc::fixture(meta.clone(), events[0].epoch);
        let own = tempfile::tempdir_in("/tmp").unwrap();
        let socket = own.path().join(format!("{}.sock", meta.session));
        let server = UnixServer::bind(socket.clone(), gateway.clone())
            .await
            .unwrap();
        let mut local = Bridge::new(Arc::new(Wake::default()));
        let mut unix = Bridge::new(Arc::new(Wake::default()));
        local.attach(gateway);
        unix.connect(socket, None);
        wait(&mut local, |b| b.state.ready).await;
        wait(&mut unix, |b| b.state.ready).await;
        for event in &events {
            publish(event.clone());
        }
        let expected = bboxy450_harness::frontends::gui::bridge::read_replay(path.clone())
            .await
            .unwrap();
        for bridge in [&mut local, &mut unix] {
            wait(bridge, |b| {
                *b.state.transcript == expected
                    && (expected.closed || b.state.ready && b.state.error.is_none())
            })
            .await;
            assert!(
                bridge.state.error.is_none(),
                "{}: {:?}",
                path.display(),
                bridge.state.error
            );
            assert_eq!(bridge.state.transcript.duplicate_durable, 0);
        }
        #[cfg(feature = "embedded")]
        {
            use bboxy450_harness::frontends::gui::view::{HarnessView, layout_text};
            let mut local_view = HarnessView::default();
            let mut unix_view = HarnessView::default();
            let a = local_view.render(&local.state, [1120., 16000.]).unwrap();
            let b = unix_view.render(&unix.state, [1120., 16000.]).unwrap();
            assert_eq!(
                layout_text(a.layout.as_ref().unwrap()),
                layout_text(b.layout.as_ref().unwrap()),
                "{}",
                path.display()
            );
        }
        local.detach().unwrap().await.unwrap();
        unix.detach().unwrap().await.unwrap();
        server.close().await.unwrap();
    }
}

#[tokio::test]
async fn unix_bridge_dispatches_off_thread_and_detach_keeps_its_turn() {
    use bboxy450_harness::{frontends::gui::bridge::Submission, gateway::unix::UnixServer};
    if !in_private_ui_process("unix_bridge_dispatches_off_thread_and_detach_keeps_its_turn") {
        return;
    }
    let mut provider =
        bboxy450_harness::provider::ScriptedProvider::new(vec![support::sse("text")]);
    provider.delay = Duration::from_millis(5);
    let s = support::with_provider(Arc::new(provider), true).await;
    let own = tempfile::tempdir_in("/tmp").unwrap();
    let socket = own.path().join(format!("{}.sock", s.gateway.session()));
    let server = UnixServer::bind(socket.clone(), s.gateway.clone())
        .await
        .unwrap();
    let mut observer = support::subscribe(&s.gateway, false);
    let mut bridge = Bridge::new(Arc::new(Wake::default()));
    bbt_rt::register_ui_thread();
    bridge.connect(socket.clone(), None);
    wait(&mut bridge, |b| b.state.ready).await;
    let sent = bridge
        .send(Op::UserTurn {
            blocks: vec![InputBlock::Text {
                text: "socket turn".into(),
            }],
            mode: TurnMode::Queue,
        })
        .unwrap();
    let Submission::Pending { op_id } = sent else {
        panic!("local scheduling must never claim a server Ack");
    };
    wait(&mut bridge, |b| {
        b.state
            .transcript
            .turns
            .values()
            .any(|t| matches!(t, TurnState::Running))
    })
    .await;
    let detached = bridge.detach().unwrap();
    let events = support::end(&mut observer).await;
    assert_eq!(
        events
            .iter()
            .filter(|e| e.cause == Some(op_id) && matches!(e.event, Event::TurnQueued { .. }))
            .count(),
        1
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e.event, Event::SessionClosed))
    );
    tokio::time::timeout(Duration::from_secs(8), detached)
        .await
        .unwrap()
        .unwrap();
    assert!(
        socket.exists(),
        "view detach must not unlink the session socket"
    );
    support::close(s).await;
    tokio::time::timeout(Duration::from_secs(3), async {
        while socket.exists() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
    server.close().await.unwrap();
}

#[tokio::test]
async fn unix_bridge_unavailable_connect_is_cancelled_without_ui_io() {
    let own = tempfile::tempdir_in("/tmp").unwrap();
    let mut bridge = Bridge::new(Arc::new(Wake::default()));
    bridge.connect(own.path().join(format!("{}.sock", SessionId::new())), None);
    wait(&mut bridge, |b| b.state.error.is_some()).await;
    assert_eq!(
        bridge.state.error.as_deref(),
        Some("Subscription unavailable: connection unavailable; reconnecting")
    );
    assert!(!bridge.state.ready);
    assert!(matches!(
        bridge.send(Op::Interrupt { turn: None }),
        Err(bboxy450_harness::gateway::Refused::Closed)
    ));
    tokio::time::timeout(Duration::from_secs(1), bridge.detach().unwrap())
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn unix_bridge_recovers_after_stalled_hello_without_sending_work() {
    use bboxy450_harness::gateway::unix::UnixServer;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
    let own = tempfile::tempdir_in("/tmp").unwrap();
    let socket = own.path().join("stalled.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let stalled = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        let request: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert!(request.get("subscribe").is_some());
        assert!(request.get("op").is_none());
        // Never send Hello. The client must close this attempt at its deadline,
        // without transmitting a user operation or retaining a stalled IO owner.
        let mut rest = Vec::new();
        tokio::time::timeout(Duration::from_secs(7), reader.read_to_end(&mut rest))
            .await
            .expect("stalled subscription was not cancelled")
            .unwrap();
        assert!(rest.is_empty(), "subscription retry sent work before Hello");
    });
    let mut bridge = Bridge::new(Arc::new(Wake::default()));
    bridge.connect(socket.clone(), None);
    wait(&mut bridge, |b| b.state.error.is_some()).await;
    assert_eq!(
        bridge.state.error.as_deref(),
        Some("Subscription unavailable: subscription handshake timed out; reconnecting")
    );
    assert!(!bridge.state.ready);
    stalled.await.unwrap();
    std::fs::remove_file(&socket).unwrap();
    let s = support::session(vec![], true).await;
    let server = UnixServer::bind(socket, s.gateway.clone()).await.unwrap();
    wait(&mut bridge, |b| b.state.ready).await;
    assert!(bridge.state.error.is_none());
    assert_eq!(bridge.state.transcript.session, Some(s.gateway.session()));
    assert!(bridge.state.transcript.turns.is_empty());
    bridge.detach().unwrap().await.unwrap();
    support::close(s).await;
    server.close().await.unwrap();
}
#[cfg(feature = "embedded")]
#[tokio::test]
async fn rendered_approval_actions_use_control_lane() {
    for remote in [false, true] {
        for decision in [
            ApprovalDecision::Allow,
            ApprovalDecision::AllowAlways,
            ApprovalDecision::Deny { reason: None },
        ] {
            let s = support::session(vec![support::sse("edit"), support::sse("text")], false).await;
            let mut observer = support::subscribe(&s.gateway, false);
            let mut bridge = Bridge::new(Arc::new(Wake::default()));
            let own = tempfile::tempdir_in("/tmp").unwrap();
            let server = if remote {
                let socket = own.path().join(format!("{}.sock", s.gateway.session()));
                let server = bboxy450_harness::gateway::unix::UnixServer::bind(
                    socket.clone(),
                    s.gateway.clone(),
                )
                .await
                .unwrap();
                bridge.connect(socket, None);
                Some(server)
            } else {
                bridge.attach(s.gateway.clone());
                None
            };
            wait(&mut bridge, |b| b.state.ready).await;
            bridge
                .send(Op::UserTurn {
                    blocks: vec![InputBlock::Text {
                        text: "edit input".into(),
                    }],
                    mode: TurnMode::Queue,
                })
                .unwrap();
            wait(&mut bridge, |b| {
                b.state
                    .transcript
                    .items
                    .values()
                    .any(|r| r.kind == ItemKind::Approval && r.status.is_none())
            })
            .await;
            let id = bridge
                .state
                .transcript
                .items
                .values()
                .find(|r| r.kind == ItemKind::Approval)
                .unwrap()
                .id;
            let mut view = bboxy450_harness::frontends::gui::view::HarnessView::default();
            let frame = view.render(&bridge.state, [1120., 7000.]).unwrap();
            let action = frame
                .actions
                .iter()
                .find_map(|(_, a)| match a {
                    bboxy450_harness::frontends::gui::view::Action::Approval(item, d)
                        if *item == id && d == &decision =>
                    {
                        Some(a.clone())
                    }
                    _ => None,
                })
                .expect("approval decision must be a rendered button");
            view.activate(action, &bridge);
            assert!(view.notice.is_none());
            let events = support::end(&mut observer).await;
            assert!(events.iter().any(|e| matches!(&e.event, Event::ItemCompleted { body: Item::Approval { decision: Some(d), .. }, .. } if d == &decision)));
            let job = bridge.detach().unwrap();
            job.await.unwrap();
            if let Some(server) = server {
                server.close().await.unwrap();
            }
            support::close(s).await;
        }
    }
}

#[tokio::test]
async fn arbitrary_seat_address_reconnects_across_aba_without_retargeting_intent() {
    use bboxy450_harness::gateway::{Refused, unix::UnixServer};
    let own = tempfile::tempdir_in("/tmp").unwrap();
    let socket = own.path().join("host-chosen.sock");
    let mut bridge = Bridge::new(Arc::new(Wake::default()));
    bridge.connect(socket.clone(), None);
    let mut sessions = vec![];
    let mut first_op = None;
    for birth in 0..3 {
        let s = support::session(vec![support::sse("text")], true).await;
        let session = s.gateway.session();
        sessions.push(session);
        let server = UnixServer::bind(socket.clone(), s.gateway.clone())
            .await
            .unwrap();
        wait(&mut bridge, |b| {
            b.state.ready && b.state.transcript.session == Some(session)
        })
        .await;
        assert_eq!(bridge.state.transcript.duplicate_durable, 0);
        if birth == 0 {
            first_op = Some(OpEnvelope {
                v: PROTOCOL,
                session,
                op_id: bboxy450_harness::gateway::unix::UnixClient::message_op_id("one-message"),
                op: Op::UserTurn {
                    blocks: vec![InputBlock::Text { text: "one".into() }],
                    mode: TurnMode::Queue,
                },
            });
        } else {
            assert!(matches!(
                bridge.send_envelope(first_op.clone().unwrap()),
                Err(Refused::UnknownSession)
            ));
        }
        support::close(s).await;
        server.retire().await.unwrap();
        assert!(
            bboxy450_harness::gateway::unix::UnixClient::discover(&socket, None, false, false)
                .await
                .is_err(),
            "the controlled rebind window is unbound"
        );
        wait(&mut bridge, |b| !b.state.ready).await;
    }
    assert_ne!(sessions[0], sessions[2]);
    bridge.detach().unwrap().await.unwrap();
}

#[tokio::test]
async fn message_ids_are_deterministic_and_namespaced() {
    use bboxy450_harness::gateway::unix::UnixClient;
    assert_eq!(
        UnixClient::message_op_id("message-a"),
        UnixClient::message_op_id("message-a")
    );
    assert_ne!(
        UnixClient::message_op_id("message-a"),
        UnixClient::message_op_id("message-b")
    );
    assert_ne!(
        UnixClient::message_op_id(""),
        UnixClient::message_op_id("message-a")
    );
}

#[tokio::test]
async fn seat_alias_refuses_files_symlinks_and_live_owners() {
    use bboxy450_harness::{frontends::seat::bind_alias, gateway::unix::UnixClient};
    let own = tempfile::tempdir_in("/tmp").unwrap();
    let s = support::session(vec![support::sse("text")], true).await;
    let file = own.path().join("file");
    std::fs::write(&file, b"keep").unwrap();
    let link = own.path().join("link");
    std::os::unix::fs::symlink(&file, &link).unwrap();
    for path in [&file, &link] {
        assert!(bind_alias(path, s.gateway.clone()).await.is_err());
    }
    assert_eq!(std::fs::read(&file).unwrap(), b"keep");
    assert!(
        bind_alias(std::path::Path::new("relative.sock"), s.gateway.clone())
            .await
            .is_err()
    );
    let socket = own.path().join("seat.sock");
    let server = bind_alias(&socket, s.gateway.clone()).await.unwrap();
    assert!(bind_alias(&socket, s.gateway.clone()).await.is_err());
    let (client, sub) = UnixClient::discover(&socket, None, false, false)
        .await
        .unwrap();
    assert_eq!(sub.hello().meta.session, s.gateway.session());
    client.close();
    support::close(s).await;
    server.retire().await.unwrap();
}

#[tokio::test]
async fn stale_unknown_dispatch_does_not_hold_detach_on_the_replacement_session() {
    use bboxy450_harness::gateway::unix::UnixServer;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let first = support::session(vec![support::sse("text")], true).await;
    let own = tempfile::tempdir_in("/tmp").unwrap();
    let socket = own.path().join("seat.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let hello = first.gateway.hello();
    let (sent, received) = tokio::sync::oneshot::channel();
    let (release, released) = tokio::sync::oneshot::channel();
    let peer = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut read = tokio::io::BufReader::new(read);
        let mut line = String::new();
        read.read_line(&mut line).await.unwrap();
        let mut bytes = serde_json::to_vec(&hello).unwrap();
        bytes.push(b'\n');
        write.write_all(&bytes).await.unwrap();
        let op = loop {
            line.clear();
            read.read_line(&mut line).await.unwrap();
            let op: OpEnvelope = serde_json::from_str(&line).unwrap();
            if matches!(op.op, Op::QueryInputCapabilities { .. }) {
                // Legacy actor: acknowledgement is not image-intake support.
                let ack = serde_json::json!({"op_id":op.op_id,"ack":{"op_id":op.op_id,"duplicate":false}});
                write
                    .write_all(format!("{ack}\n").as_bytes())
                    .await
                    .unwrap();
                continue;
            }
            break op;
        };
        assert!(matches!(op.op, Op::UserTurn { .. }));
        // Close the session before the deliberately withheld admission reply.
        // The consumer leaves this connection's receive loop while the reply
        // task is still pending, making stale-outcome ordering deterministic.
        let closed = Envelope {
            v: PROTOCOL,
            session: hello.meta.session,
            epoch: hello.epoch,
            seq: Some(Seq(1)),
            at: Seq(1),
            ts_ms: 0,
            cause: None,
            event: Event::SessionClosed,
            raw: None,
            ext: Default::default(),
            native: None,
        };
        write
            .write_all(&closed.wire_bytes().unwrap())
            .await
            .unwrap();
        sent.send(()).unwrap();
        released.await.unwrap();
    });
    let mut bridge = Bridge::new(Arc::new(Wake::default()));
    bridge.connect(socket.clone(), None);
    wait(&mut bridge, |b| b.state.ready).await;
    bridge
        .send(Op::UserTurn {
            blocks: vec![InputBlock::Text {
                text: "old intent".into(),
            }],
            mode: TurnMode::Queue,
        })
        .unwrap();
    received.await.unwrap();
    wait(&mut bridge, |b| b.state.transcript.closed).await;
    release.send(()).unwrap();
    peer.await.unwrap();
    std::fs::remove_file(&socket).unwrap();
    let next = support::session(vec![support::sse("text")], true).await;
    let session = next.gateway.session();
    let server = UnixServer::bind(socket, next.gateway.clone())
        .await
        .unwrap();
    wait(&mut bridge, |b| {
        b.state.ready && b.state.transcript.session == Some(session)
    })
    .await;
    assert!(
        bridge.state.error.is_none(),
        "stale response polluted the new face"
    );
    tokio::time::timeout(Duration::from_secs(1), bridge.detach().unwrap())
        .await
        .unwrap()
        .unwrap();
    support::close(next).await;
    server.retire().await.unwrap();
    support::close(first).await;
}

#[tokio::test]
async fn gui_polish_identical_mid_turn_prompts_become_one_durable_row_each() {
    let mut provider =
        bboxy450_harness::provider::ScriptedProvider::new(vec![support::sse("text"); 3]);
    provider.delay = Duration::from_millis(1);
    let calls = provider.calls.clone();
    let session = support::with_provider(Arc::new(provider), true).await;
    let mut bridge = Bridge::new(Arc::new(Wake::default()));
    bridge.attach(session.gateway.clone());
    wait(&mut bridge, |b| b.state.ready).await;
    bridge
        .send(Op::UserTurn {
            blocks: vec![InputBlock::Text {
                text: "first".into(),
            }],
            mode: TurnMode::Queue,
        })
        .unwrap();
    wait(&mut bridge, |b| {
        b.state
            .transcript
            .turns
            .values()
            .any(|t| matches!(t, TurnState::Running))
    })
    .await;
    for _ in 0..2 {
        bridge
            .send(Op::UserTurn {
                blocks: vec![InputBlock::Text {
                    text: "same prompt".into(),
                }],
                mode: TurnMode::Queue,
            })
            .unwrap();
    }
    bridge.drain(Duration::from_millis(2));
    assert_eq!(
        bridge
            .state
            .pending_prompts
            .values()
            .filter(|p| p.text == "same prompt")
            .count(),
        2
    );
    // Detach is view lifecycle only; the worker retains ownership until these end.
    let worker = bridge.detach().unwrap();
    tokio::time::timeout(Duration::from_secs(10), worker)
        .await
        .unwrap()
        .unwrap();
    let mut reattached = Bridge::new(Arc::new(Wake::default()));
    reattached.attach(session.gateway.clone());
    wait(&mut reattached, |b| {
        b.state.transcript.turns.len() == 3
            && b.state
                .transcript
                .turns
                .values()
                .all(|t| matches!(t, TurnState::Ended { .. }))
    })
    .await;
    assert_eq!(reattached.state.transcript.items.values().filter(|r| matches!(&r.body, Item::UserMessage{blocks} if matches!(&blocks[..], [InputBlock::Text{text}] if text=="same prompt"))).count(),2);
    assert!(reattached.state.pending_prompts.is_empty());
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    reattached.send(Op::Close).unwrap();
    session.task.await.unwrap().unwrap();
}

// A pane whose width keeps changing (or whose preparation keeps hitting its
// budget) is renotified constantly. Under the event loop's `biased` order that
// renotification won over the event stream: the pane froze on a running tool
// while the agent kept working (seen live 2026-11-18). Events must still arrive.
#[cfg(feature = "embedded")]
#[tokio::test]
async fn constant_resizes_do_not_starve_the_event_stream() {
    let mut provider =
        bboxy450_harness::provider::ScriptedProvider::new(vec![support::sse("text")]);
    provider.delay = Duration::from_millis(5);
    let s = support::with_provider(Arc::new(provider), true).await;
    let mut bridge = Bridge::new(Arc::new(Wake::default()));
    bridge.attach(s.gateway.clone());
    wait(&mut bridge, |b| b.state.ready).await;
    bridge
        .send(Op::UserTurn {
            blocks: vec![InputBlock::Text {
                text: "hello".into(),
            }],
            mode: TurnMode::Queue,
        })
        .unwrap();
    let mut width = 600.0_f32;
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            width = if width > 600.0 { 600.0 } else { 601.0 };
            bridge.set_width(width);
            bridge.drain(Duration::from_micros(300));
            if bridge
                .state
                .transcript
                .turns
                .values()
                .any(|t| matches!(t, TurnState::Ended { .. }))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the pane must see the turn end while it is being resized");
    support::close(s).await;
}

// The header says how long a live turn has gone without an event, once that
// matters, so a silent agent or a stalled view is visible instead of a spinner.
#[cfg(feature = "embedded")]
#[test]
fn a_live_turn_shows_how_long_it_has_been_quiet() {
    use bboxy450_harness::frontends::gui::view::quiet_for;
    let t = 1_800_000_000_000_u64;
    assert_eq!(quiet_for(0, t), None, "no event yet says nothing");
    assert_eq!(
        quiet_for(t - 5_000, t),
        None,
        "recent activity says nothing"
    );
    assert_eq!(quiet_for(t - 42_000, t).as_deref(), Some("quiet 42s"));
    assert_eq!(quiet_for(t - 300_000, t).as_deref(), Some("quiet 5m"));
}

// Six panes in one process, as the window holds them: real Unix sockets,
// streaming sessions, constant resizes, and detach/re-attach cycles (seat
// switches). A pane must never stop at a turn its session finished.
#[cfg(feature = "embedded")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_panes_under_resize_and_reattach_see_every_turn_end() {
    use bboxy450_harness::gateway::unix::UnixServer;
    const PANES: usize = 6;
    const TURNS: usize = 12;
    if !in_private_ui_process("many_panes_under_resize_and_reattach_see_every_turn_end") {
        return;
    }
    bbt_rt::register_ui_thread();
    let own = tempfile::tempdir_in("/tmp").unwrap();
    let mut sessions = vec![];
    let mut servers = vec![];
    let mut bridges = vec![];
    for _ in 0..PANES {
        let mut provider = bboxy450_harness::provider::ScriptedProvider::new(
            (0..TURNS).map(|_| support::sse("text")).collect(),
        );
        provider.delay = Duration::from_millis(2);
        let s = support::with_provider(Arc::new(provider), true).await;
        let socket = own.path().join(format!("{}.sock", s.gateway.session()));
        servers.push(
            UnixServer::bind(socket.clone(), s.gateway.clone())
                .await
                .unwrap(),
        );
        let mut bridge = Bridge::new(Arc::new(Wake::default()));
        bridge.connect(socket.clone(), None);
        wait(&mut bridge, |b| b.state.ready).await;
        for n in 0..TURNS {
            bridge
                .send(Op::UserTurn {
                    blocks: vec![InputBlock::Text {
                        text: format!("turn {n}"),
                    }],
                    mode: TurnMode::Queue,
                })
                .unwrap();
        }
        bridges.push((bridge, socket));
        sessions.push(s);
    }
    let ended = |b: &Bridge| {
        b.state
            .transcript
            .turns
            .values()
            .filter(|t| matches!(t, TurnState::Ended { .. }))
            .count()
    };
    let started = std::time::Instant::now();
    let mut pass = 0usize;
    loop {
        pass += 1;
        for (i, (bridge, socket)) in bridges.iter_mut().enumerate() {
            bridge.set_width(600.0 + (pass % 2) as f32);
            bridge.drain(Duration::from_micros(300));
            if pass % 40 == i * 6 % 40 {
                let retained = bridge.retained();
                let _ = bridge.detach();
                let mut next = Bridge::new(Arc::new(Wake::default()));
                next.reattach(socket.clone(), retained);
                *bridge = next;
            }
        }
        if bridges.iter().all(|(b, _)| ended(b) >= TURNS) {
            break;
        }
        if started.elapsed() > Duration::from_secs(40) {
            let state: Vec<_> = bridges
                .iter()
                .map(|(b, _)| (ended(b), b.state.transcript.cursor.0))
                .collect();
            panic!(
                "a pane stopped short of its finished turns: (ended, cursor) per pane {state:?}"
            );
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    for s in sessions {
        support::close(s).await;
    }
    for server in servers {
        server.close().await.unwrap();
    }
}

// Live 2026-11-18: a Codex pane stopped at seq 192 while its session reached
// 2,700; the harness had no connection from the pane, the header showed no
// error, and the 30 s resubscribe never fired: the view's event task had ended
// (a panic, whose output went to the window's /dev/null stderr). A view whose
// task ends without a detach re-attaches from its retained state and sees the
// rest of the turn.
#[cfg(all(feature = "embedded", feature = "test-fixtures"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_view_whose_event_task_dies_reattaches_and_sees_the_turn_end() {
    use bboxy450_harness::gateway::unix::UnixServer;
    if !in_private_ui_process("a_view_whose_event_task_dies_reattaches_and_sees_the_turn_end") {
        return;
    }
    let mut provider =
        bboxy450_harness::provider::ScriptedProvider::new(vec![support::sse("text")]);
    provider.delay = Duration::from_millis(5);
    let s = support::with_provider(Arc::new(provider), true).await;
    let own = tempfile::tempdir_in("/tmp").unwrap();
    let socket = own.path().join(format!("{}.sock", s.gateway.session()));
    let server = UnixServer::bind(socket.clone(), s.gateway.clone())
        .await
        .unwrap();
    bbt_rt::register_ui_thread();
    let mut bridge = Bridge::new(Arc::new(Wake::default()));
    bridge.connect(socket.clone(), None);
    wait(&mut bridge, |b| b.state.ready).await;
    bridge
        .send(Op::UserTurn {
            blocks: vec![InputBlock::Text {
                text: "hello".into(),
            }],
            mode: TurnMode::Queue,
        })
        .unwrap();
    wait(&mut bridge, |b| {
        b.state
            .transcript
            .turns
            .values()
            .any(|t| matches!(t, TurnState::Running))
    })
    .await;
    bridge.abort_view_task();
    wait(&mut bridge, |b| {
        b.state
            .transcript
            .turns
            .values()
            .any(|t| matches!(t, TurnState::Ended { .. }))
    })
    .await;
    support::close(s).await;
    server.close().await.unwrap();
}

// Live 2026-11-18: one code card panicked the frame preparation, the panic
// ended the view's event task, and the pane froze while its agent worked. A
// panicking frame is contained: the header names it and the stream goes on.
#[cfg(all(feature = "embedded", feature = "test-fixtures"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_frame_that_panics_does_not_end_the_view() {
    use bboxy450_harness::frontends::gui::view::PANIC_NEXT_PREPARE;
    use std::sync::atomic::Ordering;
    if !in_private_ui_process("a_frame_that_panics_does_not_end_the_view") {
        return;
    }
    let mut provider =
        bboxy450_harness::provider::ScriptedProvider::new(vec![support::sse("text")]);
    provider.delay = Duration::from_millis(5);
    let s = support::with_provider(Arc::new(provider), true).await;
    bbt_rt::register_ui_thread();
    let mut bridge = Bridge::new(Arc::new(Wake::default()));
    bridge.attach(s.gateway.clone());
    wait(&mut bridge, |b| b.state.ready).await;
    PANIC_NEXT_PREPARE.store(true, Ordering::SeqCst);
    bridge
        .send(Op::UserTurn {
            blocks: vec![InputBlock::Text {
                text: "hello".into(),
            }],
            mode: TurnMode::Queue,
        })
        .unwrap();
    wait(&mut bridge, |b| {
        b.state
            .error
            .as_deref()
            .is_some_and(|e| e.contains("failed to render"))
    })
    .await;
    wait(&mut bridge, |b| {
        b.state
            .transcript
            .turns
            .values()
            .any(|t| matches!(t, TurnState::Ended { .. }))
    })
    .await;
    assert!(!PANIC_NEXT_PREPARE.load(Ordering::SeqCst));
    support::close(s).await;
}
