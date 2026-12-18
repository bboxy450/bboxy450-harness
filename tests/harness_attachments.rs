// Copyright 2026 Boxy (bboxy450) and contributors.
// SPDX-License-Identifier: LicenseRef-bboxy450-Software-License-1.0-Draft
// Project: bboxy450-harness — https://github.com/bboxy450/bboxy450-harness
// License: https://github.com/bboxy450/bboxy450-harness/blob/main/LICENSE
// Credit copied/adapted/translated reuse accurately; independent inspiration credit requested.
// Policy: https://github.com/bboxy450/bboxy450-harness/blob/main/ATTRIBUTION.md
#![cfg(all(feature = "embedded", feature = "acp-agent"))]
mod support;
use base64::Engine as _;
use bboxy450_harness::{
    engine::Config,
    frontends::gui::{
        attachments::{self, Intake},
        bridge::Bridge,
        view::{Action, HarnessView},
    },
    gateway::{Host, InProc, unix::UnixServer},
    policy::Policy,
    protocol::*,
    provider::{ScriptedProvider, profile::Unattended},
    redact::Set,
    store::Blobs,
};
use std::{sync::Arc, time::Duration};
struct Wake;
impl bbt_rt::Waker for Wake {
    fn wake(&self) {}
}
struct Fixture {
    temp: tempfile::TempDir,
    host: Host,
    gateway: InProc,
    server: Option<UnixServer>,
    bridge: Bridge,
    view: HarnessView,
}
fn png() -> Vec<u8> {
    let mut out = vec![];
    {
        let mut encoder = png::Encoder::new(&mut out, 2, 1);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder
            .write_header()
            .unwrap()
            .write_image_data(&[255, 0, 80, 255, 20, 255, 0, 255])
            .unwrap();
    }
    out
}
impl Fixture {
    async fn new(supported: bool, unix: bool) -> Self {
        Self::history(supported, unix, false).await
    }
    async fn history(supported: bool, unix: bool, history: bool) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let profiles = temp.path().join("profiles");
        std::fs::create_dir(&profiles).unwrap();
        let mut command = vec![
            "python3".to_owned(),
            "-I".into(),
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/acp-agent/attachments.py")
                .display()
                .to_string(),
            temp.path().join("calls.jsonl").display().to_string(),
            if supported { "yes" } else { "no" }.into(),
        ];
        if history {
            command.push(
                temp.path()
                    .join("release-history-turn")
                    .display()
                    .to_string(),
            );
        }
        let command = serde_json::to_string(&command).unwrap();
        std::fs::write(
            profiles.join("private.md"),
            format!("---\nname: private\nprovider: acp-agent\nagent:\n  command: {command}\n---\n"),
        )
        .unwrap();
        let host = Host::new(Config {
            meta: support::meta(temp.path().into()),
            profiles: profiles.clone(),
            sessions: temp.path().join("sessions"),
            provider: Arc::new(ScriptedProvider::new(vec![])),
            model: "unused".into(),
            policy: Policy::new(Unattended::Deny),
            redactor: Set::default(),
            max_rounds: 2,
            profile_error: None,
        })
        .with_launch(bboxy450_harness::engine::LaunchOptions {
            append_system_prompt:
                "NAME: private fixture\nROLE: EXECUTOR\nWorkspace: admitted only\nMCP: unchanged"
                    .into(),
            ..Default::default()
        });
        let (gateway, _) = host
            .create(OpEnvelope {
                v: PROTOCOL,
                op_id: OpId::new(),
                session: SessionId::new(),
                op: Op::StartSession {
                    cwd: temp.path().into(),
                    profile: Some("private".into()),
                    fork: None,
                },
            })
            .await
            .unwrap();
        let mut bridge = Bridge::new(Arc::new(Wake));
        let server = if unix {
            let socket = temp.path().join("private.sock");
            let server = UnixServer::bind(socket.clone(), gateway.clone())
                .await
                .unwrap();
            bridge.connect_with_profiles(socket, None, Some(profiles));
            Some(server)
        } else {
            bridge.attach_with_blobs(
                gateway.clone(),
                Blobs {
                    dir: temp
                        .path()
                        .join("sessions")
                        .join(gateway.session().to_string())
                        .join("blobs"),
                    redactor: Set::default(),
                },
            );
            None
        };
        let mut f = Self {
            temp,
            host,
            gateway,
            server,
            bridge,
            view: HarnessView::default(),
        };
        f.wait(|f| f.bridge.state.ready && f.bridge.image_intake_available())
            .await;
        f
    }
    fn tick(&mut self) {
        self.bridge.drain(Duration::from_millis(10));
        self.view.update_inputs(&self.bridge);
        self.view.render(&self.bridge.state, [900., 800.]).unwrap();
    }
    async fn wait(&mut self, check: impl Fn(&Self) -> bool) {
        tokio::time::timeout(Duration::from_secs(10),async {loop {self.tick();if check(self){break;}tokio::time::sleep(Duration::from_millis(3)).await;}}).await.unwrap_or_else(|_|panic!("wait timed out: notice={:?}, intake={:?}, phase={:?}, pending={:?}, attachments={}, calls={}",self.view.notice,self.view.attachment_status(),self.bridge.state.transcript.phase,self.bridge.state.pending_prompts,self.view.attachment_count(),self.calls().len()));
    }
    fn calls(&self) -> Vec<serde_json::Value> {
        std::fs::read_to_string(self.temp.path().join("calls.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect()
    }
    fn send(&mut self) {
        self.view.activate(Action::Send, &self.bridge);
    }
    async fn close(mut self) {
        let _ = self.bridge.send(Op::Close);
        self.wait(|f| f.bridge.state.transcript.closed).await;
        if let Some(task) = self.bridge.detach() {
            tokio::time::timeout(Duration::from_secs(5), task)
                .await
                .unwrap()
                .unwrap();
        }
        if let Some(server) = self.server {
            server.close().await.unwrap();
        }
        self.host.close_all().await;
    }
}
#[tokio::test]
async fn attachment_bytes_files_queue_and_preview_use_real_bridge_and_acp_once() {
    for unix in [false, true] {
        let mut f = Fixture::new(true, unix).await;
        let previous = f.bridge.state.transcript.items.len();
        f.view
            .edit(bbt_ui::text_edit::Command::Insert("first".into()));
        f.send();
        f.wait(|f| f.calls().iter().any(|c| c["method"] == "session/prompt"))
            .await;
        assert!(f.bridge.state.transcript.items.len() >= previous);
        let bytes = png();
        f.view.intake(Intake::Png(bytes.clone()), &f.bridge);
        f.wait(|f| f.view.attachment_count() == 1).await;
        assert_eq!(
            f.view.attachment_images()[0].rgba,
            [255, 0, 80, 255, 20, 255, 0, 255]
        );
        std::fs::create_dir(f.temp.path().join("dir space")).unwrap();
        std::fs::write(
            f.temp.path().join("dir space/界 file.txt"),
            "REAL FILE CONTENT 界\n",
        )
        .unwrap();
        f.view
            .edit(bbt_ui::text_edit::Command::Insert(" @dir".into()));
        f.wait(|f| f.view.completion_open()).await;
        // Keyboard selection of a directory must never send the prompt.
        assert!(f.view.run_completion(&f.bridge));
        f.wait(|f| f.view.completion_open() && f.view.composer.view.text.contains("@dir space/"))
            .await;
        // Mouse selection of a Unicode/space filename shares the same completion path.
        let action = f
            .view
            .frame
            .actions
            .iter()
            .find_map(|(_, a)| match a {
                Action::Complete(_, s) if s.ends_with("界 file.txt") => Some(a.clone()),
                _ => None,
            })
            .unwrap();
        f.view.activate(action, &f.bridge);
        f.wait(|f| f.view.attachment_count() == 2).await;
        assert_eq!(
            f.calls()
                .iter()
                .filter(|c| c["method"] == "session/prompt")
                .count(),
            1
        );
        f.send();
        f.send(); // a repeated gesture cannot duplicate the in-flight draft
        assert_eq!(
            f.view.pending_attachment_count(),
            2,
            "custody retained until durable message"
        );
        f.wait(|f| {
            f.bridge.state.pending_prompts.values().any(|p| {
                p.blocks
                    .iter()
                    .any(|b| matches!(b, InputBlock::Resource { .. }))
            })
        })
        .await;
        f.wait(|f| {
            f.calls()
                .iter()
                .filter(|c| c["method"] == "session/prompt")
                .count()
                == 2
                && f.view.pending_attachment_count() == 0
        })
        .await;
        let calls = f.calls();
        let prompts: Vec<_> = calls
            .iter()
            .filter(|c| c["method"] == "session/prompt")
            .collect();
        assert_eq!(prompts.len(), 2);
        assert!(
            prompts[0]["params"]["prompt"][0]["text"]
                .as_str()
                .unwrap()
                .contains("ROLE: EXECUTOR")
        );
        let blocks = prompts[1]["params"]["prompt"].as_array().unwrap();
        let image = blocks.iter().find(|b| b["type"] == "image").unwrap();
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(image["data"].as_str().unwrap())
                .unwrap(),
            bytes
        );
        assert!(blocks.iter().any(|b| {
            b["text"]
                .as_str()
                .is_some_and(|s| s.contains("REAL FILE CONTENT 界"))
        }));
        assert!(!blocks.iter().any(|b| {
            b["text"]
                .as_str()
                .is_some_and(|s| s.contains("Launcher context for this session"))
        }));
        let blob = f
            .bridge
            .state
            .transcript
            .items
            .values()
            .find_map(|r| match &r.body {
                Item::UserMessage { blocks } => blocks.iter().find_map(|b| match b {
                    InputBlock::Image { blob } => Some(blob.clone()),
                    _ => None,
                }),
                _ => None,
            })
            .unwrap();
        let stored = Blobs {
            dir: f
                .temp
                .path()
                .join("sessions")
                .join(f.gateway.session().to_string())
                .join("blobs"),
            redactor: Set::default(),
        };
        assert_eq!(stored.get(&blob).await.unwrap(), bytes);
        f.view.intake(Intake::Png(png()), &f.bridge);
        f.wait(|f| f.view.attachment_count() == 1).await;
        f.view.activate(Action::RemoveAttachment(0), &f.bridge);
        assert_eq!(f.view.attachment_count(), 0);
        assert!(f.view.attachment_images().is_empty());
        f.close().await;
    }
}
#[tokio::test]
async fn unsupported_images_and_missing_files_are_honest_and_retain_draft() {
    let mut f = Fixture::new(false, true).await;
    f.view.intake(Intake::Png(png()), &f.bridge);
    f.wait(|f| f.view.attachment_count() == 1).await;
    f.send();
    f.wait(|f| {
        f.bridge
            .state
            .pending_prompts
            .values()
            .any(|p| p.status.starts_with("Rejected") || p.status.starts_with("Ended"))
    })
    .await;
    assert_eq!(f.view.attachment_count(), 1);
    assert!(!f.view.composer.view.text.is_empty());
    assert!(!f.calls().iter().any(|c| c["method"] == "session/prompt"));
    f.view.activate(Action::RemoveAttachment(0), &f.bridge);
    f.view.intake(
        Intake::Files(vec![f.temp.path().join("missing.txt")]),
        &f.bridge,
    );
    f.wait(|f| {
        f.view
            .attachment_status()
            .is_some_and(|s| s.contains("unavailable"))
    })
    .await;
    assert_eq!(f.view.attachment_count(), 0);
    assert!(attachments::candidates(f.temp.path(), "../").is_err());
    std::fs::write(f.temp.path().join(".env"), "PRIVATE").unwrap();
    assert!(attachments::read_file(f.temp.path(), &f.temp.path().join(".env")).is_err());
    assert!(attachments::image(vec![1, 2, 3], "bad".into()).is_err());
    f.close().await;
}
#[tokio::test]
async fn delayed_intake_and_completion_cannot_cross_draft_or_session_a_b_a() {
    let mut f = Fixture::new(true, false).await;
    let original = f.bridge.state.clone();
    f.view.intake(Intake::Png(png()), &f.bridge);
    f.view
        .edit(bbt_ui::text_edit::Command::Insert("changed".into()));
    tokio::time::sleep(Duration::from_millis(30)).await;
    f.tick();
    assert_eq!(f.view.attachment_count(), 0);
    f.view.edit(bbt_ui::text_edit::Command::Insert(" @".into()));
    // A -> B -> A uses a monotonically new local generation, even if identity text returns.
    let mut other = original.clone();
    let mut t = (*other.transcript).clone();
    t.session = Some(SessionId::new());
    other.transcript = Arc::new(t);
    f.view.render(&other, [900., 800.]).unwrap();
    f.view.render(&original, [900., 800.]).unwrap();
    f.view.edit(bbt_ui::text_edit::Command::SelectAll);
    f.view
        .edit(bbt_ui::text_edit::Command::Insert("current".into()));
    tokio::time::sleep(Duration::from_millis(30)).await;
    f.tick();
    assert!(!f.view.completion_open());
    assert_eq!(f.view.composer.view.text, "current");
    // An admitted image from A cannot be re-aimed after an A -> B -> A view birth.
    f.view.intake(Intake::Png(png()), &f.bridge);
    f.wait(|f| f.view.attachment_count() == 1).await;
    f.view.render(&other, [900., 800.]).unwrap();
    f.view.render(&original, [900., 800.]).unwrap();
    f.send();
    assert!(
        f.view
            .notice
            .as_deref()
            .unwrap()
            .contains("previous session")
    );
    assert!(!f.calls().iter().any(|c| c["method"] == "session/prompt"));
    f.close().await;
}

#[tokio::test]
async fn unavailable_bridge_retains_the_exact_image_draft_without_a_prompt() {
    let mut f = Fixture::new(true, false).await;
    f.view.intake(Intake::Png(png()), &f.bridge);
    f.wait(|f| f.view.attachment_count() == 1).await;
    let original = f.view.composer.view.clone();
    let gateway = f.bridge.state.gateway.take();
    f.send();
    assert_eq!(f.view.composer.view, original);
    assert_eq!(f.view.attachment_count(), 1);
    assert!(
        f.view
            .notice
            .as_deref()
            .is_some_and(|s| s.contains("draft is retained"))
    );
    assert!(!f.calls().iter().any(|c| c["method"] == "session/prompt"));
    f.bridge.state.gateway = gateway;
    f.close().await;
}

#[tokio::test]
async fn concurrent_pastes_and_later_messages_do_not_wait_for_a_busy_turn() {
    let mut f = Fixture::new(true, true).await;
    f.view
        .edit(bbt_ui::text_edit::Command::Insert("hold first".into()));
    f.send();
    f.wait(|f| f.calls().iter().any(|c| c["method"] == "session/prompt"))
        .await;
    f.view.intake(Intake::Png(png()), &f.bridge);
    f.view.intake(Intake::Png(png()), &f.bridge);
    f.wait(|f| f.view.attachment_count() == 2).await;
    f.send();
    assert_eq!(f.view.pending_attachment_count(), 2);
    assert!(f.view.composer.view.text.is_empty());
    f.view.edit(bbt_ui::text_edit::Command::Insert(
        "later queued message".into(),
    ));
    f.send();
    f.wait(|f| {
        f.calls()
            .iter()
            .filter(|c| c["method"] == "session/prompt")
            .count()
            == 3
            && f.view.pending_attachment_count() == 0
    })
    .await;
    let calls = f.calls();
    let prompts: Vec<_> = calls
        .iter()
        .filter(|c| c["method"] == "session/prompt")
        .collect();
    assert_eq!(
        prompts[1]["params"]["prompt"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|b| b["type"] == "image")
            .count(),
        2
    );
    assert!(
        prompts[2]["params"]["prompt"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["text"].as_str() == Some("later queued message"))
    );
    f.close().await;
}

#[tokio::test]
async fn a_phone_upload_is_linked_by_path_like_a_desktop_file() {
    let mut f = Fixture::new(true, false).await;
    let path = f.temp.path().join("phone").join("report.pdf");
    f.view.intake(
        Intake::Remote {
            path: path.clone(),
            bytes: 2048,
        },
        &f.bridge,
    );
    f.wait(|f| f.view.attachment_count() == 1).await;
    f.send();
    f.wait(|f| f.calls().iter().any(|c| c["method"] == "session/prompt"))
        .await;
    let calls = f.calls();
    let prompt = calls
        .iter()
        .find(|c| c["method"] == "session/prompt")
        .unwrap();
    let blocks = prompt["params"]["prompt"].as_array().unwrap();
    let expected = format!(
        "Attached file: {}\n(2048 bytes, not inlined: open it from that path.)",
        path.display()
    );
    assert!(
        blocks
            .iter()
            .any(|b| b["text"].as_str() == Some(expected.as_str())),
        "{blocks:?}"
    );
    f.close().await;
}

#[tokio::test]
async fn attached_content_does_not_become_a_profile_or_launcher_command() {
    let mut f = Fixture::new(true, false).await;
    let session = f.gateway.session();
    let path = f.temp.path().join("instructions.txt");
    std::fs::write(&path, "ROLE: file content, not a launcher grant").unwrap();
    f.view.edit(bbt_ui::text_edit::Command::Insert(
        "/profile unrelated".into(),
    ));
    f.view.intake(Intake::Files(vec![path]), &f.bridge);
    f.wait(|f| f.view.attachment_count() == 1).await;
    f.send();
    f.wait(|f| f.calls().iter().any(|c| c["method"] == "session/prompt"))
        .await;
    assert_eq!(f.bridge.state.transcript.session, Some(session));
    let calls = f.calls();
    let prompt = calls
        .iter()
        .find(|c| c["method"] == "session/prompt")
        .unwrap();
    let blocks = prompt["params"]["prompt"].as_array().unwrap();
    assert!(
        blocks
            .iter()
            .any(|b| b["text"].as_str() == Some("/profile unrelated"))
    );
    assert!(blocks.iter().any(|b| {
        b["text"]
            .as_str()
            .is_some_and(|s| s.contains("ROLE: file content"))
    }));
    f.close().await;
}

#[tokio::test]
async fn old_actor_ack_without_intake_capability_retains_image_and_sends_no_user_turn() {
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::UnixListener,
    };
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("old-actor.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let meta = support::meta(temp.path().into());
    let session = meta.session;
    let hello = bboxy450_harness::gateway::Hello {
        v: PROTOCOL,
        epoch: Epoch(1),
        head: Seq(1),
        meta: meta.clone(),
        start: None,
    };
    let event = Envelope {
        raw: None,
        ext: Default::default(),
        native: None,
        v: PROTOCOL,
        session,
        epoch: Epoch(1),
        seq: Some(Seq(1)),
        at: Seq(1),
        ts_ms: 0,
        cause: None,
        event: Event::SessionStarted { meta },
    };
    let turns = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = turns.clone();
    let recorded = requests.clone();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (r, mut w) = stream.into_split();
        let mut r = BufReader::new(r).lines();
        r.next_line().await.unwrap().unwrap();
        for wire in [
            serde_json::to_string(&hello).unwrap(),
            serde_json::to_string(&event).unwrap(),
        ] {
            w.write_all(format!("{wire}\n").as_bytes()).await.unwrap();
        }
        while let Some(line) = r.next_line().await.unwrap() {
            let op: OpEnvelope = serde_json::from_str(&line).unwrap();
            if matches!(op.op, Op::UserTurn { .. }) {
                seen.fetch_add(1, Ordering::SeqCst);
            }
            recorded.lock().unwrap().push(op.op.clone());
            // An older actor can acknowledge unknown control operations, but
            // cannot emit the new live capability response.
            let ack =
                serde_json::json!({"op_id":op.op_id,"ack":{"op_id":op.op_id,"duplicate":false}});
            if w.write_all(format!("{ack}\n").as_bytes()).await.is_err() {
                break;
            }
        }
    });
    let mut bridge = Bridge::new(Arc::new(Wake));
    bridge.connect_with_profiles(socket, None, Some(temp.path().join("profiles")));
    let mut view = HarnessView::default();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            bridge.drain(Duration::from_millis(10));
            view.update_inputs(&bridge);
            view.render(&bridge.state, [900., 800.]).unwrap();
            if bridge.state.ready && !requests.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(3)).await;
        }
    })
    .await
    .unwrap();
    assert!(matches!(
        requests.lock().unwrap().as_slice(),
        [Op::QueryInputCapabilities { .. }]
    ));
    assert!(!bridge.image_intake_available());
    view.intake(Intake::Png(png()), &bridge);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            bridge.drain(Duration::from_millis(10));
            view.update_inputs(&bridge);
            view.render(&bridge.state, [900., 800.]).unwrap();
            if view.attachment_count() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(3)).await;
        }
    })
    .await
    .unwrap();
    let draft = view.composer.view.clone();
    view.activate(Action::Send, &bridge);
    assert_eq!(view.composer.view, draft);
    assert_eq!(view.attachment_count(), 1);
    assert_eq!(view.pending_attachment_count(), 0);
    assert!(
        view.notice
            .as_deref()
            .is_some_and(|s| s.contains("not advertised image intake"))
    );
    let custody =
        bboxy450_harness::store::intake::ImageCustody::create(&png(), "image/png").unwrap();
    assert!(matches!(
        bridge.send(Op::UserTurn {
            blocks: vec![custody.block.clone()],
            mode: TurnMode::Queue
        }),
        Err(bboxy450_harness::gateway::Refused::Busy)
    ));
    let blobs = Blobs {
        dir: temp.path().join("retained-blobs"),
        redactor: Set::default(),
    };
    let normalized = blobs
        .admit_images(vec![custody.block.clone()])
        .await
        .unwrap();
    let InputBlock::Image { blob } = &normalized[0] else {
        panic!("retained image");
    };
    assert_eq!(blobs.get(blob).await.unwrap(), png());
    bridge.drain(Duration::from_millis(10));
    assert!(bridge.state.pending_prompts.is_empty());
    assert_eq!(
        turns.load(Ordering::SeqCst),
        0,
        "old actor must receive no unsupported UserTurn"
    );
    bridge.request_detach();
    if let Some(task) = bridge.detach() {
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
    }
    drop(bridge);
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn explicit_project_dotfiles_complete_and_send_while_git_and_ignored_bulk_stay_out() {
    let mut f = Fixture::new(true, true).await;
    let status = std::process::Command::new("git")
        .current_dir(f.temp.path())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(["init", "-q", "--template=", "--initial-branch=private"])
        .status()
        .unwrap();
    assert!(status.success());
    std::fs::write(
        f.temp.path().join(".gitignore"),
        "target/\nnode_modules/\ngenerated-*.txt\n.env\n",
    )
    .unwrap();
    std::fs::create_dir_all(f.temp.path().join(".bboxy/tasks")).unwrap();
    std::fs::write(
        f.temp.path().join(".bboxy/tasks/界 task.md"),
        "PROJECT TASK CONTENT",
    )
    .unwrap();
    std::fs::create_dir_all(f.temp.path().join("target")).unwrap();
    std::fs::create_dir_all(f.temp.path().join("node_modules")).unwrap();
    std::fs::write(f.temp.path().join("generated-bulk.txt"), "IGNORED").unwrap();
    let root = attachments::candidates(f.temp.path(), "").unwrap();
    assert!(!root.iter().any(|s| s.contains("target")
        || s.contains("node_modules")
        || s.contains("generated-bulk")));
    let dots = attachments::candidates(f.temp.path(), ".").unwrap();
    assert!(dots.contains(&"@.gitignore".into()) && dots.contains(&"@.bboxy/".into()));
    assert!(!dots.iter().any(|s| s == "@.git/"));
    assert!(attachments::candidates(f.temp.path(), ".git/").is_err());
    assert!(attachments::read_file(f.temp.path(), &f.temp.path().join(".git/config")).is_err());
    assert!(attachments::candidates(f.temp.path(), "target/").is_err());
    f.view
        .edit(bbt_ui::text_edit::Command::Insert("@.gitig".into()));
    f.wait(|f| f.view.completion_open()).await;
    assert!(f.view.run_completion(&f.bridge));
    f.wait(|f| f.view.attachment_count() == 1).await;
    f.view
        .edit(bbt_ui::text_edit::Command::Insert(" @.bboxy/tasks/".into()));
    f.wait(|f| f.view.completion_open()).await;
    assert!(f.view.run_completion(&f.bridge));
    f.wait(|f| f.view.attachment_count() == 2).await;
    f.send();
    f.wait(|f| f.calls().iter().any(|c| c["method"] == "session/prompt"))
        .await;
    let calls = f.calls();
    let prompts: Vec<_> = calls
        .iter()
        .filter(|c| c["method"] == "session/prompt")
        .collect();
    assert_eq!(prompts.len(), 1);
    let blocks = prompts[0]["params"]["prompt"].as_array().unwrap();
    assert!(blocks.iter().any(|b| {
        b["text"]
            .as_str()
            .is_some_and(|s| s.contains("Attached workspace file: .gitignore\ntarget/"))
    }));
    assert!(blocks.iter().any(|b| {
        b["text"]
            .as_str()
            .is_some_and(|s| s.contains("PROJECT TASK CONTENT"))
    }));
    f.close().await;
}

#[tokio::test]
async fn queued_image_file_keeps_real_prior_history_pixels_during_preparation_gap() {
    use bboxy450_harness::frontends::gui::{
        model::TurnState,
        view::{Frame, find},
    };
    use bbt_render::{
        chrome::{ChromeRenderer, materials},
        device::DeviceContext,
    };
    let mut f = Fixture::history(true, true, true).await;
    f.view.edit(bbt_ui::text_edit::Command::Insert(
        "PRIOR-USER-HISTORY".into(),
    ));
    f.send();
    f.wait(|f|f.bridge.state.transcript.turns.values().any(|t|matches!(t,TurnState::Ended {..}))&&f.bridge.state.transcript.items.values().any(|r|matches!(&r.body,Item::AgentMessage {markdown} if markdown.contains("PRIOR-ASSISTANT-HISTORY"))&&r.completed.is_some())).await;
    let prior: Vec<_> = f
        .bridge
        .state
        .transcript
        .items
        .values()
        .filter(|r| {
            matches!(r.kind, ItemKind::UserMessage | ItemKind::AgentMessage)
                && r.completed.is_some()
        })
        .map(|r| r.id)
        .collect();
    assert_eq!(prior.len(), 2);
    f.view.edit(bbt_ui::text_edit::Command::Insert(
        "ACTIVE SECOND TURN".into(),
    ));
    f.send();
    f.wait(|f|f.calls().iter().filter(|c|c["method"]=="session/prompt").count()==2&&f.bridge.state.transcript.items.values().any(|r|matches!(&r.body,Item::AgentMessage {markdown} if markdown.contains("ACTIVE TURN WORKING")))).await;
    fn paints(frame: &Frame) -> Frame {
        Frame {
            list: frame.list.clone(),
            rims: frame.rims.clone(),
            over: frame.over.clone(),
            visible: frame.visible.clone(),
            ..Default::default()
        }
    }
    let before = f.view.render(&f.bridge.state, [900., 1100.]).unwrap();
    assert_eq!(before.max_scroll, 0.);
    let regions: Vec<_> = before
        .visible
        .iter()
        .filter(|(id, _, _)| prior.contains(id))
        .cloned()
        .collect();
    assert_eq!(regions.len(), 2);
    let before = paints(before);
    f.view.edit(bbt_ui::text_edit::Command::Insert(
        "QUEUED IMAGE FILE".into(),
    ));
    f.view.intake(Intake::Png(png()), &f.bridge);
    f.wait(|f| f.view.attachment_count() == 1).await;
    let file = f.temp.path().join("queued file.txt");
    std::fs::write(&file, "FILE-CONTENT-FOR-PIXELS").unwrap();
    f.view.intake(Intake::Files(vec![file]), &f.bridge);
    f.wait(|f| f.view.attachment_count() == 2).await;
    f.send();
    f.wait(|f|f.bridge.state.pending_prompts.values().any(|p|p.blocks.iter().any(|b|matches!(b,InputBlock::Resource {..}))&&p.blocks.iter().any(|b|matches!(b,InputBlock::Text {text} if text.contains("FILE-CONTENT-FOR-PIXELS"))))).await;
    assert_eq!(
        f.calls()
            .iter()
            .filter(|c| c["method"] == "session/prompt")
            .count(),
        2,
        "third turn must still be queued behind the held child"
    );
    let mut gap = f.bridge.state.clone();
    gap.prepared = None;
    gap.transcript = Arc::new((*gap.transcript).clone());
    let after = f.view.render(&gap, [900., 1100.]).unwrap();
    assert_eq!(after.max_scroll, 0.);
    assert!(
        gap.pending_prompts.keys().any(|op| find(
            after.layout.as_ref().unwrap(),
            &format!("pending/{op}")
        )
        .is_some())
    );
    for (id, _, _) in &regions {
        assert!(
            after
                .visible
                .iter()
                .any(|(visible, _, r)| visible == id && r.h > 0.),
            "retained history must remain visible"
        );
    }
    let after = paints(after);
    let device = DeviceContext::new().await.unwrap();
    // Adapted from bboxy450-harness tests/gui_render.rs's native retained-history
    // pixel witness; https://github.com/bboxy450/bboxy450-harness/blob/main/ATTRIBUTION.md
    bboxy450_harness::runtime::blocking(move||{
        let mut renderer=ChromeRenderer::with_context(device,bboxy450_harness::frontends::gui::assets::icons()).unwrap();
        let raster=|renderer:&mut ChromeRenderer,frame:&Frame|materials::render_composed_to_rgba(renderer,materials::Scene {backdrop:materials::Backdrop::DrawList(&frame.list),items:&frame.rims,width:900,height:1100,scale:1.,time_ms:0.,theme:bbt_ui_model::Theme::Dark},&frame.over).unwrap();
        let baseline=raster(&mut renderer,&before);let queued=raster(&mut renderer,&after);
        let own=tempfile::tempdir().unwrap();let directory=std::env::var_os("ATTACHMENTS_CAPTURE_DIR").map(std::path::PathBuf::from).unwrap_or_else(||own.path().to_path_buf());std::fs::create_dir_all(&directory).unwrap();
        for (name,pixels) in [("prior-history-baseline.png",&baseline),("queued-image-file-history.png",&queued)] {
            let mut encoder=png::Encoder::new(std::fs::File::create(directory.join(name)).unwrap(),900,1100);encoder.set_color(png::ColorType::Rgba);encoder.set_depth(png::BitDepth::Eight);encoder.write_header().unwrap().write_image_data(pixels).unwrap();
        }
        for (_,kind,region) in regions {
            let patch=|image:&[u8]|{let mut out=Vec::new();for y in region.y.floor().max(0.)as usize..region.bottom().ceil().min(1100.)as usize {for x in region.x.floor().max(0.)as usize..region.right().ceil().min(900.)as usize {let i=(y*900+x)*4;out.push([image[i],image[i+1],image[i+2],image[i+3]]);}}out};
            let before=patch(&baseline);let after=patch(&queued);
            assert!(before.iter().copied().collect::<std::collections::BTreeSet<_>>().len()>8,"baseline {kind:?} has no rasterized glyph ink");
            assert_eq!(before,after,"prior {kind:?} pixels disappeared or changed while image/file was queued at {region:?}");
        }
    }).await;
    std::fs::write(f.temp.path().join("release-history-turn"), "release").unwrap();
    f.wait(|f| {
        f.calls()
            .iter()
            .filter(|c| c["method"] == "session/prompt")
            .count()
            == 3
            && f.view.pending_attachment_count() == 0
    })
    .await;
    f.close().await;
}
// State: a draft with text, then a pasted image. Safety: the marker lands at
// the caret inside the text; any break in the marker removes it whole and
// detaches the image; the × chip removes the marker from the text too.
#[tokio::test]
async fn image_marker_is_one_thing_with_its_attachment() {
    let mut f = Fixture::new(false, true).await;
    f.view
        .edit(bbt_ui::text_edit::Command::Insert("look at this".into()));
    f.view.intake(Intake::Png(png()), &f.bridge);
    f.wait(|f| f.view.attachment_count() == 1).await;
    assert_eq!(f.view.composer.view.text, "look at this [Image #1]");
    f.view.intake(Intake::Png(png()), &f.bridge);
    f.wait(|f| f.view.attachment_count() == 2).await;
    assert_eq!(
        f.view.composer.view.text,
        "look at this [Image #1] [Image #2]"
    );
    // Backspace over the final `]` of [Image #2]: the whole marker goes, and so does the image.
    f.view
        .edit(bbt_ui::text_edit::Command::Delete { backwards: true });
    assert_eq!(f.view.composer.view.text, "look at this [Image #1] ");
    assert_eq!(f.view.attachment_count(), 1);
    assert_eq!(f.view.composer.view.attach.len(), 1);
    // The chip's × removes the marker from the text as well.
    f.view.activate(Action::RemoveAttachment(0), &f.bridge);
    assert_eq!(f.view.attachment_count(), 0);
    assert!(f.view.composer.view.attach.is_empty());
    assert_eq!(f.view.composer.view.text, "look at this  ");
    // A marker typed by hand without an image is plain text.
    f.view
        .edit(bbt_ui::text_edit::Command::Insert("[Image #9]".into()));
    assert_eq!(f.view.attachment_count(), 0);
    f.close().await;
}
// A file of any format reaches the agent. Outside the workspace it is copied
// into the attachments folder under its own name and the message links the
// copy; inside, a binary or oversized file is linked in place. Small workspace
// text is still inlined, and a credential path is still refused wherever it is.
#[test]
fn any_file_is_saved_and_linked_when_it_is_not_inlined() {
    let workspace = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let saved = tempfile::tempdir().unwrap();
    let text = |a: &attachments::Attachment| match &a.block {
        InputBlock::Text { text } => text.clone(),
        _ => panic!("expected a text block"),
    };
    let linked = |a: &attachments::Attachment| {
        let text = text(a);
        let line = text.lines().next().unwrap().to_owned();
        std::path::PathBuf::from(line.strip_prefix("Attached file: ").expect(&text))
    };
    let binary = [0u8, 159, 146, 150, 0, 7];
    let outside = elsewhere.path().join("report.pdf");
    std::fs::write(&outside, binary).unwrap();
    let first = attachments::read_file_saving(workspace.path(), &outside, saved.path()).unwrap();
    let second = attachments::read_file_saving(workspace.path(), &outside, saved.path()).unwrap();
    let (one, two) = (linked(&first), linked(&second));
    assert!(one.starts_with(saved.path().canonicalize().unwrap()) || one.starts_with(saved.path()));
    assert_eq!(one.file_name().unwrap(), "report.pdf");
    assert_eq!(first.label, "report.pdf");
    assert_eq!(std::fs::read(&one).unwrap(), binary);
    assert_ne!(one, two, "the same name twice never overwrites");
    assert_eq!(std::fs::read(&two).unwrap(), binary);

    let notes = elsewhere.path().join("notes.txt");
    std::fs::write(&notes, "outside text").unwrap();
    let copied =
        linked(&attachments::read_file_saving(workspace.path(), &notes, saved.path()).unwrap());
    assert_eq!(std::fs::read_to_string(copied).unwrap(), "outside text");

    let inside = workspace.path().join("blob.bin");
    std::fs::write(&inside, binary).unwrap();
    let kept = attachments::read_file_saving(workspace.path(), &inside, saved.path()).unwrap();
    assert_eq!(
        linked(&kept),
        inside.canonicalize().unwrap(),
        "linked in place, not copied"
    );
    let large = workspace.path().join("large.log");
    std::fs::write(&large, vec![b'a'; attachments::MAX_FILE_BYTES + 1]).unwrap();
    let kept = attachments::read_file_saving(workspace.path(), &large, saved.path()).unwrap();
    assert_eq!(linked(&kept), large.canonicalize().unwrap());

    std::fs::write(workspace.path().join("small.txt"), "inline me").unwrap();
    let small = attachments::read_file_saving(
        workspace.path(),
        &workspace.path().join("small.txt"),
        saved.path(),
    )
    .unwrap();
    assert_eq!(
        text(&small),
        "Attached workspace file: small.txt\ninline me"
    );

    for private in [workspace.path().join(".env"), elsewhere.path().join(".ssh")] {
        let file = if private.ends_with(".ssh") {
            std::fs::create_dir(&private).unwrap();
            private.join("id")
        } else {
            private
        };
        std::fs::write(&file, "PRIVATE").unwrap();
        assert!(attachments::read_file_saving(workspace.path(), &file, saved.path()).is_err());
    }
    assert_eq!(
        std::fs::read_dir(saved.path()).unwrap().count(),
        3,
        "nothing else was saved"
    );
}
