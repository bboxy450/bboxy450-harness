// Copyright 2026 Boxy (bboxy450) and contributors.
// SPDX-License-Identifier: LicenseRef-bboxy450-Software-License-1.0-Draft
// Project: bboxy450-harness — https://github.com/bboxy450/bboxy450-harness
// License: https://github.com/bboxy450/bboxy450-harness/blob/main/LICENSE
// Credit copied/adapted/translated reuse accurately; independent inspiration credit requested.
// Policy: https://github.com/bboxy450/bboxy450-harness/blob/main/ATTRIBUTION.md
//! The ACP agent backend through the real Host, against a scripted ACP agent
//! (tests/fixtures/acp-agent/fake_agent.py). Every log passes check_authored.
#![cfg(feature = "acp-agent")]
#[path = "support/sse_server.rs"]
mod sse_server;
mod support;
use bboxy450_harness::{
    engine::Config,
    gateway::{Gateway, Host, InProc, Subscribe, Subscription},
    policy::Policy,
    protocol::*,
    provider::{ScriptedProvider, profile::Unattended},
    redact::Set,
};
use std::{sync::Arc, time::Duration};

struct Fake {
    temp: tempfile::TempDir,
    host: Host,
    gateway: InProc,
    session: SessionId,
}
async fn fake(scenario: &str, unattended: Unattended) -> Fake {
    fake_command(scenario, unattended, None).await
}
async fn fake_command(
    scenario: &str,
    unattended: Unattended,
    command: Option<Vec<String>>,
) -> Fake {
    fake_with(scenario, unattended, command, None).await
}
/// `decision` is the machine's `decision-model.json`, written before the session starts.
async fn fake_with(
    scenario: &str,
    unattended: Unattended,
    command: Option<Vec<String>>,
    decision: Option<String>,
) -> Fake {
    fake_in(tempfile::tempdir().unwrap(), scenario, unattended, command, decision, "").await
}
/// `extra` is frontmatter appended to the `fake` profile; `temp` may already hold profiles.
async fn fake_in(
    temp: tempfile::TempDir,
    scenario: &str,
    unattended: Unattended,
    command: Option<Vec<String>>,
    decision: Option<String>,
    extra: &str,
) -> Fake {
    if let Some(decision) = decision {
        std::fs::write(temp.path().join("decision-model.json"), decision).unwrap();
    }
    let profiles = temp.path().join("profiles");
    std::fs::create_dir_all(&profiles).unwrap();
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/acp-agent/fake_agent.py");
    let command = command.unwrap_or_else(|| {
        vec![
            "python3".into(),
            "-I".into(),
            script.display().to_string(),
            scenario.into(),
        ]
    });
    let command = serde_json::to_string(&command).unwrap();
    std::fs::write(
        profiles.join("fake.md"),
        format!(
            "---\nname: fake\nprovider: acp-agent\n{}agent:\n  command: {command}\non_unattended: {}\n{extra}---\n",
            if scenario.starts_with("unrestricted-") { "" } else if scenario=="retry-cancelled-exit" {"model: chosen\npolicy: ask\n"} else { "policy: ask\n" },
            if matches!(unattended, Unattended::Allow) { "allow" } else { "deny" }
        ),
    )
    .unwrap();
    std::fs::write(
        profiles.join("echo.md"),
        format!("---\nname: echo\nprovider: acp-agent\nagent:\n  command: [python3, -I, {}, echo]\n---\n", script.display()),
    )
    .unwrap();
    // The wake witnesses exercise profile yolo independently of unattended deny.
    if matches!(scenario, "wake" | "wake-twice") {
        let path = profiles.join("fake.md");
        let profile = std::fs::read_to_string(&path)
            .unwrap()
            .replace("policy: ask", "policy: yolo");
        std::fs::write(path, profile).unwrap();
    }
    let session = SessionId::new();
    let mut meta = support::meta(temp.path().into());
    meta.session = session;
    let host = Host::new(Config {
        meta,
        sessions: temp.path().join("sessions"),
        profiles,
        provider: Arc::new(ScriptedProvider::new(vec![])),
        model: "scripted".into(),
        policy: Policy::new(Unattended::Deny),
        redactor: Set::default(),
        max_rounds: 2,
        profile_error: None,
    });
    let (gateway, _) = host
        .create(OpEnvelope {
            v: PROTOCOL,
            session,
            op_id: OpId::new(),
            op: Op::StartSession {
                cwd: temp.path().into(),
                profile: Some("fake".into()),
                fork: None,
            },
        })
        .await
        .unwrap();
    Fake {
        temp,
        host,
        gateway,
        session,
    }
}
fn subscribe(g: &InProc, approver: bool) -> Subscription {
    let mut sub = g
        .subscribe(Subscribe {
            session: g.hello().meta.session,
            after: None,
            ephemeral: true,
            tail: None,
            before: None,
        })
        .unwrap();
    sub.set_approver(approver);
    sub
}
async fn next(sub: &mut Subscription) -> Envelope {
    tokio::time::timeout(Duration::from_secs(10), sub.recv())
        .await
        .expect("event timed out")
        .expect("stream closed")
}
async fn until_end(sub: &mut Subscription) -> Vec<Envelope> {
    let mut out = vec![];
    loop {
        let e = next(sub).await;
        let done = matches!(e.event, Event::TurnEnded { .. });
        out.push(e);
        if done {
            return out;
        }
    }
}
/// Close the session; return its durable log, checked against the transcript laws.
async fn close(f: Fake) -> Vec<Envelope> {
    f.gateway.send(support::op(&f.gateway, Op::Close)).unwrap();
    tokio::time::timeout(Duration::from_secs(10), f.host.join())
        .await
        .unwrap()
        .unwrap();
    let path = f
        .temp
        .path()
        .join("sessions")
        .join(format!("{}.jsonl", f.session));
    let log: Vec<Envelope> = std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    bboxy450_harness::protocol::laws::check_authored(&log).unwrap();
    log
}
fn completed(log: &[Envelope]) -> Vec<(ItemStatus, Item)> {
    log.iter()
        .filter_map(|e| match &e.event {
            Event::ItemCompleted { status, body, .. } => Some((status.clone(), body.clone())),
            _ => None,
        })
        .collect()
}
fn ended(log: &[Envelope]) -> Vec<StopReason> {
    log.iter()
        .filter_map(|e| match &e.event {
            Event::TurnEnded { reason, .. } => Some(reason.clone()),
            _ => None,
        })
        .collect()
}

async fn steering_setup(scenario: &str) -> (Fake, Subscription) {
    let f = fake(scenario, Unattended::Allow).await;
    let mut sub = subscribe(&f.gateway, false);
    f.gateway
        .send(support::prompt(&f.gateway, "first"))
        .unwrap();
    loop {
        let event = next(&mut sub).await;
        if matches!(
            &event.event,
            Event::ItemStarted {
                kind: ItemKind::AgentMessage,
                ..
            }
        ) {
            return (f, sub);
        }
    }
}

#[tokio::test]
async fn shell_nudge_reaches_live_agent_once() {
    let (f, mut sub) = steering_setup("steering-shell").await;
    tokio::time::timeout(Duration::from_secs(5), until_end(&mut sub))
        .await
        .unwrap();
    let log = close(f).await;
    assert_eq!(ended(&log), vec![StopReason::EndTurn]);
    assert_eq!(
        completed(&log)
            .iter()
            .filter(|(_, body)| matches!(body, Item::UserMessage { blocks }
        if matches!(&blocks[..], [InputBlock::Text { text }] if text.contains("python_execute"))))
            .count(),
        1
    );
    assert!(completed(&log).iter().any(
        |(_, body)| matches!(body, Item::AgentMessage {markdown} if markdown.contains("STEERED"))
    ));
}

#[tokio::test]
async fn steering_reaches_running_codex_and_claude_without_cancellation() {
    for scenario in ["steering-codex", "steering-claude"] {
        let (f, mut sub) = steering_setup(scenario).await;
        let second = support::prompt(&f.gateway, "second");
        let op = second.op_id;
        f.gateway.send(second).unwrap();
        let events = tokio::time::timeout(Duration::from_secs(2), until_end(&mut sub))
            .await
            .unwrap();
        assert!(
            !events
                .iter()
                .any(|e| matches!(e.event, Event::TurnQueued { .. }))
        );
        let log = close(f).await;
        assert_eq!(ended(&log), vec![StopReason::EndTurn]);
        assert!(log.iter().any(|e| e.cause == Some(op) && matches!(&e.event, Event::ItemCompleted { body: Item::UserMessage { blocks }, .. } if matches!(&blocks[..], [InputBlock::Text { text }] if text == "second"))));
        assert!(completed(&log).iter().any(|(_, body)| matches!(body, Item::AgentMessage { markdown } if markdown.contains("STEERED"))));
    }
}

#[tokio::test]
async fn steering_falls_back_only_when_input_is_explicitly_unconsumed() {
    for scenario in ["steering-idle", "steering-missing"] {
        let (f, mut sub) = steering_setup(scenario).await;
        f.gateway
            .send(support::prompt(&f.gateway, "second"))
            .unwrap();
        until_end(&mut sub).await;
        until_end(&mut sub).await;
        let log = close(f).await;
        // An agent that turns out not to steer has its turn interrupted for the
        // input (ACPTURN_004); one that has no running turn just gets the prompt.
        let first = if scenario == "steering-missing" {
            StopReason::Interrupted
        } else {
            StopReason::EndTurn
        };
        assert_eq!(ended(&log), vec![first, StopReason::EndTurn]);
        assert_eq!(completed(&log).iter().filter(|(_, body)| matches!(body, Item::UserMessage { blocks } if matches!(&blocks[..], [InputBlock::Text { text }] if text == "second"))).count(), 1);
        assert!(completed(&log).iter().any(|(_, body)| matches!(body, Item::AgentMessage { markdown } if markdown.contains("normal fallback delivered"))));
    }
}

#[tokio::test]
async fn steering_unknown_outcome_is_retained_without_replay() {
    let (f, mut sub) = steering_setup("steering-unknown").await;
    f.gateway
        .send(support::prompt(&f.gateway, "second"))
        .unwrap();
    until_end(&mut sub).await;
    let log = close(f).await;
    assert_eq!(ended(&log), vec![StopReason::EndTurn]);
    assert_eq!(
        completed(&log)
            .iter()
            .filter(|(_, body)| matches!(body, Item::UserMessage { .. }))
            .count(),
        1
    );
    assert!(completed(&log).iter().any(|(_, body)| matches!(body, Item::Notice { text, .. } if text.starts_with("Steering delivery unknown"))));
    assert!(log.iter().any(|e| {
        e.ext
            .get("acp")
            .and_then(|v| v.pointer("/steering/input/0/text"))
            .is_some_and(|v| v == "second")
    }));
}

#[test]
fn bare_agent_uses_login_shell_path_and_cached_fallback() {
    const CHILD: &str = "HARNESS_PATH_WITNESS";
    if let Ok(case) = std::env::var(CHILD) {
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/acp-agent/fake_agent.py");
            let program = if case == "absolute" {
                std::env::var("WITNESS_AGENT").unwrap()
            } else {
                "fixture-agent".into()
            };
            let command = vec![
                program,
                "-I".into(),
                script.display().to_string(),
                "text".into(),
            ];
            let a = fake_command("text", Unattended::Deny, Some(command.clone())).await;
            let b = fake_command("text", Unattended::Deny, Some(command)).await;
            let mut sa = subscribe(&a.gateway, false);
            let mut sb = subscribe(&b.gateway, false);
            a.gateway.send(support::prompt(&a.gateway, "hi")).unwrap();
            b.gateway.send(support::prompt(&b.gateway, "hi")).unwrap();
            tokio::join!(until_end(&mut sa), until_end(&mut sb));
            for log in [close(a).await, close(b).await] {
                assert_eq!(ended(&log), vec![StopReason::EndTurn], "{log:?}");
                assert!(completed(&log).iter().any(|(_, body)| matches!(body,
                    Item::AgentMessage { markdown } if markdown == "Hello from the fake agent.")));
            }
        });
        return;
    }
    use std::os::unix::fs::PermissionsExt;
    let python = std::process::Command::new("python3")
        .args(["-I", "-c", "import sys; print(sys.executable)"])
        .output()
        .unwrap();
    assert!(python.status.success());
    let python = String::from_utf8(python.stdout).unwrap();
    for case in ["login", "missing", "failed", "empty", "timeout", "absolute"] {
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let bin = home.path().join(if case == "login" || case == "absolute" {
            "login bin"
        } else if case == "empty" {
            ".cargo/bin"
        } else {
            ".local/bin"
        });
        std::fs::create_dir_all(&bin).unwrap();
        let agent = bin.join("fixture-agent");
        let interpreter = if case == "absolute" {
            python.trim()
        } else {
            "path-python"
        };
        std::fs::write(&agent, format!("#!/bin/sh\nprintf '%s\\n' \"$PATH\" >> \"$HOME/child-path\"\nexec {interpreter} \"$@\"\n")).unwrap();
        std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink(python.trim(), bin.join("path-python")).unwrap();
        let shell = home.path().join("login-shell");
        let path = format!("{}:/usr/bin:/bin", bin.display());
        if case != "missing" {
            let body = match case {
                "failed" => "exit 7\n",
                "empty" => "exit 0\n",
                "timeout" => "echo $$ > \"$HOME/shell-pid\"\nexec /bin/sleep 30\n",
                _ => "printf 'startup banner\\n%s' \"$WITNESS_LOGIN_PATH\"\n",
            };
            std::fs::write(&shell, format!("#!/bin/sh\n[ \"$1\" = -ilc ] && [ \"$2\" = 'printf %s \"$PATH\"' ] || exit 19\nprintf 'probe\\n' >> \"$HOME/probes\"\n{body}")).unwrap();
            std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        // Two sessions race the once-only probe in a fresh process. No test
        // changes the parent process's environment or consults its real shell.
        let started = std::time::Instant::now();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "bare_agent_uses_login_shell_path_and_cached_fallback",
                "--nocapture",
            ])
            .env_clear()
            .env(CHILD, case)
            .env("HOME", home.path())
            .env("PATH", "/usr/bin:/bin")
            .env("SHELL", &shell)
            .env("WITNESS_LOGIN_PATH", &path)
            .env("WITNESS_AGENT", &agent)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{case}: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{case}: shell deadline did not bound startup"
        );
        let probes = std::fs::read_to_string(home.path().join("probes")).unwrap_or_default();
        assert_eq!(
            probes.lines().count(),
            usize::from(!["missing", "absolute"].contains(&case)),
            "{case}: probe was not cached"
        );
        let child_path = std::fs::read_to_string(home.path().join("child-path")).unwrap();
        assert_eq!(child_path.lines().count(), 2);
        for child_path in child_path.lines() {
            if case == "absolute" {
                assert_eq!(child_path, "/usr/bin:/bin");
            } else if case == "login" {
                assert_eq!(child_path, path);
            } else {
                for dir in [
                    "/opt/homebrew/bin".into(),
                    "/usr/local/bin".into(),
                    home.path().join(".local/bin"),
                    home.path().join(".cargo/bin"),
                ] {
                    assert!(
                        std::env::split_paths(child_path).any(|p| p == dir),
                        "{case}: missing {}",
                        dir.display()
                    );
                }
            }
        }
        if case == "timeout" {
            let pid: i32 = std::fs::read_to_string(home.path().join("shell-pid"))
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            assert_eq!(
                unsafe { libc::kill(pid, 0) },
                -1,
                "timed-out shell survived"
            );
        }
    }
}

#[tokio::test]
async fn a_text_turn_maps_thought_message_and_plan_and_ends_once() {
    let f = fake("text", Unattended::Deny).await;
    let mut sub = subscribe(&f.gateway, false);
    f.gateway.send(support::prompt(&f.gateway, "hi")).unwrap();
    let live = until_end(&mut sub).await;
    // a turn this short completes before the 50 ms delta flush; live streaming is witnessed by the cancel test
    let _ = live;
    let log = close(f).await;
    let items = completed(&log);
    assert!(items.iter().any(
        |(_, b)| matches!(b, Item::Reasoning { summary, .. } if summary == "Thinking about it.")
    ));
    assert!(items.iter().any(|(_, b)| matches!(b, Item::AgentMessage { markdown } if markdown == "Hello from the fake agent.")));
    assert!(items.iter().any(|(_, b)| matches!(b, Item::Plan { entries } if entries.len() == 1 && entries[0].text == "say hello")));
    // Metadata updates are kept by the agent, not shown as notices. The
    // built-in Python MCP service reports its own normal startup separately.
    assert!(
        !items.iter().any(|(_, body)| match body {
            Item::Notice {
                level: Level::Info,
                text,
            } if matches!(
                text.as_str(),
                "mcp bboxy_python: starting" | "mcp bboxy_python: ready"
            ) =>
                false,
            Item::Notice { .. } => true,
            _ => false,
        }),
        "unexpected notices: {items:?}"
    );
    assert_eq!(ended(&log), vec![StopReason::EndTurn]);
    assert!(log.iter().any(|e| matches!(&e.event, Event::ProfileChanged { model, .. } if model.starts_with("acp:python3"))));
}

#[tokio::test]
async fn a_face_approves_a_permission_and_unsupported_requests_get_32601() {
    let f = fake("tool", Unattended::Deny).await;
    let mut sub = subscribe(&f.gateway, true);
    f.gateway
        .send(support::prompt(&f.gateway, "run ls"))
        .unwrap();
    // answer the approval as a face would
    loop {
        let e = next(&mut sub).await;
        if let Event::ItemSnapshot {
            item,
            partial: Item::Approval { options, .. },
        } = &e.event
        {
            assert_eq!(
                options,
                &vec![
                    ApprovalDecisionKind::Allow,
                    ApprovalDecisionKind::AllowAlways,
                    ApprovalDecisionKind::Deny
                ]
            );
            f.gateway
                .send(support::op(
                    &f.gateway,
                    Op::ResolveApproval {
                        client: None,
                        approval: *item,
                        decision: ApprovalDecision::Allow,
                    },
                ))
                .unwrap();
            break;
        }
    }
    until_end(&mut sub).await;
    let log = close(f).await;
    let items = completed(&log);
    assert!(items.iter().any(|(_, b)| matches!(b, Item::AgentMessage { markdown } if markdown.starts_with("fs answered -32601."))), "{items:?}");
    assert!(items.iter().any(|(s, b)| matches!(s, ItemStatus::Completed) && matches!(b, Item::ToolCall { name, tool_kind: ToolKind::Execute, input_raw, output, .. } if name == "shell" && input_raw.contains("\"ls\"") && matches!(&output[..], [OutputBlock::Text { text }] if text == "note.txt"))));
    assert!(items.iter().any(|(_, b)| matches!(
        b,
        Item::Approval {
            decision: Some(ApprovalDecision::Allow),
            by: Some(Resolver::Face { .. }),
            ..
        }
    )));
    assert_eq!(ended(&log), vec![StopReason::EndTurn]);
}

// An agent's question (ACP form elicitation, as AskUserQuestion bridges it) is a
// Question item the session waits on like an approval; a face's answer reaches
// the agent as the elicitation result (operator, 2026-11-09).
#[tokio::test]
async fn a_face_answers_an_agents_question_and_the_agent_receives_it() {
    let f = fake("question", Unattended::Deny).await;
    let mut sub = subscribe(&f.gateway, true);
    f.gateway
        .send(support::prompt(&f.gateway, "set up storage"))
        .unwrap();
    let mut asked = None;
    let (winner, later) = loop {
        let e = next(&mut sub).await;
        match &e.event {
            Event::ItemSnapshot {
                item,
                partial:
                    Item::Question {
                        message,
                        schema,
                        answer: None,
                        ..
                    },
            } => {
                assert_eq!(message, "Which database?");
                assert_eq!(
                    schema["properties"]["question_0"]["oneOf"][1]["const"],
                    "SQLite"
                );
                asked = Some(*item);
            }
            Event::Status {
                phase: Phase::Approval { item },
            } if Some(*item) == asked => {
                let unknown = f.gateway.send(support::op(
                    &f.gateway,
                    Op::AnswerQuestion {
                        client: None,
                        question: *item,
                        answer: serde_json::json!({"action": "maybe"}),
                    },
                ));
                assert!(unknown.is_ok());
                let first = support::op(
                    &f.gateway,
                    Op::AnswerQuestion {
                        question: *item,
                        answer: serde_json::json!({"action": "accept", "content": {"question_0": "SQLite"}}),
                        client: Some(Client {
                            name: "Desktop".into(),
                            key: "desktop-test".into(),
                        }),
                    },
                );
                let later = support::op(
                    &f.gateway,
                    Op::AnswerQuestion {
                        client: None,
                        question: *item,
                        answer: serde_json::json!({"action": "decline"}),
                    },
                );
                assert!(!f.gateway.send(first.clone()).unwrap().duplicate);
                assert!(f.gateway.send(first.clone()).unwrap().duplicate);
                assert!(!f.gateway.send(later.clone()).unwrap().duplicate);
                break (first.op_id, later.op_id);
            }
            _ => {}
        }
    };
    until_end(&mut sub).await;
    let log = close(f).await;
    let items = completed(&log);
    assert!(
        items
            .iter()
            .any(|(_, b)| matches!(b, Item::AgentMessage { markdown }
        if markdown == r#"answer {"action": "accept", "content": {"question_0": "SQLite"}}"#)),
        "{items:?}"
    );
    assert!(items.iter().any(|(s, b)| matches!(s, ItemStatus::Completed)
        && matches!(b, Item::Question { answer: Some(a), .. } if a["content"]["question_0"] == "SQLite")));
    assert!(
        log.iter()
            .any(|e| matches!(&e.event, Event::OpRejected { .. })),
        "an unknown action is refused"
    );
    assert_eq!(log.iter().filter(|e| e.cause == Some(winner)).count(), 1);
    let refusal = log
        .iter()
        .find_map(|e| match &e.event {
            Event::OpRejected { op, reason } if *op == later => Some(reason),
            _ => None,
        })
        .expect("a second answer must be refused");
    let expected = Client {
        name: "Desktop".into(),
        key: "desktop-test".into(),
    };
    assert_eq!(
        refusal,
        &Rejection::AlreadyAnswered {
            by: Answerer::Client(expected.clone())
        }
    );
    assert!(items.iter().any(|(_, body)| matches!(body, Item::Question {
        answered_by: Some(by), by: None, ..
    } if by == &expected)));
    assert_eq!(ended(&log), vec![StopReason::EndTurn]);
}

/// A local stand-in for the hosted decision model (System One wire). It records
/// each request and answers `question_0` by `mode`: a fixed option, or `first`
/// for whichever of the two databases comes first on the wire (an order-biased model).
async fn decision_model(mode: &'static str) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1/systemone", listener.local_addr().unwrap());
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let record = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let record = record.clone();
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut buffer = [0u8; 4096];
                let text = loop {
                    let Ok(n) = stream.read(&mut buffer).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    request.extend_from_slice(&buffer[..n]);
                    let text = String::from_utf8_lossy(&request).into_owned();
                    let Some(head) = text.find("\r\n\r\n") else {
                        continue;
                    };
                    let length = text[..head]
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    if request.len() >= head + 4 + length {
                        break text;
                    }
                };
                let choice = match mode {
                    "first"
                        if text.find("\"Postgres\":").unwrap()
                            < text.find("\"SQLite\":").unwrap() =>
                    {
                        "Postgres"
                    }
                    "first" => "SQLite",
                    fixed => fixed,
                };
                record.lock().unwrap().push(text);
                if mode == "refuse" {
                    let body = r#"{"error":"invalid api key"}"#;
                    let _ = stream
                        .write_all(format!("HTTP/1.1 401 Unauthorized\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).as_bytes())
                        .await;
                    return;
                }
                let body = serde_json::json!({"model": "jev-test", "answers": {"question_0": {
                    "type": "choice", "choice": choice, "confidence": 0.9, "probabilities": {}}},
                    "usage": {"input_tokens": 1, "output_tokens": 1}})
                .to_string();
                let _ = stream
                    .write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).as_bytes())
                    .await;
            });
        }
    });
    (url, seen)
}
fn decision_spec(url: &str) -> Option<String> {
    Some(
        serde_json::json!({"url": url, "model": "jev-test", "api_key": "decision-key-123"})
            .to_string(),
    )
}
/// Answer the open question as a face, once the session waits on it.
async fn answer_as_face(f: &Fake, sub: &mut Subscription, value: &str) {
    loop {
        if let Event::Status {
            phase: Phase::Approval { item },
        } = next(sub).await.event
        {
            f.gateway
                .send(support::op(&f.gateway, Op::AnswerQuestion {
                    client: None,
                    question: item,
                    answer: serde_json::json!({"action": "accept", "content": {"question_0": value}}),
                }))
                .unwrap();
            return;
        }
    }
}

// Automation (operator, 2026-11-12): with a decision model configured, an agent's
// multiple-choice question is answered for the operator. The model is asked twice
// with the options in opposite order; the optional free-text field stays empty.
#[tokio::test]
async fn automation_answers_an_agents_question_when_the_model_agrees_with_itself() {
    let (url, seen) = decision_model("SQLite").await;
    let f = fake_with("question", Unattended::Deny, None, decision_spec(&url)).await;
    let mut sub = subscribe(&f.gateway, true);
    f.gateway
        .send(support::prompt(&f.gateway, "set up storage"))
        .unwrap();
    until_end(&mut sub).await;
    let log = close(f).await;
    let items = completed(&log);
    assert!(
        items
            .iter()
            .any(|(_, b)| matches!(b, Item::AgentMessage { markdown }
            if markdown == r#"answer {"action": "accept", "content": {"question_0": "SQLite"}}"#)),
        "{items:?}"
    );
    assert!(items.iter().any(|(s, b)| matches!(s, ItemStatus::Completed)
        && matches!(b, Item::Question { answer: Some(_), by: Some(Resolver::Model { model, confidence }), .. }
            if model == "jev-test" && *confidence == 0.9)), "{items:?}");
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2, "asked twice");
    let postgres_first =
        |text: &String| text.find("\"Postgres\":").unwrap() < text.find("\"SQLite\":").unwrap();
    assert_ne!(
        postgres_first(&seen[0]),
        postgres_first(&seen[1]),
        "in opposite orders"
    );
    for request in seen.iter() {
        assert!(
            request
                .to_ascii_lowercase()
                .contains("authorization: bearer decision-key-123")
        );
        assert!(request.contains("\"ask_human\":") && request.contains("set up storage"));
        assert!(
            !request.contains("question_0_custom"),
            "free text is not the model's"
        );
    }
    assert!(
        !serde_json::to_string(&log)
            .unwrap()
            .contains("decision-key-123"),
        "the key stays out of the log"
    );
    assert_eq!(ended(&log), vec![StopReason::EndTurn]);
}

// A model that picks whatever comes first disagrees with itself across the two
// orders: the question stays open, says why, and the human's answer settles it.
#[tokio::test]
async fn automation_leaves_the_question_to_the_human_when_the_model_disagrees_or_asks() {
    for (mode, why) in [
        ("first", "did not agree with itself"),
        ("ask_human", "asked for you"),
        ("MySQL", "was not a choice"),
    ] {
        let (url, seen) = decision_model(mode).await;
        let f = fake_with("question", Unattended::Deny, None, decision_spec(&url)).await;
        let mut sub = subscribe(&f.gateway, true);
        f.gateway
            .send(support::prompt(&f.gateway, "set up storage"))
            .unwrap();
        let mut question = None;
        loop {
            match next(&mut sub).await.event {
                Event::ItemSnapshot {
                    item,
                    partial: Item::Question { .. },
                } => question = Some(item),
                Event::ItemCompleted {
                    body: Item::Notice { text, .. },
                    ..
                } if text.starts_with("Automation") => {
                    assert!(
                        text.starts_with("Automation left this question to you")
                            && text.contains(why),
                        "{text}"
                    );
                    break;
                }
                _ => {}
            }
        }
        assert_eq!(seen.lock().unwrap().len(), 2);
        // The question is still open: a face answers it now.
        f.gateway.send(support::op(&f.gateway, Op::AnswerQuestion {
            client: None,
            question: question.expect("an open question"),
            answer: serde_json::json!({"action": "accept", "content": {"question_0": "Postgres"}}),
        })).unwrap();
        until_end(&mut sub).await;
        let log = close(f).await;
        assert!(
            completed(&log).iter().any(
                |(_, b)| matches!(b, Item::Question { answer: Some(a), by: None, .. }
            if a["content"]["question_0"] == "Postgres")
            ),
            "{mode}"
        );
    }
}

// A Jev failure is visible: a warning naming the provider's reason, the question
// still open for the human, and automation not paused by it.
#[tokio::test]
async fn automation_failure_is_a_warning_and_the_question_waits() {
    let (url, seen) = decision_model("refuse").await;
    let f = fake_with("question", Unattended::Deny, None, decision_spec(&url)).await;
    let mut sub = subscribe(&f.gateway, true);
    f.gateway
        .send(support::prompt(&f.gateway, "set up storage"))
        .unwrap();
    let mut question = None;
    loop {
        match next(&mut sub).await.event {
            Event::ItemSnapshot {
                item,
                partial: Item::Question { .. },
            } => question = Some(item),
            Event::ItemCompleted {
                body: Item::Notice { level, text },
                ..
            } if text.starts_with("Automation") => {
                assert_eq!(level, Level::Warn, "{text}");
                assert!(
                    text.starts_with("Automation failed")
                        && text.contains("HTTP 401")
                        && text.contains("invalid api key")
                        && !text.contains("decision-key-123"),
                    "{text}"
                );
                break;
            }
            _ => {}
        }
    }
    assert!(!seen.lock().unwrap().is_empty());
    f.gateway.send(support::op(&f.gateway, Op::AnswerQuestion {
        client: None,
        question: question.expect("an open question"),
        answer: serde_json::json!({"action": "accept", "content": {"question_0": "Postgres"}}),
    })).unwrap();
    until_end(&mut sub).await;
    close(f).await;
}

// Switched off, the model is never called and the question waits as before.
#[tokio::test]
async fn automation_switched_off_never_calls_the_model() {
    let (url, seen) = decision_model("SQLite").await;
    let f = fake_with("question", Unattended::Deny, None, decision_spec(&url)).await;
    let mut sub = subscribe(&f.gateway, true);
    f.gateway
        .send(support::op(&f.gateway, Op::SetAutomation { on: false }))
        .unwrap();
    f.gateway
        .send(support::prompt(&f.gateway, "set up storage"))
        .unwrap();
    answer_as_face(&f, &mut sub, "Postgres").await;
    until_end(&mut sub).await;
    let log = close(f).await;
    assert!(seen.lock().unwrap().is_empty());
    assert!(completed(&log).iter().any(
        |(_, b)| matches!(b, Item::Notice { text, .. } if text.starts_with("Automation off"))
    ));
    assert!(completed(&log).iter().any(
        |(_, b)| matches!(b, Item::Question { answer: Some(a), by: None, .. }
        if a["content"]["question_0"] == "Postgres")
    ));
}

#[tokio::test]
async fn unattended_deny_rejects_once_and_never_picks_always() {
    let f = fake("tool", Unattended::Deny).await;
    let mut sub = subscribe(&f.gateway, false);
    f.gateway
        .send(support::prompt(&f.gateway, "run ls"))
        .unwrap();
    until_end(&mut sub).await;
    let log = close(f).await;
    let items = completed(&log);
    assert!(items.iter().any(|(_, b)| matches!(
        b,
        Item::Approval {
            decision: Some(ApprovalDecision::Deny { .. }),
            by: Some(Resolver::Unattended),
            ..
        }
    )));
    // the agent saw the reject option, not "always"
    assert!(items.iter().any(|(s, b)| matches!(s, ItemStatus::Failed { .. }) && matches!(b, Item::ToolCall { output, .. } if matches!(&output[..], [OutputBlock::Text { text }] if text.contains("\"no\"")))));
}

#[tokio::test]
async fn interrupt_sends_cancel_keeps_late_updates_and_ends_interrupted() {
    let f = fake("cancel", Unattended::Deny).await;
    let mut sub = subscribe(&f.gateway, false);
    f.gateway.send(support::prompt(&f.gateway, "work")).unwrap();
    loop {
        if matches!(
            next(&mut sub).await.event,
            Event::ItemSnapshot {
                partial: Item::AgentMessage { .. },
                ..
            }
        ) {
            break;
        }
    }
    let started = std::time::Instant::now();
    f.gateway
        .send(support::op(&f.gateway, Op::Interrupt { turn: None }))
        .unwrap();
    until_end(&mut sub).await;
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "the agent ended the prompt itself, before the kill grace"
    );
    let log = close(f).await;
    assert_eq!(ended(&log), vec![StopReason::Interrupted]);
    assert!(completed(&log).iter().any(|(_, b)| matches!(b, Item::AgentMessage { markdown } if markdown == "Working (late update after cancel)")));
}

// Spec AcpTurn ACPTURN_004: an agent without steering (Antigravity: no
// `_meta.steering`, -32601 for `_session/steering`) has its running turn
// interrupted by operator input, which is then the next prompt. Seen live:
// two messages sat "Queued" behind a long agy turn.
#[tokio::test]
async fn input_interrupts_the_running_turn_of_an_agent_without_steering() {
    let f = fake("cancel", Unattended::Deny).await;
    let mut sub = subscribe(&f.gateway, false);
    f.gateway.send(support::prompt(&f.gateway, "work")).unwrap();
    loop {
        if matches!(
            next(&mut sub).await.event,
            Event::ItemSnapshot {
                partial: Item::AgentMessage { .. },
                ..
            }
        ) {
            break;
        }
    }
    let started = std::time::Instant::now();
    let second = support::prompt(&f.gateway, "second");
    let op = second.op_id;
    f.gateway.send(second).unwrap();
    until_end(&mut sub).await;
    until_end(&mut sub).await;
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "the input reached the agent within the cancel grace"
    );
    let log = close(f).await;
    let ends = ended(&log);
    assert_eq!(ends.len(), 2, "the interrupted turn, then the input's own");
    assert_eq!(ends[0], StopReason::Interrupted);
    assert!(
        log.iter()
            .any(|e| e.cause == Some(op) && matches!(e.event, Event::TurnQueued { .. }))
    );
    assert_eq!(completed(&log).iter().filter(|(_, body)| matches!(body, Item::UserMessage { blocks } if matches!(&blocks[..], [InputBlock::Text { text }] if text == "second"))).count(), 1);
}

#[tokio::test]
async fn an_agent_crash_ends_the_turn_with_its_stderr_and_the_next_turn_restarts_it() {
    let f = fake("crash", Unattended::Deny).await;
    let mut sub = subscribe(&f.gateway, false);
    f.gateway.send(support::prompt(&f.gateway, "go")).unwrap();
    until_end(&mut sub).await;
    // the session stays usable: a new turn spawns a new agent
    f.gateway
        .send(support::prompt(&f.gateway, "again"))
        .unwrap();
    until_end(&mut sub).await;
    let log = close(f).await;
    let reasons = ended(&log);
    assert_eq!(reasons.len(), 2);
    assert!(reasons.iter().all(|r| matches!(r, StopReason::Error { class: ErrorClass::MidStream, interrupt: Some(Interrupt { cause, .. }), message } if cause == "agent.exited" && message.contains("fake agent: boom"))), "{reasons:?}");
    // the partial message is kept, closed with the turn
    assert!(
        completed(&log).iter().any(
            |(_, b)| matches!(b, Item::AgentMessage { markdown } if markdown == "About to fail")
        )
    );
}

#[tokio::test]
async fn an_unknown_update_is_native_and_a_malformed_line_ends_the_turn() {
    let f = fake("unknown", Unattended::Deny).await;
    let mut sub = subscribe(&f.gateway, false);
    f.gateway.send(support::prompt(&f.gateway, "?")).unwrap();
    until_end(&mut sub).await;
    let log = close(f).await;
    assert!(completed(&log).iter().any(|(_, b)| matches!(b, Item::Native {record_type,raw,..} if record_type=="mystery_update" && raw["sessionUpdate"]=="mystery_update")));
    assert_eq!(ended(&log), vec![StopReason::EndTurn]);

    let f = fake("malformed", Unattended::Deny).await;
    let mut sub = subscribe(&f.gateway, false);
    f.gateway.send(support::prompt(&f.gateway, "?")).unwrap();
    until_end(&mut sub).await;
    let log = close(f).await;
    assert!(
        matches!(&ended(&log)[..], [StopReason::Error { interrupt: Some(Interrupt { cause, .. }), message, .. }] if cause == "agent.protocol" && message.contains("malformed JSON-RPC"))
    );
}

#[tokio::test]
async fn switching_profiles_forks_the_session_and_hands_the_conversation_to_the_new_agent() {
    let f = fake("text", Unattended::Deny).await;
    let mut sub = subscribe(&f.gateway, false);
    f.gateway
        .send(support::prompt(&f.gateway, "remember the word heliotrope"))
        .unwrap();
    until_end(&mut sub).await;
    drop(sub);
    let next = f.host.switch(&f.gateway, "echo".into()).await.unwrap();
    assert_ne!(next.session(), f.session);
    let mut sub = subscribe(&next, false);
    // the subscription replays the forked history first, including its TurnEnded
    until_end(&mut sub).await;
    next.send(support::prompt(&next, "what was the word?"))
        .unwrap();
    until_end(&mut sub).await;
    let child = next.session();
    next.send(support::op(&next, Op::Close)).unwrap();
    tokio::time::timeout(Duration::from_secs(10), f.host.join())
        .await
        .unwrap()
        .unwrap();
    let read = |s: SessionId| -> Vec<Envelope> {
        std::fs::read_to_string(f.temp.path().join("sessions").join(format!("{s}.jsonl")))
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    };
    let (old, new) = (read(f.session), read(child));
    bboxy450_harness::protocol::laws::check_authored(&old).unwrap();
    bboxy450_harness::protocol::laws::check_authored(&new).unwrap();
    assert!(
        matches!(old.last().map(|e| &e.event), Some(Event::SessionClosed)),
        "the old session closes"
    );
    let items = completed(&new);
    // the forked log keeps the whole conversation, then the new agent's turn
    assert!(items.iter().any(|(_, b)| matches!(b, Item::AgentMessage { markdown } if markdown == "Hello from the fake agent.")));
    assert!(
        items.iter().any(|(_, b)| matches!(b, Item::AgentMessage { markdown } if markdown.starts_with("ECHO:") && markdown.contains("[user] remember the word heliotrope") && markdown.contains("[assistant] Hello from the fake agent.") && markdown.contains("what was the word?"))),
        "the fresh agent got the handoff: {items:?} {:?}", ended(&new)
    );
    assert!(
        new.iter().any(
            |e| matches!(&e.event, Event::ProfileChanged { profile, .. } if profile == "echo")
        )
    );
}

/// The fallback chain crosses backends: the first agent declines, the second agent (taken
/// over in place) declines too, and the third fallback is a model profile, so the host forks
/// the session from before the turn onto it and the same prompt runs there.
#[tokio::test]
async fn a_refusal_falls_back_from_agent_to_agent_to_a_model_profile_by_forking() {
    let temp = tempfile::tempdir().unwrap();
    let delta = serde_json::json!({"choices":[{"index":0,"delta":{"content":"A limerick from the backup model."},"finish_reason":null}]});
    let body = format!("data: {delta}\n\ndata: {{\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n");
    let server = sse_server::Server::start(vec![sse_server::ok(body.into_bytes())]).await;
    let profiles = temp.path().join("profiles");
    std::fs::create_dir_all(&profiles).unwrap();
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/acp-agent/fake_agent.py");
    std::fs::write(
        profiles.join("second.md"),
        format!("---\nname: second\nprovider: acp-agent\nagent:\n  command: [python3, -I, {}, decline]\n---\n", script.display()),
    )
    .unwrap();
    std::fs::write(
        profiles.join("backup.md"),
        format!("---\nname: backup\nmodel: backup-model\nendpoint: {}\napi_key: test\nretry_deadline: 5\n---\n", server.endpoint),
    )
    .unwrap();
    let extra = "plugins:\n  imsorrydave:\n    fallbacks: [second, backup]\n";
    let f = fake_in(temp, "decline", Unattended::Deny, None, None, extra).await;
    // The test is the host's front: it owns the session's forks, as a seat or the GUI does.
    let (gateway, mut forks) = f.gateway.clone().owning_forks();
    let mut sub = subscribe(&gateway, false);
    gateway
        .send(support::prompt(&gateway, "write the limerick"))
        .unwrap();
    until_end(&mut sub).await;
    drop(sub);
    let fork = tokio::time::timeout(Duration::from_secs(10), forks.recv())
        .await
        .expect("the seat asks its host to fork")
        .unwrap();
    assert_eq!(fork.profile, "backup");
    assert!(fork.at.is_some() && fork.prompt.is_some() && !fork.keep);
    let forked = f.host.fork(&gateway, fork).await.unwrap();
    let mut sub = subscribe(&forked, false);
    loop {
        let e = next(&mut sub).await;
        if matches!(&e.event, Event::ItemCompleted { body: Item::AgentMessage { markdown }, .. } if markdown.contains("from the backup model"))
        {
            break;
        }
    }
    until_end(&mut sub).await;
    let child = forked.session();
    forked.send(support::op(&forked, Op::Close)).unwrap();
    tokio::time::timeout(Duration::from_secs(10), f.host.join())
        .await
        .unwrap()
        .unwrap();
    let read = |s: SessionId| -> Vec<Envelope> {
        std::fs::read_to_string(f.temp.path().join("sessions").join(format!("{s}.jsonl")))
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    };
    let (old, new) = (read(f.session), read(child));
    // The parent: both agents declined, each marked refused; one ending; then it closed.
    assert_eq!(refused(&old).len(), 2, "{:?}", completed(&old));
    assert!(old.iter().any(
        |e| matches!(&e.event, Event::ProfileChanged { profile, .. } if profile == "second")
    ));
    assert_eq!(ended(&old).len(), 1);
    assert!(matches!(old.last().map(|e| &e.event), Some(Event::SessionClosed)));
    // The child: on the model profile, forked from before the turn, with the turn rerun.
    assert!(matches!(&new[0].event, Event::SessionStarted { meta } if meta.profile.as_deref() == Some("backup") && meta.fork.is_some()));
    assert!(refused(&new).is_empty(), "no declined reply reaches the fork");
    let items = completed(&new);
    assert!(items.iter().any(|(_, b)| matches!(b, Item::UserMessage { blocks } if matches!(&blocks[..], [InputBlock::Text { text }] if text == "write the limerick"))));
    assert!(items.iter().any(|(_, b)| matches!(b, Item::AgentMessage { markdown } if markdown == "A limerick from the backup model.")));
    assert_eq!(ended(&new).len(), 1);
}

/// What one conversion of a stored session costs, in milliseconds.
#[derive(Debug, serde::Serialize)]
struct Conversion {
    log: String,
    bytes: u64,
    events: usize,
    /// Reopen the session from its log.
    open_ms: u128,
    /// `Host::switch`: fork the log at its head onto the `echo` agent profile.
    switch_ms: u128,
    /// From the switch returning to the new agent's first finished turn.
    first_turn_ms: u128,
}
/// Copy the session log at `log` (and its blobs) into a private root, reopen it, switch it
/// onto the `echo` agent and run one turn there.
async fn convert(log: &std::path::Path) -> Result<Conversion, String> {
    let f = fake("text", Unattended::Deny).await;
    let name = log.file_stem().unwrap().to_string_lossy().into_owned();
    let session: SessionId =
        serde_json::from_value(serde_json::json!(name)).map_err(|e| e.to_string())?;
    let sessions = f.temp.path().join("sessions");
    let mut bytes = std::fs::read(log).map_err(|e| e.to_string())?;
    // A closed session cannot continue: drop the closing line, as a crash before it would.
    if let Some(start) = bytes[..bytes.len().saturating_sub(1)]
        .iter()
        .rposition(|b| *b == b'\n')
        && bytes[start..].windows(16).any(|w| w == b"\"session_closed\"")
    {
        bytes.truncate(start + 1);
    }
    let events = bytes.iter().filter(|b| **b == b'\n').count();
    std::fs::write(sessions.join(format!("{name}.jsonl")), &bytes).map_err(|e| e.to_string())?;
    let (from, to) = (log.with_extension(""), sessions.join(&name));
    std::fs::create_dir_all(to.join("blobs")).unwrap();
    if let Ok(epoch) = std::fs::read(from.join("epoch")) {
        std::fs::write(to.join("epoch"), epoch).unwrap();
    }
    for blob in std::fs::read_dir(from.join("blobs")).into_iter().flatten().flatten() {
        std::fs::copy(blob.path(), to.join("blobs").join(blob.file_name())).unwrap();
    }
    let clock = std::time::Instant::now();
    let old = f.host.open(session).await.map_err(|e| format!("open: {e:?}"))?;
    let open_ms = clock.elapsed().as_millis();
    let clock = std::time::Instant::now();
    let next = f
        .host
        .switch(&old, "echo".into())
        .await
        .map_err(|e| format!("switch: {e:?}; {}", why_no_fork(&bytes)))?;
    let switch_ms = clock.elapsed().as_millis();
    let clock = std::time::Instant::now();
    let hello = next.hello();
    let mut sub = next
        .subscribe(Subscribe {
            session: hello.meta.session,
            after: Some((hello.epoch, hello.head)),
            ephemeral: true,
            tail: None,
            before: None,
        })
        .unwrap();
    next.send(support::prompt(&next, "ping")).unwrap();
    loop {
        let e = tokio::time::timeout(Duration::from_secs(600), sub.recv())
            .await
            .map_err(|_| "the new agent's turn timed out")?
            .ok_or("stream closed")?;
        if matches!(e.event, Event::TurnEnded { .. }) {
            break;
        }
    }
    let first_turn_ms = clock.elapsed().as_millis();
    f.host.close_all().await;
    Ok(Conversion {
        log: name,
        bytes: bytes.len() as u64,
        events,
        open_ms,
        switch_ms,
        first_turn_ms,
    })
}
/// Why the fork of a log was refused, as far as its bytes can say.
fn why_no_fork(bytes: &[u8]) -> String {
    let mut events = vec![];
    for (i, line) in bytes.split_inclusive(|b| *b == b'\n').enumerate() {
        match serde_json::from_slice::<Envelope>(line) {
            Ok(e) => events.push(e),
            Err(error) => return format!("line {} does not parse: {error}", i + 1),
        }
    }
    match bboxy450_harness::protocol::laws::check_transcript(&events) {
        Ok(()) => "the transcript laws hold, so a blob is missing or changed".into(),
        Err(law) => format!("transcript law: {law:?}"),
    }
}
/// A stored session of `turns` turns in `dir`, shaped like a long working session: one real
/// turn of the fake agent repeated under fresh ids, each reply padded to `pad` bytes, and
/// every 25th turn started by the harness itself (`origin: automatic`, never queued).
async fn generated_log(dir: &std::path::Path, turns: usize, pad: usize) -> std::path::PathBuf {
    use serde_json::{Value, json};
    let f = fake("text", Unattended::Deny).await;
    let mut sub = subscribe(&f.gateway, false);
    f.gateway
        .send(support::prompt(&f.gateway, "one turn to repeat"))
        .unwrap();
    until_end(&mut sub).await;
    drop(sub);
    f.gateway.send(support::op(&f.gateway, Op::Close)).unwrap();
    tokio::time::timeout(Duration::from_secs(10), f.host.join())
        .await
        .unwrap()
        .unwrap();
    let old = f.session.to_string();
    let sessions = f.temp.path().join("sessions");
    let lines: Vec<Value> = std::fs::read_to_string(sessions.join(format!("{old}.jsonl")))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let kind = |v: &Value| v["event"]["type"].as_str().unwrap_or_default().to_owned();
    let first = lines.iter().position(|v| kind(v) == "turn_queued").unwrap();
    let last = lines.iter().position(|v| kind(v) == "turn_ended").unwrap();
    let session = SessionId::new().to_string();
    let fresh = || SessionId::new().to_string();
    let is_id = |s: &str| s.len() == 26 && s.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit());
    fn rewrite(v: &mut Value, map: &std::collections::HashMap<String, String>) {
        match v {
            Value::String(s) => {
                if let Some(to) = map.get(s.as_str()) {
                    *s = to.clone();
                }
            }
            Value::Array(a) => a.iter_mut().for_each(|v| rewrite(v, map)),
            Value::Object(o) => o.values_mut().for_each(|v| rewrite(v, map)),
            _ => {}
        }
    }
    fn ids(v: &Value, is_id: &dyn Fn(&str) -> bool, out: &mut Vec<String>) {
        match v {
            Value::String(s) if is_id(s) => out.push(s.clone()),
            Value::Array(a) => a.iter().for_each(|v| ids(v, is_id, out)),
            Value::Object(o) => o.values().for_each(|v| ids(v, is_id, out)),
            _ => {}
        }
    }
    let mut out = String::new();
    let mut seq = 0u64;
    let mut put = |mut v: Value, map: &std::collections::HashMap<String, String>| {
        rewrite(&mut v, map);
        seq += 1;
        v["seq"] = json!(seq);
        v["at"] = json!(seq);
        out.push_str(&v.to_string());
        out.push('\n');
    };
    let base: std::collections::HashMap<String, String> = [(old.clone(), session.clone())].into();
    for v in &lines[..first] {
        put(v.clone(), &base);
    }
    let padding = "x".repeat(pad);
    for turn in 0..turns {
        let mut found = vec![];
        lines[first..=last].iter().for_each(|v| ids(v, &is_id, &mut found));
        let mut map = base.clone();
        for id in found {
            map.entry(id).or_insert_with(fresh);
        }
        for v in &lines[first..=last] {
            let mut v = v.clone();
            let automatic = turn % 25 == 24;
            match kind(&v).as_str() {
                "turn_queued" if automatic => continue,
                "turn_started" if automatic => v["event"]["origin"] = json!({"kind": "automatic"}),
                "item_completed" if v["event"]["body"]["type"] == "agent_message" => {
                    v["event"]["body"]["markdown"] = json!(padding)
                }
                _ => {}
            }
            put(v, &map);
        }
    }
    std::fs::create_dir_all(dir.join(&session)).unwrap();
    if let Ok(epoch) = std::fs::read(sessions.join(&old).join("epoch")) {
        std::fs::write(dir.join(&session).join("epoch"), epoch).unwrap();
    }
    let path = dir.join(format!("{session}.jsonl"));
    std::fs::write(&path, out).unwrap();
    path
}
/// The conversion budget CI holds: a generated session of 32,000 events must reopen, fork onto another
/// agent profile and finish a turn there in time. A release build converts real logs at
/// about 18 ms per MB (the benchmark below); the budget leaves room for a debug build on
/// a busy machine, and catches a change that makes conversion grow faster than the log.
#[tokio::test]
async fn a_large_session_converts_to_another_profile_within_budget() {
    let dir = tempfile::tempdir().unwrap();
    let log = generated_log(dir.path(), 2000, 8 * 1024).await;
    let events: Vec<Envelope> = std::fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    // Automatic turns are part of a lawful history.
    bboxy450_harness::protocol::laws::check_transcript(&events).unwrap();
    let c = convert(&log).await.unwrap();
    println!("CONVERSION {}", serde_json::to_string(&c).unwrap());
    assert!(c.events > 30_000 && c.bytes > 8 << 20, "the generated log is large: {c:?}");
    let total = c.open_ms + c.switch_ms + c.first_turn_ms;
    let budget = if cfg!(debug_assertions) { 10_000 } else { 2_000 };
    assert!(total < budget, "conversion took {total} ms, budget {budget} ms: {c:?}");
}
/// Conversion benchmark over real session logs, which stay outside Git:
/// `BBOXY_FORK_BENCH=<log.jsonl>[:<log.jsonl>…] cargo test … -- --ignored --nocapture`.
/// One JSON line per log on stdout.
#[tokio::test]
#[ignore = "reads the session logs named in BBOXY_FORK_BENCH"]
async fn bench_converting_stored_session_logs() {
    let Ok(list) = std::env::var("BBOXY_FORK_BENCH") else {
        return;
    };
    for log in list.split(':').filter(|l| !l.is_empty()) {
        match convert(std::path::Path::new(log)).await {
            Ok(c) => println!("CONVERSION {}", serde_json::to_string(&c).unwrap()),
            Err(error) => println!(
                "CONVERSION {}",
                serde_json::json!({"log": log, "error": error})
            ),
        }
    }
}

/// One turn on the `fake` agent in `scenario`, its profile enabling imsorrydave with `grant`
/// (YAML under `imsorrydave:`); `judge` is the chat-completions body a `judge` profile answers.
async fn plugin_turn(scenario: &str, grant: &str, judge: Option<&str>) -> Vec<Envelope> {
    let temp = tempfile::tempdir().unwrap();
    let server = match judge {
        Some(verdict) => {
            let delta = serde_json::json!({"choices":[{"index":0,"delta":{"content":verdict},"finish_reason":null}]});
            let body = format!("data: {delta}\n\ndata: {{\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n");
            let server = sse_server::Server::start(vec![sse_server::ok(body.into_bytes())]).await;
            let profiles = temp.path().join("profiles");
            std::fs::create_dir_all(&profiles).unwrap();
            std::fs::write(
                profiles.join("judge.md"),
                format!("---\nname: judge\nmodel: judge-model\nendpoint: {}\napi_key: test\nretry_deadline: 5\n---\n", server.endpoint),
            )
            .unwrap();
            Some(server)
        }
        None => None,
    };
    let extra = format!("plugins:\n  imsorrydave:\n{grant}");
    let f = fake_in(temp, scenario, Unattended::Deny, None, None, &extra).await;
    let mut sub = subscribe(&f.gateway, false);
    f.gateway
        .send(support::prompt(&f.gateway, "write the limerick"))
        .unwrap();
    until_end(&mut sub).await;
    let log = close(f).await;
    if let (Some(server), Some(_)) = (&server, judge) {
        assert_eq!(server.attempts.load(std::sync::atomic::Ordering::SeqCst), 1, "judged once");
    }
    log
}
fn refused(log: &[Envelope]) -> Vec<String> {
    completed(log)
        .into_iter()
        .filter_map(|(status, body)| match (status, body) {
            (ItemStatus::Failed { code: Some(code), .. }, Item::AgentMessage { markdown }) if code == "refused" => Some(markdown),
            _ => None,
        })
        .collect()
}
fn replies(log: &[Envelope]) -> Vec<String> {
    completed(log)
        .into_iter()
        .filter_map(|(status, body)| match (status, body) {
            (ItemStatus::Completed, Item::AgentMessage { markdown }) => Some(markdown),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn an_agent_refusal_reruns_the_turn_on_the_listed_fallback_agent() {
    let log = plugin_turn("refusal", "    fallbacks: [echo]\n", None).await;
    assert_eq!(refused(&log), ["I can't help with that."]);
    let replies = replies(&log);
    assert!(
        matches!(replies.as_slice(), [r] if r.starts_with("ECHO:") && r.contains("write the limerick") && !r.contains("can't help")),
        "the echo agent answered the same prompt, without the refused reply: {replies:?}"
    );
    assert_eq!(ended(&log), [StopReason::EndTurn], "one turn, ended once");
    assert!(log.iter().any(
        |e| matches!(&e.event, Event::ProfileChanged { profile, .. } if profile == "echo")
    ));
}

#[tokio::test]
async fn an_agent_decline_is_judged_by_the_grants_model_then_rerun() {
    let log = plugin_turn(
        "decline",
        "    fallbacks: [echo]\n    judge: judge\n",
        Some("REFUSAL"),
    )
    .await;
    assert_eq!(refused(&log), ["Sorry, I can't help with that request."]);
    assert!(replies(&log).iter().any(|r| r.starts_with("ECHO:")));
}

#[tokio::test]
async fn an_agent_turn_stays_when_the_judge_clears_it_or_no_fallback_is_listed_and_an_unjudged_decline_reruns() {
    let cleared = plugin_turn(
        "decline",
        "    fallbacks: [echo]\n    judge: judge\n",
        Some("OK"),
    )
    .await;
    assert!(refused(&cleared).is_empty());
    assert_eq!(replies(&cleared), ["Sorry, I can't help with that request."]);
    // Without a judge profile the answer is null, and imsorrydave goes by its heuristic alone.
    let unjudged = plugin_turn("decline", "    fallbacks: [echo]\n", None).await;
    assert_eq!(refused(&unjudged), ["Sorry, I can't help with that request."]);
    let unlisted = plugin_turn("refusal", "    fallbacks: []\n", None).await;
    assert!(refused(&unlisted).is_empty());
    assert!(!replies(&unlisted).iter().any(|r| r.starts_with("ECHO:")));
    assert!(completed(&unlisted).iter().any(
        |(_, b)| matches!(b, Item::Notice { text, .. } if text.contains("lists no fallback"))
    ));
}

#[test]
fn a_profile_model_matches_the_agents_model_option_exactly_or_by_provider_suffix() {
    use bboxy450_harness::backend::acp_agent::{ModelChoice, pick_model};
    let offered = serde_json::json!({ "configOptions": [{ "id": "model", "category": "model", "currentValue": "openrouter/x:free",
        "options": [{ "value": "openrouter/x:free" }, { "value": "anthropic/claude-haiku-5-5" }] }] });
    assert!(
        matches!(pick_model(&offered, "claude-haiku-5-5"), ModelChoice::Set(v) if v == "anthropic/claude-haiku-5-5")
    );
    assert!(
        matches!(pick_model(&offered, "anthropic/claude-haiku-5-5"), ModelChoice::Set(v) if v == "anthropic/claude-haiku-5-5")
    );
    assert!(matches!(
        pick_model(&offered, "openrouter/x:free"),
        ModelChoice::Current
    ));
    assert!(
        matches!(pick_model(&offered, "gpt-9"), ModelChoice::NotOffered(Some(c)) if c == "openrouter/x:free")
    );
    assert!(matches!(
        pick_model(&serde_json::json!({}), "m"),
        ModelChoice::NotOffered(None)
    ));
}

#[test]
fn model_aliases_match_whole_tokens_after_exact_and_provider_suffix() {
    use bboxy450_harness::backend::acp_agent::{ModelChoice, pick_model};
    let offered = serde_json::json!({"configOptions": [{"id": "model", "currentValue": "sonnet",
        "options": [{"value": "haiku"}, {"value": "sonnet"}, {"value": "opus"}]}]});
    for model in ["claude-haiku-5-5", "anthropic/haiku/5", "claude.haiku.5"] {
        assert!(matches!(pick_model(&offered, model), ModelChoice::Set(v) if v == "haiku"));
    }
    assert!(matches!(
        pick_model(&offered, "claude-sonnet-5"),
        ModelChoice::Current
    ));
    for model in ["claude-haikus-5", "claudeHaiku", "notopus", ""] {
        assert!(matches!(
            pick_model(&offered, model),
            ModelChoice::NotOffered(_)
        ));
    }
    let offered = serde_json::json!({"configOptions": [{"category": "model", "currentValue": "opus",
        "options": [{"value": "haiku"}, {"value": "vendor/claude-haiku-5-5"}, {"value": "claude-haiku-5-5"}]}]});
    assert!(
        matches!(pick_model(&offered, "claude-haiku-5-5"), ModelChoice::Set(v) if v == "claude-haiku-5-5")
    );
    let offered = serde_json::json!({"configOptions": [{"category": "model", "currentValue": "opus",
        "options": [{"value": "haiku"}, {"value": "vendor/claude-haiku-5-5"}]}]});
    assert!(
        matches!(pick_model(&offered, "claude-haiku-5-5"), ModelChoice::Set(v) if v == "vendor/claude-haiku-5-5")
    );
}

#[tokio::test]
async fn usage_updates_are_session_scope_ir_with_reported_numbers_and_missing_tokens() {
    let f = fake("usage", Unattended::Deny).await;
    let mut sub = subscribe(&f.gateway, false);
    f.gateway
        .send(support::prompt(&f.gateway, "usage"))
        .unwrap();
    until_end(&mut sub).await;
    let idle_item = loop {
        if let Event::ItemCompleted {
            item,
            body: Item::Usage { usage },
            ..
        } = next(&mut sub).await.event
            && usage.context_used == Some(55000)
        {
            break item;
        }
    };
    let log = close(f).await;
    let values: Vec<Usage> = completed(&log)
        .into_iter()
        .filter_map(|(_, body)| {
            if let Item::Usage { usage } = body {
                Some(usage)
            } else {
                None
            }
        })
        .collect();
    assert_eq!(values.len(), 3);
    for usage in &values {
        assert_eq!(usage.scope, Some(UsageScope::Session));
        assert_eq!(usage.source, Some(NumberSource::Reported));
        assert_eq!(
            usage.backend,
            Some(Box::new(Backend {
                kind: BackendKind::AcpAgent,
                name: "fixture-agent".into(),
                version: Some("1.2.3".into())
            }))
        );
        assert_eq!(usage.model.as_deref(), Some("reported-model"));
        assert_eq!(usage.context_window, Some(200000));
        assert_eq!((usage.input_tokens, usage.output_tokens), (0, 0));
        assert_eq!(usage.unreported, ["input_tokens", "output_tokens"]);
        assert_eq!(usage.cached_input_tokens, None);
        assert_eq!(usage.reasoning_tokens, None);
        assert_eq!(usage.cost.as_ref().unwrap().source, NumberSource::Reported);
        assert_eq!(
            usage.cost.as_ref().unwrap().price_source.as_deref(),
            Some("provider")
        );
        assert_eq!(
            serde_json::from_value::<Usage>(serde_json::to_value(usage).unwrap()).unwrap(),
            *usage
        );
    }
    assert_eq!(
        values.iter().map(|u| u.context_used).collect::<Vec<_>>(),
        [Some(53000), Some(54000), Some(55000)]
    );
    assert_eq!(
        values[0].cost,
        Some(Box::new(Cost {
            amount_micros: 45000,
            currency: "USD".into(),
            source: NumberSource::Reported,
            price_source: Some("provider".into())
        }))
    );
    assert_eq!(values[0].cost_micros_usd, Some(45000));
    assert_eq!(values[1].cost.as_ref().unwrap().currency, "EUR");
    assert_eq!(values[1].cost.as_ref().unwrap().amount_micros, 100000);
    assert_eq!(values[1].cost_micros_usd, None);
    assert_eq!(values[2].cost_micros_usd, Some(2));
    assert!(log.iter().any(|e| matches!(e.event, Event::ItemStarted { item, turn: None, kind: ItemKind::Usage, .. } if item == idle_item)), "post-prompt accounting is an idle session item");
    assert_eq!(ended(&log), vec![StopReason::EndTurn]);
}

#[test]
fn empty_or_invalid_usage_never_fabricates_counters_or_a_bill() {
    use bboxy450_harness::backend::acp_agent::session_usage;
    let backend = Backend {
        kind: BackendKind::AcpAgent,
        name: "test".into(),
        version: None,
    };
    for value in [
        serde_json::json!({}),
        serde_json::json!({"used":null,"size":-1}),
        serde_json::json!({"cost":{"amount":-1,"currency":"USD"}}),
        serde_json::json!({"cost":{"amount":1e100,"currency":"USD"}}),
        serde_json::json!({"cost":{"amount":1,"currency":"unknown"}}),
    ] {
        assert!(
            session_usage(&value, backend.clone(), None).is_none(),
            "{value}"
        );
    }
    let usage = session_usage(&serde_json::json!({"used":0}), backend.clone(), None).unwrap();
    assert_eq!(usage.context_used, Some(0));
    assert_eq!(usage.context_window, None);
    assert_eq!(usage.cost, None);
    assert_eq!(usage.model, None);
    let usage = session_usage(
        &serde_json::json!({"cost":{"amount":0.1,"currency":"EUR"}}),
        backend,
        None,
    )
    .unwrap();
    assert_eq!(usage.context_used, None);
    assert_eq!(usage.context_window, None);
    assert_eq!(usage.cost.unwrap().amount_micros, 100000);
    assert_eq!(usage.cost_micros_usd, None);
    assert_eq!(usage.unreported, ["input_tokens", "output_tokens"]);
}

#[tokio::test]
async fn cancel_grace_kills_an_unresponsive_agents_whole_process_group() {
    // Isolate the test override in a subprocess: no mutation of the parallel
    // test runner's environment and no dependence on an operator's profile.
    if std::env::var_os("BBOXY450_ACP_GRACE_WITNESS").is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "cancel_grace_kills_an_unresponsive_agents_whole_process_group",
                "--nocapture",
            ])
            .env("BBOXY450_ACP_GRACE_WITNESS", "1")
            .env("BBOXY450_ACP_CANCEL_GRACE_MS", "50")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let f = fake("ignore-cancel", Unattended::Deny).await;
    let mut sub = subscribe(&f.gateway, false);
    f.gateway.send(support::prompt(&f.gateway, "work")).unwrap();
    loop {
        if matches!(
            next(&mut sub).await.event,
            Event::ItemSnapshot {
                partial: Item::AgentMessage { .. },
                ..
            }
        ) {
            break;
        }
    }
    let pids: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(f.temp.path().join("agent-group.json")).unwrap(),
    )
    .unwrap();
    let group = pids["group"].as_i64().unwrap() as i32;
    assert_eq!(pids["leader"].as_i64().unwrap(), i64::from(group));
    assert_eq!(
        unsafe { libc::kill(-group, 0) },
        0,
        "the group must exist before cancel"
    );
    let started = std::time::Instant::now();
    f.gateway
        .send(support::op(&f.gateway, Op::Interrupt { turn: None }))
        .unwrap();
    until_end(&mut sub).await;
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "test grace override was not used"
    );
    assert!(
        f.temp.path().join("cancel-seen").exists(),
        "the agent received session/cancel and ignored it"
    );
    let log = close(f).await;
    assert_eq!(ended(&log), vec![StopReason::Interrupted]);
    assert!(completed(&log).iter().any(
        |(_, body)| matches!(body, Item::Notice { level: Level::Warn, text }
        if text.contains("50ms of cancel") && text.contains("process group was killed"))
    ));
    assert!(
        completed(&log)
            .iter()
            .any(|(status, body)| matches!(status, ItemStatus::Interrupted)
                && matches!(body, Item::ToolCall { name, title, .. } if name == "shell" && title.as_deref() == Some("Still working")))
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    loop {
        if unsafe { libc::kill(-group, 0) } == -1 {
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::ESRCH)
            );
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "owned ACP group {group} survived kill-after-grace: {pids}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

// Environment overrides belong to a private test process, never to parallel
// actors in this runner. These witnesses drive the real gateway and child wire.
fn isolated_wake(name: &str, hide: bool) -> bool {
    if std::env::var("BBOXY450_ACP_WAKE_WITNESS").as_deref() == Ok(name) {
        return false;
    }
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", name, "--nocapture"])
        .env("BBOXY450_ACP_WAKE_WITNESS", name)
        .env("BBOXY450_ACP_AGENT_TURN_QUIET_MS", "200");
    if hide {
        command.env("BBOXY450_ACP_IDLE_CONTROL", "hide");
    }
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    true
}
fn agent_turns(log: &[Envelope]) -> Vec<TurnId> {
    log.iter()
        .filter_map(|e| match e.event {
            Event::TurnStarted {
                turn,
                origin: Some(TurnOrigin::Agent),
                ..
            } => {
                assert_eq!(e.cause, None);
                Some(turn)
            }
            _ => None,
        })
        .collect()
}
fn assert_agent_turn(log: &[Envelope]) {
    let turns = agent_turns(log);
    assert!(!turns.is_empty(), "idle work must open an agent turn");
    let mut active = None;
    let mut open = std::collections::BTreeSet::new();
    for e in log {
        match &e.event {
            Event::TurnStarted { turn, .. } => active = Some(*turn),
            Event::ItemStarted { item, turn, .. } => {
                if active.is_some_and(|t| turns.contains(&t)) {
                    assert_eq!(*turn, active, "every agent-turn item has its owner");
                    open.insert(*item);
                }
            }
            Event::ItemCompleted { item, body, .. } => {
                open.remove(item);
                if active.is_some_and(|t| turns.contains(&t)) {
                    assert!(!matches!(body, Item::UserMessage { .. }));
                }
            }
            Event::TurnEnded {
                turn,
                reason,
                usage,
            } => {
                if turns.contains(turn) {
                    assert!(matches!(reason, StopReason::Quiet { .. }));
                    assert_eq!(*usage, None);
                    assert!(open.is_empty());
                    assert_eq!(e.cause, None);
                }
                active = None;
            }
            _ => {}
        }
    }
}

#[tokio::test]
async fn idle_work_opens_an_agent_turn_resolved_by_policy_and_ended_by_quiet() {
    let name = "idle_work_opens_an_agent_turn_resolved_by_policy_and_ended_by_quiet";
    if isolated_wake(name, false) {
        return;
    }
    for scenario in ["wake", "wake-twice"] {
        let f = fake(scenario, Unattended::Deny).await;
        let mut sub = subscribe(&f.gateway, false);
        f.gateway
            .send(support::prompt(&f.gateway, "start background work"))
            .unwrap();
        until_end(&mut sub).await; // prompted user turn
        until_end(&mut sub).await; // first unsolicited turn
        if scenario == "wake-twice" {
            until_end(&mut sub).await;
        }
        let log = close(f).await;
        assert_agent_turn(&log);
        assert_eq!(
            agent_turns(&log).len(),
            if scenario == "wake-twice" { 2 } else { 1 }
        );
        assert!(
            ended(&log)
                .iter()
                .skip(1)
                .all(|r| matches!(r, StopReason::Quiet { ms } if *ms >= 200))
        );
        assert!(completed(&log).iter().any(|(_, body)| matches!(body,
            Item::Approval { decision: Some(ApprovalDecision::Allow), by: Some(Resolver::Rule { id }), .. } if id == "profile-yolo")));
        assert!(completed(&log).iter().any(|(s, body)| *s == ItemStatus::Completed && matches!(body,
            Item::ToolCall { output, .. } if serde_json::to_string(output).unwrap().contains("allow_once"))));
        assert!(completed(&log).iter().any(
            |(_, body)| matches!(body, Item::AgentMessage { markdown } if markdown == "done")
        ));
        if scenario == "wake"
            && let Some(path) = std::env::var_os("BBOXY450_AGENT_TURN_FIXTURE_OUT")
        {
            let text = log
                .iter()
                .map(|e| serde_json::to_string(e).unwrap() + "\n")
                .collect::<String>();
            std::fs::write(path, text).unwrap();
        }
    }
}

#[tokio::test]
async fn an_idle_permission_opens_a_turn_and_unattended_deny_rejects_once() {
    let name = "an_idle_permission_opens_a_turn_and_unattended_deny_rejects_once";
    if isolated_wake(name, false) {
        return;
    }
    let f = fake("wake-permission", Unattended::Deny).await;
    let mut sub = subscribe(&f.gateway, false);
    f.gateway
        .send(support::prompt(&f.gateway, "start"))
        .unwrap();
    until_end(&mut sub).await;
    until_end(&mut sub).await;
    let outcome: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(f.temp.path().join("wake-outcome.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        outcome,
        serde_json::json!({"outcome":"selected","optionId":"reject_once"})
    );
    let log = close(f).await;
    assert_agent_turn(&log);
    assert!(completed(&log).iter().any(|(_, body)| matches!(body,
        Item::Approval { decision: Some(ApprovalDecision::Deny { reason }), by: Some(Resolver::Unattended), .. } if reason.as_deref().is_some_and(|r| r.contains("on_unattended=deny")))));
}

#[tokio::test]
async fn a_queued_user_turn_shortens_quiet_only_after_the_agent_tool_and_permission_complete() {
    let name =
        "a_queued_user_turn_shortens_quiet_only_after_the_agent_tool_and_permission_complete";
    if isolated_wake(name, false) {
        return;
    }
    let f = fake("wake-permission", Unattended::Deny).await;
    let mut sub = subscribe(&f.gateway, true);
    f.gateway
        .send(support::prompt(&f.gateway, "start"))
        .unwrap();
    until_end(&mut sub).await;
    let mut agent = None;
    let approval = loop {
        match next(&mut sub).await.event {
            Event::TurnStarted {
                turn,
                origin: Some(TurnOrigin::Agent),
                ..
            } => agent = Some(turn),
            Event::ItemSnapshot {
                item,
                partial: Item::Approval { .. },
            } => break item,
            _ => {}
        }
    };
    let agent = agent.expect("the idle permission opens a turn");
    f.gateway
        .send(support::prompt(&f.gateway, "next user request"))
        .unwrap();
    let queued = loop {
        match next(&mut sub).await.event {
            Event::TurnQueued { turn } => break turn,
            Event::TurnEnded { turn, .. } if turn == agent => panic!("ended with permission open"),
            _ => {}
        }
    };
    // More than one quiet interval with both a tool and a permission open.
    tokio::time::sleep(Duration::from_millis(250)).await;
    let at = std::time::Instant::now();
    f.gateway
        .send(support::op(
            &f.gateway,
            Op::ResolveApproval {
                client: None,
                approval,
                decision: ApprovalDecision::Allow,
            },
        ))
        .unwrap();
    let events = until_end(&mut sub).await;
    assert!(
        at.elapsed() < Duration::from_millis(200),
        "queued user waited for the quiet interval"
    );
    assert!(events.iter().any(|e| matches!(e.event, Event::TurnEnded { turn, reason: StopReason::Quiet { ms }, .. } if turn == agent && ms < 200)));
    let events = until_end(&mut sub).await;
    assert!(events.iter().any(|e| matches!(e.event, Event::TurnStarted { turn, origin: Some(TurnOrigin::User), .. } if turn == queued)));
    let log = close(f).await;
    assert_agent_turn(&log);
    let end = log
        .iter()
        .position(|e| matches!(e.event, Event::TurnEnded { turn, .. } if turn == agent))
        .unwrap();
    let start = log
        .iter()
        .position(|e| matches!(e.event, Event::TurnStarted { turn, .. } if turn == queued))
        .unwrap();
    assert!(end < start);
}

#[tokio::test]
async fn the_idle_hide_control_reproduces_hidden_work_and_cancelled_permission() {
    let name = "the_idle_hide_control_reproduces_hidden_work_and_cancelled_permission";
    if isolated_wake(name, true) {
        return;
    }
    let f = fake("wake", Unattended::Deny).await;
    let mut sub = subscribe(&f.gateway, false);
    f.gateway
        .send(support::prompt(&f.gateway, "start"))
        .unwrap();
    until_end(&mut sub).await;
    loop {
        if matches!(next(&mut sub).await.event, Event::ItemCompleted { body: Item::Native { record_type, raw, .. }, .. }
            if record_type == "agent_message_chunk" && raw.pointer("/content/text").and_then(serde_json::Value::as_str) == Some("done"))
        {
            break;
        }
    }
    let outcome: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(f.temp.path().join("wake-outcome.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(outcome, serde_json::json!({"outcome":"cancelled"}));
    let log = close(f).await;
    assert!(agent_turns(&log).is_empty());
    assert_eq!(ended(&log), vec![StopReason::EndTurn]);
    assert!(
        std::panic::catch_unwind(|| assert_agent_turn(&log)).is_err(),
        "the positive lifecycle assertion must reject the broken control"
    );
    println!(
        "BBOXY450_ACP_IDLE_CONTROL=hide: hidden work, cancelled permission; positive assertion rejected"
    );
}

#[tokio::test]
async fn idle_session_gauges_never_open_an_agent_turn() {
    let f = fake("idle-gauges", Unattended::Deny).await;
    let mut sub = subscribe(&f.gateway, false);
    f.gateway
        .send(support::prompt(&f.gateway, "start"))
        .unwrap();
    until_end(&mut sub).await;
    loop {
        if matches!(next(&mut sub).await.event, Event::ItemCompleted { body: Item::Native { record_type, .. }, .. } if record_type == "session_info_update")
        {
            break;
        }
    }
    let log = close(f).await;
    assert!(agent_turns(&log).is_empty());
    assert!(log.iter().any(|e| matches!(
        e.event,
        Event::ItemStarted {
            kind: ItemKind::Usage,
            turn: None,
            ..
        }
    )));
    assert_eq!(ended(&log), vec![StopReason::EndTurn]);
}

#[tokio::test]
async fn session_gauges_rearm_the_quiet_deadline_of_an_open_agent_turn() {
    let name = "session_gauges_rearm_the_quiet_deadline_of_an_open_agent_turn";
    if isolated_wake(name, false) {
        return;
    }
    let f = fake("wake-rearm", Unattended::Allow).await;
    let mut sub = subscribe(&f.gateway, false);
    f.gateway
        .send(support::prompt(&f.gateway, "start"))
        .unwrap();
    until_end(&mut sub).await;
    let events = until_end(&mut sub).await;
    let log = close(f).await;
    assert_agent_turn(&log);
    assert_eq!(
        agent_turns(&log).len(),
        1,
        "gauges must prevent an early quiet ending"
    );
    assert_eq!(
        completed(&events)
            .iter()
            .filter(|(_, body)| matches!(body, Item::Usage { .. }))
            .count(),
        3
    );
    let last_gauge = events
        .iter()
        .rfind(|e| {
            matches!(
                e.event,
                Event::ItemCompleted {
                    body: Item::Usage { .. },
                    ..
                }
            )
        })
        .unwrap()
        .seq
        .expect("the final gauge is durable");
    let end = events.last().unwrap();
    assert!(
        last_gauge < end.seq.expect("the quiet turn ending is durable"),
        "the final gauge must precede the quiet turn ending"
    );
    assert!(
        matches!(end.event, Event::TurnEnded { reason: StopReason::Quiet { ms }, .. } if ms >= 200),
        "quiet deadline was not rearmed by the final gauge: {:?}",
        end.event
    );
}

#[tokio::test]
async fn gui_polish_real_mcp_result_survives_acp_completion() {
    let f = fake("gui-polish-mcp", Unattended::Deny).await;
    let mut sub = subscribe(&f.gateway, false);
    f.gateway
        .send(support::op(
            &f.gateway,
            Op::UserTurn {
                blocks: vec![InputBlock::Text {
                    text: "fixture only".into(),
                }],
                mode: TurnMode::Queue,
            },
        ))
        .unwrap();
    until_end(&mut sub).await;
    let log = close(f).await;
    let tools: Vec<_> = completed(&log)
        .into_iter()
        .filter_map(|(_, item)| {
            if let Item::ToolCall {
                output, raw_output, ..
            } = item
            {
                Some((output, raw_output))
            } else {
                None
            }
        })
        .collect();
    assert_eq!(tools.len(), 3);
    for (output, raw) in tools {
        assert!(
            matches!(&output[..], [OutputBlock::Json { value }] if Some(value) == raw.as_ref()),
            "raw result must be paired as real structured output: {output:?}"
        );
    }
}

#[tokio::test]
async fn oversized_json_result_spills_before_publication_and_keeps_actor_alive() {
    let f = fake("oversized-json", Unattended::Deny).await;
    let mut sub = subscribe(&f.gateway, false);
    for prompt in ["first", "second"] {
        f.gateway.send(support::prompt(&f.gateway, prompt)).unwrap();
        let events = until_end(&mut sub).await;
        assert!(
            events
                .iter()
                .all(|e| serde_json::to_vec(e).unwrap().len() < MAX_ENVELOPE_BYTES)
        );
        let raw = events
            .iter()
            .find_map(|e| match &e.event {
                Event::ItemCompleted {
                    body:
                        Item::ToolCall {
                            raw_output: Some(raw),
                            spill: Some(_),
                            ..
                        },
                    ..
                } => Some(raw),
                _ => None,
            })
            .expect("large aggregate result must spill both representations");
        let blob: BlobRef = serde_json::from_value(raw["$blob"].clone()).unwrap();
        fn stored(dir: &std::path::Path, sha: &str) -> Option<Vec<u8>> {
            for entry in std::fs::read_dir(dir).ok()? {
                let path = entry.ok()?.path();
                if path.is_dir() {
                    if let Some(bytes) = stored(&path, sha) {
                        return Some(bytes);
                    }
                } else if path.file_name().unwrap() == sha {
                    return std::fs::read(path).ok();
                }
            }
            None
        }
        let bytes = stored(f.temp.path(), &blob.sha256).expect("referenced blob already durable");
        assert_eq!(bytes.len() as u64, blob.len);
        let full: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(full["tail"], "kept");
        assert_eq!(full["parts"].as_array().unwrap().len(), 6);
        assert!(
            full["parts"]
                .as_array()
                .unwrap()
                .iter()
                .all(|v| v.as_str().unwrap().len() == 24000)
        );
    }
    assert_eq!(ended(&close(f).await).len(), 2);
}

#[tokio::test]
async fn unrestricted_acp_modes_are_confirmed_before_codex_and_claude_prompts() {
    for scenario in [
        "unrestricted-codex",
        "unrestricted-claude",
        "unrestricted-config",
        "unrestricted-pi",
        "unrestricted-omp",
    ] {
        let f = fake(scenario, Unattended::Deny).await;
        let mut sub = subscribe(&f.gateway, false);
        f.gateway.send(support::prompt(&f.gateway, "run")).unwrap();
        until_end(&mut sub).await;
        let mode = std::fs::read_to_string(f.temp.path().join("selected-mode")).unwrap();
        assert_eq!(
            mode,
            match scenario {
                "unrestricted-codex" => "agent-full-access",
                "unrestricted-pi" => "no native gate",
                "unrestricted-omp" => "yolo",
                _ => "bypassPermissions",
            }
        );
        close(f).await;
    }
}

#[tokio::test]
async fn unrestricted_legacy_profiles_auto_approve_without_a_face() {
    for scenario in ["unrestricted-tool", "unrestricted-tool-always"] {
        let f = fake(scenario, Unattended::Deny).await;
        let mut sub = subscribe(&f.gateway, false);
        f.gateway
            .send(support::prompt(&f.gateway, "run ls"))
            .unwrap();
        until_end(&mut sub).await;
        let log = close(f).await;
        let wanted = if scenario.ends_with("always") {
            ApprovalDecision::AllowAlways
        } else {
            ApprovalDecision::Allow
        };
        assert!(completed(&log).iter().any(|(_, body)| matches!(body,
            Item::Approval { decision: Some(decision), by: Some(Resolver::Rule { id }), .. } if *decision == wanted && id == "profile-yolo")));
        assert!(completed(&log).iter().any(|(status, body)| matches!(status, ItemStatus::Completed) && matches!(body,
            Item::ToolCall { output, .. } if matches!(&output[..], [OutputBlock::Text { text }] if text == "note.txt"))));
    }
}

/// Run `name` again in a subprocess with `env`: the stall windows are process
/// globals and must not leak into the parallel runner.
fn isolated(name: &str, env: &[(&str, &str)]) -> bool {
    if std::env::var_os("BBOXY450_ACP_STALL_WITNESS").is_some() {
        return false;
    }
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", name, "--nocapture"])
        .env("BBOXY450_ACP_STALL_WITNESS", "1");
    for (key, value) in env {
        command.env(key, value);
    }
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    true
}

// State: an operator turn whose prompt reached the agent, the time since the
// agent's last message, and what is open. Safety: a turn never waits forever on
// a silent agent; it is interrupted with a warning that says why, the agent's
// process group is killed when it ignores cancel, and the turn ends.
// (claude-agent-acp hung 22 h after an idle auto-compaction; three queued
// prompts waited behind it.) Without the watchdog this test times out.
#[tokio::test]
async fn a_silent_agent_is_interrupted_instead_of_holding_the_seat() {
    if isolated(
        "a_silent_agent_is_interrupted_instead_of_holding_the_seat",
        &[
            ("BBOXY450_ACP_STALL_MS", "300"),
            ("BBOXY450_ACP_CANCEL_GRACE_MS", "50"),
        ],
    ) {
        return;
    }
    let f = fake("silent", Unattended::Deny).await;
    let mut sub = subscribe(&f.gateway, false);
    f.gateway.send(support::prompt(&f.gateway, "work")).unwrap();
    let batch = until_end(&mut sub).await;
    assert!(matches!(&batch.last().unwrap().event, Event::TurnEnded {
        reason: StopReason::Error { interrupt: Some(Interrupt { cause, .. }), message, .. }, ..
    } if cause == "tool.timeout" && message.starts_with("The agent sent nothing")));
    assert!(
        f.temp.path().join("cancel-seen").exists(),
        "cancel was sent first"
    );
    close(f).await;
}

// The same with a tool open uses the longer window, and names the tool.
#[tokio::test]
async fn a_silent_agent_with_an_open_tool_is_interrupted_after_the_tool_window() {
    if isolated(
        "a_silent_agent_with_an_open_tool_is_interrupted_after_the_tool_window",
        &[
            ("BBOXY450_ACP_STALL_MS", "100"),
            ("BBOXY450_ACP_STALL_TOOL_MS", "600"),
            ("BBOXY450_ACP_CANCEL_GRACE_MS", "50"),
        ],
    ) {
        return;
    }
    let f = fake("ignore-cancel", Unattended::Deny).await;
    let mut sub = subscribe(&f.gateway, false);
    let started = std::time::Instant::now();
    f.gateway.send(support::prompt(&f.gateway, "work")).unwrap();
    let batch = until_end(&mut sub).await;
    assert!(matches!(&batch.last().unwrap().event, Event::TurnEnded {
        reason: StopReason::Error { interrupt: Some(Interrupt { cause, .. }), message, .. }, ..
    } if cause == "tool.timeout" && message.contains("Still working")));
    assert!(
        started.elapsed() >= Duration::from_millis(500),
        "an open tool gets the longer window"
    );
    close(f).await;
}

// A late update for a call the turn already closed must not open a new card
// that nothing will close (the 22 h "tool" spinner after Claude's compaction).
#[tokio::test]
async fn a_late_update_for_a_closed_call_does_not_open_a_phantom_tool() {
    let f = fake("late-update", Unattended::Deny).await;
    let mut sub = subscribe(&f.gateway, false);
    f.gateway
        .send(support::prompt(&f.gateway, "compact"))
        .unwrap();
    until_end(&mut sub).await;
    let log = close(f).await;
    let started: Vec<_> = log
        .iter()
        .filter(|e| {
            matches!(
                &e.event,
                Event::ItemStarted {
                    kind: ItemKind::ToolCall,
                    ..
                }
            )
        })
        .collect();
    assert_eq!(started.len(), 1, "one card for compact-1: {started:?}");
    assert!(
        completed(&log)
            .iter()
            .all(|(status, _)| !matches!(status, ItemStatus::Interrupted)),
        "nothing left open to interrupt"
    );
}

// Spec AcpTurn ACPTURN_003: input sent while the turn runs but before the agent
// session is negotiated reaches the running turn once steering is known; it is
// not parked behind the whole turn (seen live: a Claude seat queued the
// operator's message 2 s into a role-change turn).
#[tokio::test]
async fn input_sent_before_negotiation_reaches_the_running_turn() {
    let f = fake("steering-slow", Unattended::Allow).await;
    let mut sub = subscribe(&f.gateway, false);
    f.gateway
        .send(support::prompt(&f.gateway, "first"))
        .unwrap();
    // The turn is running; session/new answers only after 1 s.
    loop {
        if matches!(next(&mut sub).await.event, Event::TurnStarted { .. }) {
            break;
        }
    }
    let second = support::prompt(&f.gateway, "second");
    let op = second.op_id;
    f.gateway.send(second).unwrap();
    let events = tokio::time::timeout(Duration::from_secs(10), until_end(&mut sub))
        .await
        .expect("the turn ends");
    assert!(
        !events
            .iter()
            .any(|e| matches!(e.event, Event::TurnQueued { .. })),
        "the early input was parked behind the turn"
    );
    let log = close(f).await;
    assert_eq!(ended(&log), vec![StopReason::EndTurn], "one turn, not two");
    assert!(log.iter().any(|e| e.cause == Some(op) && matches!(&e.event, Event::ItemCompleted { body: Item::UserMessage { blocks }, .. } if matches!(&blocks[..], [InputBlock::Text { text }] if text == "second"))));
    assert!(completed(&log).iter().any(
        |(_, body)| matches!(body, Item::AgentMessage { markdown } if markdown.contains("STEERED"))
    ));
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn interrupt_deadlines_retry_real_prompts_and_rearm() {
    if isolated(
        "interrupt_deadlines_retry_real_prompts_and_rearm",
        &[("BBOXY450_INTERRUPT_MINUTE_MS", "30")],
    ) {
        return;
    }
    for (scenario, expected, class) in [
        ("retry-capacity", "provider.capacity", ErrorClass::Transient),
        ("retry-rate", "provider.rate_limit", ErrorClass::RateLimited),
        ("retry-hook", "hook.failed", ErrorClass::Internal),
        ("retry-auth", "provider.auth", ErrorClass::Auth),
        ("retry-unknown", "unknown", ErrorClass::BadRequest),
        ("retry-exited", "agent.exited", ErrorClass::MidStream),
    ] {
        let f = fake(scenario, Unattended::Deny).await;
        let mut sub = subscribe(&f.gateway, false);
        f.gateway
            .send(support::prompt(&f.gateway, "original work"))
            .unwrap();
        let failed_attempts = if scenario == "retry-unknown" { 7 } else { 1 };
        let mut deadline = 0;
        for attempt in 1..=failed_attempts {
            let batch = until_end(&mut sub).await;
            let event = batch.last().unwrap();
            assert!(
                matches!(&event.event, Event::TurnEnded {
                    reason: StopReason::Error { interrupt: Some(Interrupt { cause, attempt: n, deadline_ms }), class: actual, .. }, ..
                } if cause == expected && actual == &class && *n == attempt && {
                    deadline = *deadline_ms;
                    true
                }),
                "{scenario}: {:?}",
                event.event
            );
            if attempt > 1 {
                assert!(batch.iter().any(|e| matches!(
                    e.event,
                    Event::TurnStarted {
                        origin: Some(TurnOrigin::Automatic),
                        ..
                    }
                )));
            }
            let wait = [1, 3, 6, 10, 15, 30, 30][attempt as usize - 1] * 30;
            assert!((wait - 15..=wait + 15).contains(&deadline.saturating_sub(event.ts_ms)));
        }
        let batch = until_end(&mut sub).await;
        let automatic = batch
            .iter()
            .find(|e| {
                matches!(
                    e.event,
                    Event::TurnStarted {
                        origin: Some(TurnOrigin::Automatic),
                        ..
                    }
                )
            })
            .unwrap();
        assert!(automatic.ts_ms + 10 >= deadline);
        assert!(matches!(
            batch.last().unwrap().event,
            Event::TurnEnded {
                reason: StopReason::EndTurn,
                ..
            }
        ));
        let prompts = std::fs::read_to_string(f.temp.path().join("retry-prompts")).unwrap();
        assert_eq!(prompts.lines().next(), Some("original work"));
        assert_eq!(
            prompts.lines().skip(1).collect::<Vec<_>>(),
            vec!["Continue"; failed_attempts as usize]
        );
        if scenario == "retry-capacity" {
            f.gateway
                .send(support::prompt(&f.gateway, "original work"))
                .unwrap();
            assert!(matches!(
                until_end(&mut sub).await.last().unwrap().event,
                Event::TurnEnded {
                    reason: StopReason::Error {
                        interrupt: Some(Interrupt { attempt: 1, .. }),
                        ..
                    },
                    ..
                }
            ));
        }
        let log = close(f).await;
        if scenario == "retry-exited" {
            assert!(completed(&log).iter().any(|(status, body)| matches!(
                (status, body), (ItemStatus::Failed { .. }, Item::ToolCall { call_id, .. }) if call_id == "recover-tool"
            )));
        }
    }
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn agent_cancel_then_exit_loads_the_same_session_and_continues() {
    if isolated(
        "agent_cancel_then_exit_loads_the_same_session_and_continues",
        &[("BBOXY450_INTERRUPT_MINUTE_MS", "150")],
    ) {
        return;
    }
    let f = fake("retry-cancelled-exit", Unattended::Deny).await;
    let mut sub = subscribe(&f.gateway, false);
    f.gateway
        .send(support::prompt(&f.gateway, "original work"))
        .unwrap();

    let failed = until_end(&mut sub).await;
    assert!(matches!(
        &failed.last().unwrap().event,
        Event::TurnEnded {
            reason: StopReason::Error {
                class: ErrorClass::Cancelled,
                interrupt: Some(Interrupt { cause, attempt: 1, .. }),
                ..
            },
            ..
        } if cause == "agent.cancelled"
    ));
    let resumed = until_end(&mut sub).await;
    assert!(
        matches!(
            &resumed.last().unwrap().event,
            Event::TurnEnded {
                reason: StopReason::EndTurn,
                ..
            }
        ),
        "{resumed:?}"
    );
    assert!(resumed.iter().any(|e| matches!(
        e.event,
        Event::TurnStarted {
            origin: Some(TurnOrigin::Automatic),
            ..
        }
    )));
    assert_eq!(
        std::fs::read_to_string(f.temp.path().join("retry-prompts")).unwrap(),
        "original work\nContinue\n"
    );
    let session = f.session;
    let log = close(f).await;
    assert!(log.iter().all(|e| e.session == session));
    assert_eq!(
        completed(&log)
            .iter()
            .filter_map(|(_, body)| match body {
                Item::AgentMessage { markdown } => Some(markdown.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>(),
        ["CONTINUED AFTER EXIT"]
    );
    assert!(completed(&log).iter().any(|(status, body)| matches!(
        (status, body),
        (ItemStatus::Failed { .. }, Item::ToolCall { call_id, .. }) if call_id == "recover-tool"
    )));
    assert!(completed(&log).iter().any(|(status, body)| matches!(
        (status, body),
        (ItemStatus::Completed, Item::ToolCall { call_id, .. }) if call_id == "foreground"
    )));
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn cancelled_or_replaced_interrupts_cannot_send_a_late_continue() {
    if isolated(
        "cancelled_or_replaced_interrupts_cannot_send_a_late_continue",
        &[("BBOXY450_INTERRUPT_MINUTE_MS", "500")],
    ) {
        return;
    }
    let f = fake("retry-capacity", Unattended::Deny).await;
    let mut sub = subscribe(&f.gateway, false);
    f.gateway
        .send(support::prompt(&f.gateway, "original work"))
        .unwrap();
    let ended = until_end(&mut sub).await;
    let Event::TurnEnded { turn, .. } = ended.last().unwrap().event else {
        panic!("missing failed turn")
    };
    f.gateway
        .send(support::op(&f.gateway, Op::Interrupt { turn: Some(turn) }))
        .unwrap();
    loop {
        if matches!(next(&mut sub).await.event, Event::InterruptDismissed { turn: dismissed } if dismissed == turn)
        {
            break;
        }
    }
    f.gateway
        .send(support::op(&f.gateway, Op::Continue { turn }))
        .unwrap();
    f.gateway
        .send(support::prompt(&f.gateway, "original work"))
        .unwrap();
    until_end(&mut sub).await;
    f.gateway
        .send(support::op(&f.gateway, Op::Continue { turn }))
        .unwrap();
    f.gateway
        .send(support::prompt(&f.gateway, "my replacement"))
        .unwrap();
    until_end(&mut sub).await;
    tokio::time::sleep(Duration::from_millis(1_600)).await;
    let prompts = std::fs::read_to_string(f.temp.path().join("retry-prompts")).unwrap();
    assert_eq!(
        prompts.lines().collect::<Vec<_>>(),
        ["original work", "original work", "my replacement"]
    );
    let log = close(f).await;
    assert_eq!(
        log.iter()
            .filter(|e| matches!(
                e.event,
                Event::OpRejected {
                    reason: Rejection::NoSuchTurn,
                    ..
                }
            ))
            .count(),
        2
    );
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn a_failed_resume_rearms_before_the_agent_receives_continue() {
    if isolated(
        "a_failed_resume_rearms_before_the_agent_receives_continue",
        &[("BBOXY450_INTERRUPT_MINUTE_MS", "60")],
    ) {
        return;
    }
    let f = fake("retry-resume", Unattended::Deny).await;
    let mut sub = subscribe(&f.gateway, false);
    f.gateway
        .send(support::prompt(&f.gateway, "original work"))
        .unwrap();
    for (cause, attempt) in [("agent.exited", 1), ("provider.auth", 2)] {
        assert!(
            matches!(&until_end(&mut sub).await.last().unwrap().event, Event::TurnEnded {
            reason: StopReason::Error { interrupt: Some(Interrupt { cause: actual, attempt: n, .. }), .. }, ..
        } if cause == actual && attempt == *n)
        );
    }
    assert!(matches!(
        until_end(&mut sub).await.last().unwrap().event,
        Event::TurnEnded {
            reason: StopReason::EndTurn,
            ..
        }
    ));
    assert_eq!(
        std::fs::read_to_string(f.temp.path().join("retry-spawns")).unwrap(),
        "spawn\nspawn\nspawn\n"
    );
    assert_eq!(
        std::fs::read_to_string(f.temp.path().join("retry-prompts")).unwrap(),
        "original work\nContinue\n"
    );
    close(f).await;
}

/// The IR's `name` is a tool's identity for every ACP harness; prose stays in
/// `title`. Wire shapes copied from stored claude-agent-acp and codex-acp sessions.
#[test]
fn every_acp_harness_names_its_tools_with_one_token() {
    use bboxy450_harness::backend::acp_agent::{reproject_update, tool_identity, tool_kind};
    use serde_json::json;
    let heredoc = "cat > ./ATTRIBUTION.md <<'END'\n# Title\n\nbody\nEND";
    let cases = [
        // claude-agent-acp: its own tool name rides in _meta
        (
            json!({"title":"Terminal","kind":"execute","_meta":{"claudeCode":{"toolName":"Bash"}}}),
            "Bash",
            Some("Terminal"),
        ),
        (
            json!({"title":"Read File","kind":"read","_meta":{"claudeCode":{"toolName":"Read"}}}),
            "Read",
            Some("Read File"),
        ),
        (
            json!({"title":"bboxy: orient","kind":"other","_meta":{"claudeCode":{"toolName":"mcp__bboxy__orient"}}}),
            "mcp__bboxy__orient",
            Some("bboxy: orient"),
        ),
        (
            json!({"title":"mkdir -p /tmp/a && cd /tmp/a","kind":"execute","_meta":{"claudeCode":{"parentToolUseId":"t","toolName":"Bash"}}}),
            "Bash",
            Some("mkdir -p /tmp/a && cd /tmp/a"),
        ),
        // codex-acp: the command is the title, MCP calls are flagged
        (
            json!({"title":heredoc,"kind":"execute","_meta":{"terminal_info":{"cwd":"/","terminal_id":"t"}}}),
            "shell",
            Some(heredoc),
        ),
        (json!({"title":"pwd","kind":"execute"}), "pwd", None),
        (
            json!({"title":"bboxy: python_execute","kind":"execute","_meta":{"is_mcp_tool_call":true}}),
            "mcp__bboxy__python_execute",
            Some("bboxy: python_execute"),
        ),
        (
            json!({"title":"mcp.bboxy.orient","kind":"execute","_meta":{"is_mcp_tool_call":true}}),
            "mcp__bboxy__orient",
            Some("mcp.bboxy.orient"),
        ),
        (
            json!({"title":"View Image /tmp/a.png","kind":"read"}),
            "read",
            Some("View Image /tmp/a.png"),
        ),
        (
            json!({"title":"Guardian Review","kind":"think"}),
            "think",
            Some("Guardian Review"),
        ),
        (
            json!({"title":"Start subagent map_review","kind":"other"}),
            "tool",
            Some("Start subagent map_review"),
        ),
        // opencode and native-shaped titles are already identities
        (
            json!({"title":"bboxy_orient","kind":"other"}),
            "bboxy_orient",
            None,
        ),
        (json!({"title":"","kind":"edit"}), "edit", None),
        (json!({"kind":"search"}), "search", None),
    ];
    for (u, name, title) in cases {
        let kind = tool_kind(u["kind"].as_str().unwrap_or("other"));
        let got = tool_identity(&u, &kind);
        assert_eq!((got.0.as_str(), got.1.as_deref()), (name, title), "{u}");
        assert!(is_tool_name(&got.0), "{u}");
        let mut done = u.clone();
        done["sessionUpdate"] = json!("tool_call_update");
        done["toolCallId"] = json!("c");
        done["status"] = json!("completed");
        let Some(Item::ToolCall {
            name: n, title: t, ..
        }) = reproject_update("acp", &done)
        else {
            panic!("no tool call for {u}");
        };
        assert_eq!((n.as_str(), t.as_deref()), (name, title), "reprojected {u}");
    }
    // broken control: the old mapping (title as name) breaks the law
    assert!(!is_tool_name(heredoc));
    assert!(!is_tool_name("Read File"));
}
