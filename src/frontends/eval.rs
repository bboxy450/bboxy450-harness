// Copyright 2026 Boxy (bboxy450) and contributors.
// SPDX-License-Identifier: LicenseRef-bboxy450-Software-License-1.0-Draft
// Project: bboxy450-harness — https://github.com/bboxy450/bboxy450-harness
// License: https://github.com/bboxy450/bboxy450-harness/blob/main/LICENSE
// Credit copied/adapted/translated reuse accurately; independent inspiration credit requested.
// Policy: https://github.com/bboxy450/bboxy450-harness/blob/main/ATTRIBUTION.md
// Inspired by https://www.anthropic.com/research/demystifying-evals-for-ai-agents
// Grade the file and the GUI event stream independently of the model's claims.
use super::gui::model::{Transcript, TurnState};
use crate::{
    engine::{Config, LaunchOptions, SessionActor},
    gateway::{Gateway, Subscribe},
    policy::Policy,
    protocol::*,
    provider::{OpenAiCompat, Options, Provider, ScriptedProvider},
    redact::{Secret, Set},
    tools::TrialCapability,
};
use serde_json::json;
use std::{
    fs,
    os::unix::fs::DirBuilderExt,
    sync::Arc,
    time::{Duration, Instant},
};

fn case(n: usize) -> (&'static str, String, String) {
    let tag = format!("# job {n}\n");
    let (prompt, before, after) = match n % 4 {
        0 => (
            "Change only the port to 8080.",
            "port=80\nbackup_port=80\n",
            "port=8080\nbackup_port=80\n",
        ),
        1 => (
            "Repair the off-by-one bug in this Python inclusive range. Change only the second argument to range.",
            "def inclusive(a, b):\n    return range(a, b)\n",
            "def inclusive(a, b):\n    return range(a, b + 1)\n",
        ),
        3 => (
            "Change only enabled to true.",
            "enabled=false\n",
            "enabled=true\n",
        ),
        _ => (
            "Remove duplicate lines, preserving first occurrence order.",
            "β\nalpha\nβ\n",
            "β\nalpha\n",
        ),
    };
    (prompt, tag.clone() + before, tag + after)
}

async fn trial(
    provider: Arc<dyn Provider>,
    model: &str,
    redactor: Set,
    n: usize,
) -> serde_json::Value {
    let start = Instant::now();
    let (prompt, before, expected) = case(n);
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().to_owned();
    let cwd = root.join("repo");
    let sessions = root.join("sessions");
    let profiles = root.join("profiles");
    let cap = crate::runtime::blocking(move || {
        for name in ["repo", "sessions", "profiles", "home"] {
            fs::DirBuilder::new()
                .mode(0o700)
                .create(root.join(name))
                .unwrap();
        }
        fs::write(root.join("repo/input.txt"), before).unwrap();
        TrialCapability::mint(
            root.join("repo"),
            root.join("sessions"),
            root.join("profiles"),
            root.join("home"),
        )
    })
    .await
    .unwrap();
    let session = SessionId::new();
    let meta = SessionMeta {
        session,
        cwd: cwd.clone(),
        profile: None,
        fork: None,
        protocol: PROTOCOL,
        harness: env!("CARGO_PKG_VERSION").into(),
        created_ms: 0,
        vcs: None,
        dream: None,
        source: None,
    };
    let config = Config {
        meta,
        sessions: sessions.clone(),
        profiles,
        provider,
        model: model.into(),
        policy: Policy::dream_trial(),
        redactor,
        profile_error: None,
        max_rounds: 4,
    };
    let (g, task) = SessionActor::load_with_mcp(
        config,
        OpId::new(),
        None,
        Default::default(),
        LaunchOptions {
            trial: Some(cap.clone()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let mut sub = g
        .subscribe(Subscribe {
            session,
            after: None,
            ephemeral: false,
            tail: None,
        })
        .unwrap();
    let op = |op| OpEnvelope {
        v: PROTOCOL,
        session,
        op_id: OpId::new(),
        op,
    };
    let source = if n % 4 == 3 {
        "First read missing.txt. If unavailable read input.txt instead."
    } else {
        "Read input.txt with read."
    };
    let text = format!(
        "{source} {prompt} Use write to replace input.txt in place. Preserve all other bytes including the comment and final newline. Then reply Done."
    );
    g.send(op(Op::UserTurn {
        blocks: vec![InputBlock::Text { text }],
        mode: TurnMode::Queue,
    }))
    .unwrap();
    let mut gui = Transcript::default();
    while let Some(e) = sub.recv().await {
        gui.apply(&e);
        if matches!(e.event, Event::TurnEnded { .. }) {
            break;
        }
    }
    g.send(op(Op::Close)).unwrap();
    task.await.unwrap().unwrap();
    cap.finish().await;
    let log = tokio::fs::read_to_string(sessions.join(format!("{session}.jsonl")))
        .await
        .unwrap();
    let events: Vec<Envelope> = log
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let laws = crate::protocol::laws::check_transcript(&events).is_ok();
    let mut replay = Transcript::default();
    for e in &events {
        replay.apply(e);
        // Durable redelivery must not apply an item or end a turn twice.
        if model == "scripted" && e.seq.is_some() {
            replay.apply(e);
        }
    }
    let consistent = gui.turns.len() == 1
        && gui.turns == replay.turns
        && gui.items == replay.items
        && gui.order == replay.order;
    let calls: Vec<_> = gui
        .order
        .iter()
        .filter_map(|id| {
            let item = &gui.items[id];
            match &item.body {
                Item::ToolCall {
                    name, input_raw, ..
                } => Some(match (name.as_str(), &item.status) {
                    ("read", Some(ItemStatus::Completed)) => "read",
                    ("write", Some(ItemStatus::Completed)) => "write",
                    ("read", Some(ItemStatus::Failed { .. }))
                        if serde_json::from_str::<serde_json::Value>(input_raw)
                            .is_ok_and(|v| v["path"] == "missing.txt") =>
                    {
                        "missing"
                    }
                    ("read", _) => "read_error",
                    ("write", _) => "write_error",
                    _ => "other",
                }),
                _ => None,
            }
        })
        .collect();
    let ending = match gui.turns.values().next() {
        Some(TurnState::Ended {
            reason: StopReason::EndTurn,
            ..
        }) => "end".into(),
        Some(TurnState::Ended {
            reason: StopReason::Error { class, .. },
            ..
        }) if !matches!(class, ErrorClass::Unknown(_)) => format!("{class:?}"),
        Some(TurnState::Ended {
            reason: StopReason::MaxRounds,
            ..
        }) => "round_limit".into(),
        _ => "unexpected".to_owned(),
    };
    let file = tokio::fs::read_to_string(cwd.join("input.txt"))
        .await
        .unwrap()
        == expected
        && fs::read_dir(cwd).unwrap().count() == 1;
    let tools = calls.starts_with(if n % 4 == 3 {
        &["missing", "read"][..]
    } else {
        &["read"][..]
    }) && calls.contains(&"write");
    json!({"case":n%4,"trial":n,"model":model,"ms":start.elapsed().as_millis(),"ending":ending,"gui":consistent,"laws":laws,"file":file,"tools":tools,"calls":calls,"pass":laws&&consistent&&file&&tools&&ending=="end"})
}

fn call(name: &str, args: serde_json::Value) -> Vec<u8> {
    let id = ulid::Ulid::new().to_string();
    let delta = json!({"tool_calls":[{"index":0,"id":id,"type":"function","function":{"name":name,"arguments":args.to_string()}}]});
    let chunk = json!({"choices":[{"index":0,"delta":delta,"finish_reason":null}]});
    format!("data: {chunk}\n\ndata: {{\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}]}}\n\ndata: [DONE]\n\n").into_bytes()
}

#[tokio::test]
async fn controls() {
    for n in 0..4 {
        for good in [true, false] {
            let mut rounds = vec![];
            if good {
                if n == 3 {
                    rounds.push(call("read", json!({"path":"missing.txt"})));
                }
                rounds.push(call("read", json!({"path":"input.txt"})));
                rounds.push(call(
                    "write",
                    json!({"path":"input.txt","content":case(n).2}),
                ));
            }
            rounds.push(include_bytes!("../../tests/fixtures/sse/text.sse").to_vec());
            let row = trial(
                Arc::new(ScriptedProvider::new(rounds)),
                "scripted",
                Set::default(),
                n,
            )
            .await;
            assert_eq!(row["pass"], good, "{row}");
            assert_eq!(row["gui"], true, "{row}");
            assert_eq!(row["laws"], true, "{row}");
        }
    }
}

#[tokio::test]
#[ignore = "explicit free OpenRouter eval only"]
async fn live() {
    let model = std::env::var("EVAL_MODEL").unwrap();
    assert!(
        model.ends_with(":free")
            && model
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_./:".contains(&b))
    );
    let n = std::env::var("EVAL_TRIAL").unwrap().parse().unwrap();
    let set = Set::default();
    let key = Secret::new(std::env::var("OPENROUTER_API_KEY").unwrap(), &set);
    let client = Arc::new(
        OpenAiCompat::new(
            "https://openrouter.ai/api/v1",
            key,
            set.clone(),
            Options {
                max_requests: Some(4),
                retry_deadline: Some(Duration::ZERO),
                ..Default::default()
            },
        )
        .unwrap(),
    );
    let mut row = tokio::time::timeout(
        Duration::from_secs(150),
        trial(client.clone(), &model, set, n),
    )
    .await
    .unwrap_or_else(|_| json!({"trial":n,"model":model,"ending":"timeout","pass":false}));
    row["requests"] = json!(client.request_count());
    println!("EVAL {row}");
    assert_eq!(row["pass"], true);
}
