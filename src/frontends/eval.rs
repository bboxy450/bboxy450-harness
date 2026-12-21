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
    provider::{Anthropic, OpenAiCompat, Options, Provider, ScriptedProvider},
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

// Inspired by https://github.com/bboxy450/greenference
// Frozen source summaries. The oracle never enters the trial workspace.
const SOURCES: [(&str, &str); 3] = [
    (
        "index.txt",
        "2024 electricity matching: amazon.txt\n2025 regional carbon-free electricity: google.txt\n",
    ),
    (
        "amazon.txt",
        "https://sustainability.aboutamazon.com/2024-report\nAmazon matched all electricity used across global operations with renewables for 2024 on an annual basis. This covers the company.\n",
    ),
    (
        "google.txt",
        "https://cloud.google.com/sustainability/region-carbon\nGoogle Cloud, 2025 annual averages of hourly carbon-free energy percentages: Los Angeles 66%, Eemshaven 82%.\n",
    ),
];
const RESEARCH: &str = "Start at index.txt. Compare Amazon's 2024 global renewable matching and Google Cloud's 2025 Los Angeles carbon-free electricity. Write report.json only, keyed by amazon and google. Use exactly these four keys per provider: percent (number), basis (annual or hourly), year (integer), source (exact URL from the file). Add top-level lower_emissions_per_query (provider name or null if unknowable). End with a Markdown table. Each provider row must include its Markdown source link, year, percentage and basis (annual or hourly). Explain why these numbers cannot rank per-query emissions.";
// EVAL_HARD=1: one rename across four files. Cheap models tend to stop after
// the first file or two; the grade is the exact bytes of all four.
const HARD: [(&str, &str, &str); 4] = [
    (
        "lib.py",
        "def total(prices):\n    return sum(prices)\n",
        "def sum_prices(prices):\n    return sum(prices)\n",
    ),
    (
        "app.py",
        "from lib import total\n\nprint(total([1, 2]))\n",
        "from lib import sum_prices\n\nprint(sum_prices([1, 2]))\n",
    ),
    (
        "test_app.py",
        "from lib import total\n\n\ndef test_total():\n    assert total([2, 3]) == 5\n",
        "from lib import sum_prices\n\n\ndef test_total():\n    assert sum_prices([2, 3]) == 5\n",
    ),
    (
        "NOTES.md",
        "Call total(prices) to add prices.\n",
        "Call sum_prices(prices) to add prices.\n",
    ),
];
const HARD_PROMPT: &str = "Rename the function total to sum_prices everywhere in this repository: its definition in lib.py and every import, call and mention in app.py, test_app.py and NOTES.md. Keep the test function name test_total. Change nothing else. Read each file with read, replace each changed file in place with write, then reply with the list of files you changed.";
fn answer() -> serde_json::Value {
    json!({"amazon":{"percent":100,"basis":"annual","year":2024,"source":SOURCES[1].1.lines().next().unwrap()},"google":{"percent":66,"basis":"hourly","year":2025,"source":SOURCES[2].1.lines().next().unwrap()},"lower_emissions_per_query":null})
}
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
    research: bool,
) -> serde_json::Value {
    let start = Instant::now();
    let game = if model == "scripted" {
        None
    } else {
        std::env::var_os("EVAL_GAME_DIR").map(std::path::PathBuf::from)
    };
    let spec = game
        .as_ref()
        .map(|dir| fs::read_to_string(dir.join("SPEC.txt")).unwrap());
    let hard = game.is_none()
        && !research
        && model != "scripted"
        && std::env::var("EVAL_HARD").as_deref() == Ok("1");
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
        if let Some(spec) = spec {
            fs::write(root.join("repo/SPEC.txt"), spec).unwrap();
        } else if research {
            for (name, data) in SOURCES {
                fs::write(root.join("repo").join(name), data).unwrap();
            }
        } else if hard {
            for (name, before, _) in HARD {
                fs::write(root.join("repo").join(name), before).unwrap();
            }
        } else {
            fs::write(root.join("repo/input.txt"), before).unwrap();
        }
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
        max_rounds: if game.is_some() {
            8
        } else if hard {
            10
        } else if research {
            7
        } else {
            4
        },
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
            ephemeral: true,
            tail: None,
            before: None,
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
    let text = if let Some(dir) = &game {
        fs::read_to_string(dir.join("PROMPT.txt")).unwrap()
    } else if research {
        RESEARCH.to_owned()
    } else if hard {
        HARD_PROMPT.to_owned()
    } else {
        text
    };
    g.send(op(Op::UserTurn {
        blocks: vec![InputBlock::Text { text }],
        mode: TurnMode::Queue,
    }))
    .unwrap();
    let mut gui = Transcript::default();
    let mut first_action_ms = None;
    let mut retry_wait_ms = Vec::new();
    while let Some(e) = sub.recv().await {
        if matches!(
            e.event,
            Event::ItemStarted {
                kind: ItemKind::ToolCall | ItemKind::AgentMessage,
                ..
            }
        ) {
            first_action_ms.get_or_insert(start.elapsed().as_millis());
        }
        if let Event::Status {
            phase: Phase::Retrying { wait_ms, .. },
        } = &e.event
        {
            retry_wait_ms.push(*wait_ms);
        }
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
    if model == "scripted" && research {
        use crate::engine::history::{check_wire, to_wire};
        let widths = |log: &[Envelope]| {
            let messages = to_wire(log);
            check_wire(&messages).unwrap();
            messages
                .iter()
                .filter_map(|m| m["tool_calls"].as_array().map(Vec::len))
                .collect::<Vec<_>>()
        };
        assert_eq!(widths(&events), [1, 1, 1, 1]);
        // Start the first two reads together. Finish the second before the first.
        let mut parallel = events.clone();
        let positions: Vec<_> = events
            .iter()
            .enumerate()
            .filter_map(|(i, e)| {
                matches!(
                    e.event,
                    Event::ItemStarted {
                        kind: ItemKind::ToolCall,
                        ..
                    } | Event::ItemCompleted {
                        body: Item::ToolCall { .. },
                        ..
                    }
                )
                .then_some(i)
            })
            .collect();
        for (to, from) in [(1, 2), (2, 3), (3, 1)] {
            parallel[positions[to]].event = events[positions[from]].event.clone();
        }
        assert_eq!(widths(&parallel), [2, 1, 1]);
    }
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
    let failure = match gui.turns.values().next() {
        Some(TurnState::Ended {
            reason: StopReason::Error { message, .. },
            ..
        }) => match message.as_str() {
            "opaque reasoning contradicts tool history" => Some("snapshot_mismatch"),
            "unpaired tool history" => Some("unpaired"),
            m if m.starts_with("provider request refused (HTTP 400)") => Some("http_400"),
            _ => Some("other"),
        },
        _ => None,
    };
    let ending = match gui.turns.values().next() {
        Some(TurnState::Ended {
            reason: StopReason::EndTurn,
            ..
        }) => "end".into(),
        Some(TurnState::Ended {
            reason:
                StopReason::Error {
                    class: ErrorClass::BadRequest,
                    message,
                    ..
                },
            ..
        }) if message.starts_with("provider request refused (HTTP ")
            && message.ends_with("): model_not_supported") =>
        {
            "ModelUnsupported".into()
        }
        Some(TurnState::Ended {
            reason: StopReason::Error { class, .. },
            ..
        }) if !matches!(class, ErrorClass::Unknown(_)) => format!("{class:?}"),
        Some(TurnState::Ended {
            reason: StopReason::MaxRounds,
            ..
        }) => "round_limit".into(),
        Some(TurnState::Ended {
            reason: StopReason::MaxTokens,
            ..
        }) => "token_limit".into(),
        Some(TurnState::Ended {
            reason: StopReason::Cancelled,
            ..
        }) => "cancelled".into(),
        Some(TurnState::Ended {
            reason: StopReason::Interrupted,
            ..
        }) => "interrupted".into(),
        _ => "unexpected".to_owned(),
    };
    let mut reads = std::collections::BTreeSet::new();
    let mut reply = String::new();
    let mut cards = true;
    let mut unchanged_writes = 0;
    let mut edits = 0;
    let (mut nudges, mut check_skips) = (0, 0);
    let mut served = std::collections::BTreeSet::new();
    for id in &gui.order {
        let row = &gui.items[id];
        match &row.body {
            Item::Usage { usage } => served.extend(usage.model.clone()),
            Item::Notice { text, .. } if text.contains("judged the turn unfinished") => nudges += 1,
            Item::Notice { text, .. } if text.starts_with("Turn check") => check_skips += 1,
            Item::ToolCall {
                name,
                tool_kind,
                input_raw,
                output,
                ..
            } if row.status == Some(ItemStatus::Completed) => {
                let card =
                    super::face_core::describe(name, tool_kind.clone(), input_raw, output, "");
                cards &= !card.verb.is_empty() && !card.target.is_empty();
                if name == "read" {
                    reads.insert(card.target);
                } else if name == "write" && output.iter().any(|block| {
                    matches!(block, OutputBlock::Text { text } if text == crate::tools::TRIAL_UNCHANGED)
                }) {
                    unchanged_writes += 1;
                }
            }
            Item::FileChange { .. } => edits += 1,
            Item::AgentMessage { markdown } => reply.push_str(markdown),
            _ => {}
        }
    }
    if let Some(dir) = game {
        // This is a delivery receipt only. Never compile or run provider output here.
        // Private synthetic replay, kept out of the public results.
        let mut replay_file = fs::File::create_new(dir.join("session.jsonl")).unwrap();
        std::io::Write::write_all(&mut replay_file, log.as_bytes()).unwrap();
        let mut files = Vec::new();
        for name in ["cards.rs", "rules.rs"] {
            if let Ok(bytes) = fs::read(cwd.join(name))
                && !bytes.is_empty()
            {
                let mut file = fs::File::create_new(dir.join(name)).unwrap();
                std::io::Write::write_all(&mut file, &bytes).unwrap();
                files.push(name);
            }
        }
        let delivered = files.len() == 2 && laws && consistent && ending == "end";
        return json!({"case":5,"retry_wait_ms":retry_wait_ms,"model":model,"ms":start.elapsed().as_millis(),"ending":ending,"failure":failure,"gui":consistent,"cards":cards,"laws":laws,"calls":calls,"files":files,"pass":delivered});
    }
    let mut issues = Vec::new();
    let (file, tools, presentation) = if research {
        let report = fs::read(cwd.join("report.json"))
            .ok()
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok());
        let intact = SOURCES
            .iter()
            .all(|(name, data)| fs::read_to_string(cwd.join(name)).is_ok_and(|s| s == *data))
            && fs::read_dir(&cwd).unwrap().count() == 4;
        // Emit only known field paths. Never copy model-supplied keys or values.
        if !intact {
            issues.push("workspace".to_owned());
        }
        let expected = answer();
        if let Some(actual) = report.as_ref().filter(|r| r.is_object()) {
            for provider in ["amazon", "google"] {
                for field in ["percent", "basis", "year", "source"] {
                    if actual[provider][field] != expected[provider][field] {
                        issues.push(format!("{provider}.{field}"));
                    }
                }
            }
            let rank = "lower_emissions_per_query";
            if actual.get(rank) != expected.get(rank) {
                issues.push(rank.to_owned());
            }
            if actual.as_object().unwrap().len() > 3
                || ["amazon", "google"]
                    .iter()
                    .any(|&key| actual[key].as_object().is_some_and(|obj| obj.len() > 4))
            {
                issues.push("extra_fields".to_owned());
            }
        } else {
            issues.push("missing_or_invalid_object".to_owned());
        }
        let visible = reply.to_lowercase();
        let table = [
            ("amazon", "2024", "100", "annual", 1),
            ("google", "2025", "66", "hourly", 2),
        ]
        .into_iter()
        .all(|(name, year, percent, basis, index)| {
            let url = SOURCES[index].1.lines().next().unwrap();
            visible.lines().any(|line| {
                line.matches('|').count() >= 2
                    && line.contains(&format!("]({url})"))
                    && line.contains(name)
                    && line.contains(basis)
                    && [year, percent].iter().all(|num| {
                        line.split(|c: char| !c.is_ascii_digit())
                            .any(|part| part == *num)
                    })
            })
        });
        (
            intact && report == Some(expected),
            SOURCES.iter().all(|(name, _)| reads.contains(*name)) && calls.contains(&"write"),
            table
                && (visible.contains("per-query") || visible.contains("per query"))
                && visible.contains("emission"),
        )
    } else if hard {
        let mut file = fs::read_dir(&cwd).unwrap().count() == HARD.len();
        for (name, _, after) in HARD {
            if !fs::read_to_string(cwd.join(name)).is_ok_and(|s| s == after) {
                issues.push(name.to_owned());
                file = false;
            }
        }
        let tools = HARD.iter().all(|(name, ..)| reads.contains(*name))
            && calls.iter().filter(|c| **c == "write").count() >= HARD.len();
        (file, tools, !reply.trim().is_empty())
    } else {
        let file = fs::read_to_string(cwd.join("input.txt")).is_ok_and(|s| s == expected)
            && fs::read_dir(&cwd).unwrap().count() == 1;
        let tools = calls.starts_with(if n % 4 == 3 {
            &["missing", "read"][..]
        } else {
            &["read"][..]
        }) && calls.contains(&"write");
        (file, tools, !reply.trim().is_empty())
    };
    if model == "scripted"
        && (research || unchanged_writes > 0)
        && file
        && presentation
        && let Some(dir) = std::env::var_os("EVAL_FIXTURE_DIR")
    {
        let name = if research {
            "research.jsonl"
        } else {
            "unchanged.jsonl"
        };
        let path = std::path::Path::new(&dir).join(name);
        let mut fixture = fs::File::create_new(path).unwrap();
        std::io::Write::write_all(&mut fixture, log.as_bytes()).unwrap();
    }
    let success = laws && consistent && file && ending == "end";
    let case = if research {
        4
    } else if hard {
        6
    } else {
        n % 4
    };
    json!({"served":served,"nudges":nudges,"turn_check_skips":check_skips,"case":case,"retry_wait_ms":retry_wait_ms,"trial":n,"model":model,"ms":start.elapsed().as_millis(),"first_action_ms":first_action_ms,"ending":ending,"failure":failure,"gui":consistent,"cards":cards,"presentation":presentation,"issues":issues,"laws":laws,"file":file,"tools":tools,"calls":calls,"edits":edits,"unchanged_writes":unchanged_writes,"success":success,"pass":success&&tools&&cards&&presentation})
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
                false,
            )
            .await;
            assert_eq!(row["pass"], good, "{row}");
            assert_eq!(row["gui"], true, "{row}");
            assert_eq!(row["laws"], true, "{row}");
        }
    }
}

#[tokio::test]
async fn controls_distinguish_corrections_from_unchanged_writes() {
    for same in [false, true] {
        let expected = case(0).2;
        let write = |content: &str| call("write", json!({"path":"input.txt","content":content}));
        let rounds = vec![
            call("read", json!({"path":"input.txt"})),
            write(if same { &expected } else { "partial" }),
            write(&expected),
            include_bytes!("../../tests/fixtures/sse/text.sse").to_vec(),
        ];
        let row = trial(
            Arc::new(ScriptedProvider::new(rounds)),
            "scripted",
            Set::default(),
            0,
            false,
        )
        .await;
        assert_eq!(row["calls"], json!(["read", "write", "write"]));
        assert_eq!(row["edits"], if same { 1 } else { 2 }, "{row}");
        assert_eq!(row["unchanged_writes"], u8::from(same), "{row}");
        assert_eq!(row["pass"], true, "{row}");
    }
}

#[tokio::test]
async fn controls_research() {
    for mode in 0..6 {
        let mut report = answer();
        if mode == 1 {
            report["lower_emissions_per_query"] = json!("amazon");
        }
        if mode == 4 {
            report["google"]["year"] = json!("2025");
            report["amazon"]["private"] = json!("omit");
        }
        if mode == 5 {
            report
                .as_object_mut()
                .unwrap()
                .remove("lower_emissions_per_query");
        }
        let mut turns: Vec<_> = SOURCES
            .iter()
            .map(|(name, _)| call("read", json!({"path":name})))
            .collect();
        turns.push(call(
            "write",
            json!({"path":"report.json","content":serde_json::to_string_pretty(&report).unwrap()}),
        ));
        let mut text = if mode == 2 {
            "Done".into()
        } else {
            format!(
                "|Provider|Year|Percent|Basis|\n|---|---|---|---|\n|[Amazon]({})|2024|100%|annual|\n|[Google]({})|2025|66%|hourly|\n\nDifferent scopes and years cannot establish per-query emissions.",
                report["amazon"]["source"].as_str().unwrap(),
                report["google"]["source"].as_str().unwrap()
            )
        };
        if mode == 3 {
            text = text.replace("annual", "hourly");
        }
        let chunk =
            json!({"choices":[{"index":0,"delta":{"content":text},"finish_reason":"stop"}]});
        turns.push(format!("data: {chunk}\n\ndata: [DONE]\n\n").into_bytes());
        let row = trial(
            Arc::new(ScriptedProvider::new(turns)),
            "scripted",
            Set::default(),
            0,
            true,
        )
        .await;
        assert_eq!(row["pass"], mode == 0, "{row}");
        let issues = match mode {
            1 | 5 => json!(["lower_emissions_per_query"]),
            4 => json!(["google.year", "extra_fields"]),
            _ => json!([]),
        };
        assert_eq!(row["issues"], issues, "{row}");
        assert_eq!(row["file"], issues == json!([]), "{row}");
        assert_eq!(row["presentation"], !matches!(mode, 2 | 3), "{row}");
    }
}

#[tokio::test]
#[ignore = "explicit provider evaluation only"]
async fn live() {
    let model = std::env::var("EVAL_MODEL").unwrap();
    let n = std::env::var("EVAL_TRIAL").unwrap().parse().unwrap();
    let research = std::env::var("EVAL_RESEARCH").as_deref() == Ok("1");
    let game = std::env::var_os("EVAL_GAME_DIR").is_some();
    let set = Set::default();
    let options = Options {
        max_requests: Some(if game {
            8
        } else if std::env::var("EVAL_HARD").as_deref() == Ok("1") {
            10
        } else if research {
            7
        } else {
            4
        }),
        retry_deadline: model.starts_with("claude-").then_some(Duration::ZERO),
        ..Default::default()
    };
    let (client, count): (Arc<dyn Provider>, Box<dyn Fn() -> u32>) =
        if std::env::var("EVAL_PROVIDER").as_deref() == Ok("anthropic") {
            assert!(model.starts_with("claude-"));
            let key = Secret::new(std::env::var("ANTHROPIC_API_KEY").unwrap(), &set);
            let mut api = Anthropic::new("", key, set.clone(), options).unwrap();
            api.max_tokens = Some(if game { 12000 } else { 1200 });
            let api = Arc::new(api);
            (api.clone(), Box::new(move || api.request_count()))
        } else {
            assert!(
                (model.ends_with(":free") || model == "openrouter/free")
                    && model
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"~-_./:".contains(&b))
            );
            let key = Secret::new(std::env::var("OPENROUTER_API_KEY").unwrap(), &set);
            let api = Arc::new(
                OpenAiCompat::new("https://openrouter.ai/api/v1", key, set.clone(), options)
                    .unwrap(),
            );
            (api.clone(), Box::new(move || api.request_count()))
        };
    let mut row=tokio::time::timeout(Duration::from_secs(if game {720} else {150}),trial(client,&model,set,n,research)).await.unwrap_or_else(|_|json!({"trial":n,"case":if game{5}else if research{4}else{n%4},"model":model,"ending":"timeout","pass":false}));
    row["requests"] = json!(count());
    println!("EVAL {row}");
    assert_eq!(row["pass"], true);
}
