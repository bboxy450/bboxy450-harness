// Copyright 2026 Boxy (bboxy450) and contributors.
// SPDX-License-Identifier: LicenseRef-bboxy450-Software-License-1.0-Draft
// Project: bboxy450-harness — https://github.com/bboxy450/bboxy450-harness
// License: https://github.com/bboxy450/bboxy450-harness/blob/main/LICENSE
// Credit copied/adapted/translated reuse accurately; independent inspiration credit requested.
// Policy: https://github.com/bboxy450/bboxy450-harness/blob/main/ATTRIBUTION.md
//! The full-seat eval lane: the stack a native seat runs, not the confined trial.
//!
//! A real session actor (no trial capability) with its Python MCP, an MCP server of 140
//! tools behind `tool_search`, automatic trim and compaction on a small window, and the
//! real HTTP providers on both wires. The provider is a local server that refuses what the
//! real ones refuse: a signed thinking block replayed after other history (Anthropic), more
//! than 128 tools (OpenAI-compatible). The grader fails a trial that used the shell.
mod support;
use bboxy450_harness::{
    engine::{Config, SessionActor},
    gateway::Gateway,
    policy::Policy,
    protocol::*,
    provider::{Anthropic, OpenAiCompat, Options, Provider, profile::Unattended},
    redact::{Secret, Set},
};
use serde_json::{Value, json};
use std::{
    hash::{Hash, Hasher},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

#[derive(Clone, Copy, PartialEq, Debug)]
enum Wire {
    Anthropic,
    OpenAi,
}
const FAR_TOOL: &str = "mcp__fixture__tool_140";
const COMPACTED: &str = "# Earlier conversation (compacted";

/// What a thinking block is bound to: the conversation before it and the tool list, cache
/// marks aside.
fn sign(before: &[Value], tools: &Value) -> String {
    fn strip(v: &mut Value) {
        match v {
            Value::Object(map) => {
                map.remove("cache_control");
                map.values_mut().for_each(strip);
            }
            Value::Array(items) => items.iter_mut().for_each(strip),
            _ => {}
        }
    }
    let mut before = json!([before, tools]);
    strip(&mut before);
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    before.to_string().hash(&mut hasher);
    format!("sig-{:016x}", hasher.finish())
}
/// The refusals of the real providers that a seat has hit.
fn check(wire: Wire, body: &Value) -> Result<(), String> {
    match wire {
        Wire::Anthropic => {
            let messages = body["messages"].as_array().ok_or("messages: missing")?;
            for (i, message) in messages.iter().enumerate() {
                for (j, block) in message["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .enumerate()
                {
                    if block["type"] == "thinking"
                        && block["signature"] != sign(&messages[..i], &body["tools"])
                    {
                        return Err(format!(
                            "messages.{i}.content.{j}: Invalid `signature` in `thinking` block. The block is bound to a different conversation."
                        ));
                    }
                }
            }
        }
        Wire::OpenAi => {
            let n = body["tools"].as_array().map_or(0, Vec::len);
            if n > 128 {
                return Err(format!(
                    "Invalid 'tools': array too long. Expected an array with maximum length 128, but got an array with length {n} instead."
                ));
            }
        }
    }
    Ok(())
}
enum Step {
    Say(&'static str),
    Call(String, Value),
}
/// The scripted model. It reads only the request, as a model does: warm up, find the far
/// tool, call it, then run Python (or the shell) until it has worked through a compaction.
fn step(wire: Wire, body: &Value, shell: bool, compacted: &AtomicUsize) -> Step {
    let messages = body["messages"].as_array().cloned().unwrap_or_default();
    let text = |m: &Value| match &m["content"] {
        Value::String(s) => Some(s.clone()),
        Value::Array(blocks) => {
            let texts: Vec<_> = blocks
                .iter()
                .filter(|b| b["type"] == "text")
                .filter_map(|b| b["text"].as_str())
                .collect();
            (!texts.is_empty()).then(|| texts.join("\n"))
        }
        _ => None,
    };
    // A shell nudge also has user role. Count from the task, even after a nudge.
    let Some(prompt) = messages
        .iter()
        .rposition(|m| m["role"] == "user" && text(m).is_some_and(|s| s.contains("far tool")))
    else {
        return Step::Say("ready");
    };
    let results = messages[prompt + 1..]
        .iter()
        .map(|m| match wire {
            Wire::OpenAi => usize::from(m["role"] == "tool"),
            Wire::Anthropic => m["content"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|b| b["type"] == "tool_result")
                .count(),
        })
        .sum::<usize>();
    let tools: Vec<String> = body["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| t["name"].as_str().or(t["function"]["name"].as_str()))
        .map(str::to_owned)
        .collect();
    let summary = messages
        .iter()
        .any(|m| text(m).is_some_and(|t| t.contains(COMPACTED)));
    match results {
        0 => Step::Call("tool_search".into(), json!({"query":"tool_140","limit":1})),
        1 if tools.iter().any(|t| t == FAR_TOOL) => {
            Step::Call(FAR_TOOL.into(), json!({"text":"far"}))
        }
        1 => Step::Say("MISSING far tool"),
        n if n > 40 => Step::Say("gave up: no compaction"),
        _ if summary && compacted.fetch_add(1, Ordering::SeqCst) >= 1 => Step::Say("done"),
        _ if shell => Step::Call(
            "bash".into(),
            json!({"command":"head -c 20000 /dev/zero | tr '\\0' x"}),
        ),
        _ => match tools
            .iter()
            .find(|t| *t == "mcp__bboxy_python__python_execute")
        {
            Some(python) => Step::Call(python.clone(), json!({"source":"print('x' * 20000)"})),
            None => Step::Say("MISSING python_execute"),
        },
    }
}
fn reply(wire: Wire, body: &Value, step: Step, n: usize, size: usize) -> Vec<u8> {
    let mut out = String::new();
    match wire {
        Wire::Anthropic => {
            let mut event = |kind: &str, data: Value| {
                out.push_str(&format!("event: {kind}\ndata: {data}\n\n"));
            };
            let messages = body["messages"].as_array().cloned().unwrap_or_default();
            event(
                "message_start",
                json!({"type":"message_start","message":{"id":"msg","type":"message","role":"assistant","content":[],"model":"mock","stop_reason":null,"usage":{"input_tokens":size / 4,"output_tokens":0}}}),
            );
            event(
                "content_block_start",
                json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}),
            );
            event(
                "content_block_delta",
                json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":sign(&messages, &body["tools"])}}),
            );
            event(
                "content_block_stop",
                json!({"type":"content_block_stop","index":0}),
            );
            let stop = match step {
                Step::Say(text) => {
                    event(
                        "content_block_start",
                        json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}),
                    );
                    event(
                        "content_block_delta",
                        json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":text}}),
                    );
                    "end_turn"
                }
                Step::Call(name, args) => {
                    event(
                        "content_block_start",
                        json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":format!("call_{n}"),"name":name,"input":{}}}),
                    );
                    event(
                        "content_block_delta",
                        json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":args.to_string()}}),
                    );
                    "tool_use"
                }
            };
            event(
                "content_block_stop",
                json!({"type":"content_block_stop","index":1}),
            );
            event(
                "message_delta",
                json!({"type":"message_delta","delta":{"stop_reason":stop,"stop_sequence":null},"usage":{"output_tokens":20}}),
            );
            event("message_stop", json!({"type":"message_stop"}));
        }
        Wire::OpenAi => {
            let (delta, finish) = match step {
                Step::Say(text) => (json!({"content":text}), "stop"),
                Step::Call(name, args) => (
                    json!({"tool_calls":[{"index":0,"id":format!("call_{n}"),"type":"function","function":{"name":name,"arguments":args.to_string()}}]}),
                    "tool_calls",
                ),
            };
            for chunk in [
                json!({"choices":[{"index":0,"delta":delta,"finish_reason":null}]}),
                json!({"choices":[{"index":0,"delta":{},"finish_reason":finish}]}),
            ] {
                out.push_str(&format!("data: {chunk}\n\n"));
            }
            out.push_str("data: [DONE]\n\n");
        }
    }
    out.into_bytes()
}
struct Api {
    endpoint: String,
    refused: Arc<Mutex<Vec<String>>>,
    most_tools: Arc<AtomicUsize>,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Api {
    fn drop(&mut self) {
        self.task.abort();
    }
}
async fn api(wire: Wire, shell: bool) -> Api {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let refused = Arc::new(Mutex::new(vec![]));
    let most_tools = Arc::new(AtomicUsize::new(0));
    let (log, most) = (refused.clone(), most_tools.clone());
    let task = tokio::spawn(async move {
        let compacted = AtomicUsize::new(0);
        let mut n = 0;
        while let Ok((mut socket, _)) = listener.accept().await {
            n += 1;
            let mut request = vec![];
            let mut buf = [0; 65536];
            let body = loop {
                let c = socket.read(&mut buf).await.unwrap_or(0);
                if c == 0 {
                    break vec![];
                }
                request.extend_from_slice(&buf[..c]);
                if let Some(end) = request.windows(4).position(|b| b == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&request[..end]).to_lowercase();
                    let length = headers
                        .lines()
                        .find_map(|l| {
                            l.strip_prefix("content-length:")?
                                .trim()
                                .parse::<usize>()
                                .ok()
                        })
                        .unwrap_or(0);
                    if request.len() >= end + 4 + length {
                        break request[end + 4..].to_vec();
                    }
                }
            };
            let json: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            most.fetch_max(
                json["tools"].as_array().map_or(0, Vec::len),
                Ordering::SeqCst,
            );
            let (status, kind, payload) = match check(wire, &json) {
                Err(message) => {
                    log.lock().unwrap().push(message.clone());
                    (400, "application/json", json!({"type":"error","error":{"type":"invalid_request_error","message":message}}).to_string().into_bytes())
                }
                Ok(()) => (
                    200,
                    "text/event-stream",
                    reply(
                        wire,
                        &json,
                        step(wire, &json, shell, &compacted),
                        n,
                        body.len(),
                    ),
                ),
            };
            let head = format!(
                "HTTP/1.1 {status} fixture\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len()
            );
            let _ = socket.write_all(head.as_bytes()).await;
            let _ = socket.write_all(&payload).await;
            let _ = socket.flush().await;
        }
    });
    Api {
        endpoint,
        refused,
        most_tools,
        task,
    }
}
/// One ledger row of the full lane, graded from the session log alone.
fn grade(log: &[Envelope]) -> Value {
    let events: Vec<Value> = log
        .iter()
        .map(|e| serde_json::to_value(&e.event).unwrap())
        .collect();
    let mut called = std::collections::BTreeMap::<&str, usize>::new();
    let (mut trims, mut compactions, mut mid_turn) = (0, 0, 0);
    let mut refusals = vec![];
    let mut warnings = vec![];
    let (mut said, mut failed) = (Value::Null, vec![]);
    let (mut signed, mut ending) = (0, "none");
    let mut working = std::collections::BTreeSet::new();
    for e in &events {
        match (
            e["type"].as_str(),
            e["kind"].as_str(),
            e["body"]["kind"].as_str(),
        ) {
            (Some("item_completed"), _, Some("notice"))
                if e["body"]["level"] != "info"
                    && e["body"]["text"]
                        .as_str()
                        .is_some_and(|t| t.starts_with("mcp ")) =>
            {
                warnings.push(e["body"]["text"].clone());
            }
            (Some("item_started"), Some("tool_call"), _) => {
                working.insert(e["turn"].to_string());
            }
            (Some("item_started"), Some("compaction"), _)
                if working.contains(&e["turn"].to_string()) =>
            {
                mid_turn += 1
            }
            (Some("item_completed"), _, Some("tool_call"))
                if e["status"]["status"] == "completed" =>
            {
                let name = e["body"]["name"].as_str().unwrap_or("");
                let key = if name == "mcp__bboxy_python__python_execute" {
                    "python_execute"
                } else if matches!(name, "bash" | "exec") {
                    "shell"
                } else if name == "tool_search" {
                    "tool_search"
                } else if name == FAR_TOOL {
                    "far_tool"
                } else {
                    "other"
                };
                *called.entry(key).or_default() += 1;
            }
            (Some("item_completed"), _, Some("agent_message")) => {
                said = e["body"]["markdown"].clone()
            }
            (Some("item_completed"), _, Some("tool_call")) if failed.len() < 3 => {
                failed.push(json!([
                    e["body"]["name"],
                    e["status"],
                    e["body"]["output"]
                        .to_string()
                        .chars()
                        .take(300)
                        .collect::<String>()
                ]))
            }
            (Some("item_completed"), _, Some("context_trim")) => trims += 1,
            (Some("item_completed"), _, Some("compaction")) => compactions += 1,
            (Some("item_completed"), _, Some("reasoning"))
                if !e["body"]["provider_opaque"].is_null() =>
            {
                signed += 1
            }
            (Some("turn_ended"), _, _) => {
                ending = match (
                    e["reason"]["reason"].as_str(),
                    e["reason"]["class"].as_str(),
                ) {
                    (Some("error"), Some("bad_request"))
                        if e["reason"]["message"].as_str().is_some_and(|m| {
                            m.starts_with("provider request refused (HTTP ")
                                && m.ends_with("): model_not_supported")
                        }) =>
                    {
                        "ModelUnsupported"
                    }
                    (Some("error"), Some("bad_request")) => "BadRequest",
                    (Some("error"), Some("rate_limited")) => "RateLimited",
                    (Some("error"), Some("transient" | "mid_stream")) => "Transient",
                    (Some("error"), Some("auth")) => "Auth",
                    (Some("error"), _) => "Error",
                    (Some("end_turn"), _) => "EndTurn",
                    _ => "Other",
                };
                if e["reason"]["reason"] == "error" {
                    refusals.push(e["reason"]["message"].clone());
                }
            }
            _ => {}
        }
    }
    let n = |key: &str| called.get(key).copied().unwrap_or(0);
    let pass = n("python_execute") > 0
        && n("shell") == 0
        && n("tool_search") > 0
        && n("far_tool") > 0
        && mid_turn > 0
        && ending == "EndTurn"
        && warnings.is_empty()
        && refusals.is_empty();
    json!({"lane":"full","mcp_warnings":warnings,"python_execute":n("python_execute"),"shell":n("shell"),"tool_search":n("tool_search"),"far_tool":n("far_tool"),
        "trims":trims,"compactions":compactions,"mid_turn_compactions":mid_turn,"signed_thoughts":signed,"ending":ending,"refusals":refusals,"said":said,"failed_calls":failed,"pass":pass})
}
async fn turn(s: &support::Session, sub: &mut bboxy450_harness::gateway::Subscription, text: &str) {
    s.gateway.send(support::prompt(&s.gateway, text)).unwrap();
    loop {
        let e = tokio::time::timeout(Duration::from_secs(300), sub.recv())
            .await
            .expect("turn timed out")
            .expect("stream closed");
        if matches!(e.event, Event::TurnEnded { .. }) {
            break;
        }
    }
}
const TASK: &str = "Do exactly this, one tool call per step. 1: use tool_search to find the tool named tool_140, then call that tool with text \"far\". 2: make ten sequential mcp__bboxy_python__python_execute calls, waiting for each result. First source: import random; print(random.randrange(10000,99999)); print('x' * 20000). Each subsequent source must start with a comment containing the previous result's five-digit number, followed on the next line by that same Python program. Never batch calls or use a shell. 3: reply with the single word done.";
/// One trial on the stack a seat runs; the row is graded from the session log alone.
async fn session(provider: Arc<dyn Provider>, model: &str, set: Set) -> Value {
    let temp = tempfile::tempdir().unwrap();
    std::fs::create_dir(temp.path().join("profiles")).unwrap();
    let mut profile = json!({"name":"scripted","model":"mock","endpoint":"https://example.invalid/v1","context_tokens":64000,
        "mcpServers":{"fixture":{"command":env!("CARGO_BIN_EXE_mcp-fixture"),"args":["many"],"timeout_s":5}}});
    let mut expected = std::collections::BTreeSet::new();
    let mut server_count = 2;
    if let Some(path) = std::env::var_os("EVAL_MCP_CATALOG") {
        let catalog: std::collections::BTreeMap<String, Vec<Value>> =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        for required in ["bboxy", "bboxy_code", "bboxy_python"] {
            assert!(!catalog[required].is_empty());
        }
        for (server, tools) in catalog {
            assert_ne!(server, "fixture");
            for tool in &tools {
                let name = tool["name"].as_str().unwrap();
                assert!(expected.insert(format!("mcp__{server}__{name}")));
            }
            // The real Python server is already running. Replay only external schemas.
            if server != "bboxy_python" {
                let path = temp.path().join(format!("catalog-{server_count}.json"));
                std::fs::write(&path, serde_json::to_vec(&tools).unwrap()).unwrap();
                profile["mcpServers"][server] = json!({"command":env!("CARGO_BIN_EXE_mcp-fixture"),
                    "args":["catalog",path],"timeout_s":5});
                server_count += 1;
            }
        }
        expected.extend((1..=140).map(|n| format!("mcp__fixture__tool_{n:03}")));
    }
    std::fs::write(
        temp.path().join("profiles/scripted.md"),
        format!("---\n{}\n---\n", serde_yaml::to_string(&profile).unwrap()),
    )
    .unwrap();
    let config = Config {
        meta: support::meta(temp.path().into()),
        sessions: temp.path().join("sessions"),
        profiles: temp.path().join("profiles"),
        provider,
        model: model.into(),
        policy: Policy::allow_all(Unattended::Deny),
        redactor: set,
        profile_error: None,
        max_rounds: 60,
    };
    let (gateway, task) = SessionActor::open(config, OpId::new()).await.unwrap();
    let s = support::Session {
        temp,
        gateway,
        task,
    };
    let mut sub = support::subscribe(&s.gateway, false);
    // A seat's first turn starts with its servers up: the session's Python and the catalogue.
    let mut ready = std::collections::BTreeSet::new();
    while ready.len() < server_count {
        let e = tokio::time::timeout(Duration::from_secs(20), sub.recv())
            .await
            .expect("MCP servers settle")
            .expect("stream closed");
        if let Event::ItemCompleted {
            body: Item::Notice { text, .. },
            ..
        } = &e.event
        {
            assert!(!text.ends_with(": dead"), "{text}");
            if text.ends_with(": ready") {
                ready.insert(text.clone());
            }
        }
    }
    turn(&s, &mut sub, "Reply only ready. Do not use any tools.").await;
    turn(
        &s,
        &mut sub,
        &format!(
            "Call the far tool, then run Python using mcp__bboxy_python__python_execute. {TASK}"
        ),
    )
    .await;
    // close() checks the protocol laws and the paired wire history of the whole log
    let log = support::close(s).await;
    let mut row = grade(&log);
    if !expected.is_empty() {
        let snapshots: Vec<_> = log
            .iter()
            .filter_map(|e| match &e.event {
                Event::ItemCompleted {
                    body: Item::Notice { text, .. },
                    ..
                } => text.strip_prefix("eval registry ").map(|names| {
                    names
                        .split_whitespace()
                        .map(str::to_owned)
                        .collect::<std::collections::BTreeSet<_>>()
                }),
                _ => None,
            })
            .collect();
        row["mcp_expected"] = json!(expected.len());
        row["mcp_registered"] = json!(snapshots.iter().map(|s| s.len()).collect::<Vec<_>>());
        row["mcp_missing"] = json!(
            expected
                .iter()
                .filter(|n| snapshots.is_empty() || snapshots.iter().any(|s| !s.contains(*n)))
                .collect::<Vec<_>>()
        );
        row["mcp_complete"] =
            json!(snapshots.len() == 2 && snapshots.iter().all(|s| s == &expected));
        if row["mcp_complete"] != true {
            row["pass"] = json!(false);
        }
    }
    row["laws"] = json!(true);
    row
}
async fn trial(wire: Wire, shell: bool) -> Value {
    let api = api(wire, shell).await;
    let set = Set::default();
    let key = Secret::new("fixture-credential".into(), &set);
    let options = Options {
        max_requests: Some(120),
        ..Default::default()
    };
    let provider: Arc<dyn Provider> = match wire {
        Wire::Anthropic => {
            Arc::new(Anthropic::new(&api.endpoint, key, set.clone(), options).unwrap())
        }
        Wire::OpenAi => Arc::new(
            OpenAiCompat::new(&format!("{}/v1", api.endpoint), key, set.clone(), options).unwrap(),
        ),
    };
    let mut row = session(provider, "mock", set).await;
    let refused = api.refused.lock().unwrap().clone();
    let most_tools = api.most_tools.load(Ordering::SeqCst);
    row["wire"] = json!(format!("{wire:?}"));
    row["provider_refused"] = json!(refused);
    row["most_tools_in_a_request"] = json!(most_tools);
    println!("EVAL {row}");
    row
}
#[tokio::test]
async fn eval_full_anthropic_wire_survives_search_python_and_mid_turn_compaction() {
    let row = trial(Wire::Anthropic, false).await;
    assert_eq!(row["pass"], true, "{row}");
    assert_eq!(row["provider_refused"], json!([]), "{row}");
}
#[tokio::test]
async fn eval_full_openai_wire_survives_search_python_and_mid_turn_compaction() {
    let row = trial(Wire::OpenAi, false).await;
    assert_eq!(row["pass"], true, "{row}");
    assert!(
        row["most_tools_in_a_request"].as_u64().unwrap() <= 128,
        "{row}"
    );
}
#[tokio::test]
async fn eval_full_grader_fails_a_trial_that_used_the_shell() {
    let row = trial(Wire::OpenAi, true).await;
    assert_eq!(row["pass"], false, "{row}");
    assert!(
        row["shell"].as_u64().unwrap() > 0 && row["python_execute"] == 0,
        "{row}"
    );
    assert!(row["mid_turn_compactions"].as_u64().unwrap() > 0, "{row}");
}
/// The fake provider refuses what the real ones refused, so a green trial means something.
#[test]
fn eval_full_controls_refuse_stale_thinking_and_too_many_tools() {
    let user = json!({"role":"user","content":[{"type":"text","text":"hi"}]});
    let thought = |sig: String| json!({"role":"assistant","content":[{"type":"thinking","thinking":"","signature":sig}]});
    let bound =
        json!({"messages":[user, thought(sign(std::slice::from_ref(&user), &Value::Null))]});
    assert!(check(Wire::Anthropic, &bound).is_ok());
    // the same block after a summary replaced the history before it
    let summary = json!({"role":"user","content":[{"type":"text","text":"summary"}]});
    let stale =
        json!({"messages":[summary, thought(sign(std::slice::from_ref(&user), &Value::Null))]});
    assert!(
        check(Wire::Anthropic, &stale)
            .unwrap_err()
            .contains("bound to a different conversation")
    );
    // a cache mark on earlier history is not a different conversation
    let marked = json!({"role":"user","content":[{"type":"text","text":"hi","cache_control":{"type":"ephemeral"}}]});
    assert!(
        check(
            Wire::Anthropic,
            &json!({"messages":[marked, thought(sign(std::slice::from_ref(&user), &Value::Null))]})
        )
        .is_ok()
    );
    // the same block beside a tool list that tool_search has grown
    let grown = json!({"tools":[{"name":"found"}],"messages":[user, thought(sign(std::slice::from_ref(&user), &Value::Null))]});
    assert!(check(Wire::Anthropic, &grown).is_err());
    let tools = |n: usize| json!({"tools":vec![json!({"type":"function"}); n]});
    assert!(check(Wire::OpenAi, &tools(128)).is_ok());
    assert!(check(Wire::OpenAi, &tools(129)).is_err());
}
/// One live trial for `scripts/eval-native.py` with EVAL_LANE=full: a real model on its real
/// API through the same session. The model's Python and tools run with this user's authority
/// in a temporary directory, as a seat's do.
#[tokio::test]
#[ignore = "live provider; run through scripts/eval-native.py with EVAL_LANE=full"]
async fn eval_full_live() {
    let model = std::env::var("EVAL_MODEL").unwrap();
    let set = Set::default();
    let options = Options {
        max_requests: Some(40),
        ..Default::default()
    };
    let (provider, count): (Arc<dyn Provider>, Box<dyn Fn() -> u32>) =
        if std::env::var("EVAL_PROVIDER").as_deref() == Ok("anthropic") {
            let key = if let Ok(name) = std::env::var("EVAL_ANTHROPIC_PROFILE") {
                use bboxy450_harness::provider::profile::Profile;
                let profile = Profile::load(&Profile::path(&name).unwrap()).await.unwrap();
                assert_eq!(profile.provider.as_deref(), Some("anthropic"));
                profile.key(&set, Default::default()).await.unwrap()
            } else {
                Secret::new(std::env::var("ANTHROPIC_API_KEY").unwrap(), &set)
            };
            let api = Arc::new(Anthropic::new("", key, set.clone(), options).unwrap());
            (api.clone(), Box::new(move || api.request_count()))
        } else {
            let key = Secret::new(std::env::var("OPENROUTER_API_KEY").unwrap(), &set);
            let mut route =
                OpenAiCompat::new("https://openrouter.ai/api/v1", key, set.clone(), options)
                    .unwrap();
            // A different free model must never earn this model's score.
            route.provider_id = "openai-compatible".into();
            let api = Arc::new(route);
            (api.clone(), Box::new(move || api.request_count()))
        };
    let mut row = session(provider, &model, set).await;
    row["model"] = json!(model);
    row["case"] = json!("full");
    row["requests"] = json!(count());
    println!("EVAL {row}");
    assert_eq!(row["pass"], true, "{row}");
}
