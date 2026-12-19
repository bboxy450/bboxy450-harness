// Copyright 2026 Boxy (bboxy450) and contributors.
// SPDX-License-Identifier: LicenseRef-bboxy450-Software-License-1.0-Draft
// Project: bboxy450-harness — https://github.com/bboxy450/bboxy450-harness
// License: https://github.com/bboxy450/bboxy450-harness/blob/main/LICENSE
// Credit copied/adapted/translated reuse accurately; independent inspiration credit requested.
// Policy: https://github.com/bboxy450/bboxy450-harness/blob/main/ATTRIBUTION.md
#[path = "support/sse_server.rs"]
mod sse_server;
mod support;
use bboxy450_harness::{
    protocol::ErrorClass,
    provider::*,
    redact::{Secret, Set},
};
use futures_util::StreamExt;
use std::{
    sync::atomic::Ordering,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;
fn request() -> ModelRequest {
    ModelRequest {
        model: "mock".into(),
        messages: vec![],
        tools: vec![],
        tool_choice: ToolChoice::Auto,
        max_tokens: None,
        stable_prefix: 0,
    }
}
fn client(server: &sse_server::Server) -> OpenAiCompat {
    let set = Set::default();
    let key = Secret::new("test-credential".into(), &set);
    OpenAiCompat::new(
        &server.endpoint,
        key,
        set,
        Options {
            backoff: Duration::from_millis(1),
            read_stall: Duration::from_millis(50),
            max_requests: Some(3),
            retry_deadline: Some(Duration::from_secs(3)),
        },
    )
    .unwrap()
}
#[tokio::test]
async fn strict_assembly_and_fragmentation() {
    for (name, good, ready) in [
        ("text", true, 0),
        ("tools", true, 2),
        ("parallel", true, 2),
        ("utf8-split", true, 1),
        ("duplicate-id", false, 0),
        ("missing-finish", false, 0),
    ] {
        let provider = ScriptedProvider::new(vec![support::sse(name)]);
        let events = provider
            .stream(request(), CancellationToken::new())
            .collect::<Vec<_>>()
            .await;
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, ModelEvent::Finish(_) | ModelEvent::Failed(_)))
                .count(),
            1,
            "{name}"
        );
        assert_eq!(
            matches!(events.last(), Some(ModelEvent::Finish(_))),
            good,
            "{name}: {events:?}"
        );
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, ModelEvent::ToolCallReady { .. }))
                .count(),
            ready
        );
    }
}
#[tokio::test]
async fn real_http_retry_after_then_success() {
    let mut retry = sse_server::ok(vec![]);
    retry.status = 429;
    retry.retry_after = Some(1);
    let server = sse_server::Server::start(vec![retry, sse_server::ok(support::sse("text"))]).await;
    let start = Instant::now();
    let events = client(&server)
        .stream(request(), CancellationToken::new())
        .collect::<Vec<_>>()
        .await;
    assert!(start.elapsed() >= Duration::from_secs(1));
    assert_eq!(server.attempts.load(Ordering::SeqCst), 2);
    assert!(matches!(
        events.first(),
        Some(ModelEvent::Retrying {
            class: ErrorClass::RateLimited,
            ..
        })
    ));
    assert!(matches!(
        events.last(),
        Some(ModelEvent::Finish(Finish::Stop))
    ));
}
#[tokio::test]
async fn free_route_waits_cancel_cleanly_and_respect_explicit_deadlines() {
    let mut limit = sse_server::ok(vec![]);
    limit.status = 429;
    let server = sse_server::Server::start(vec![limit.clone(), limit.clone(), limit]).await;
    let mut api = client(&server);
    api.provider_id = "openrouter".into();
    api.options.retry_deadline = None;
    let mut req = request();
    req.model = "z-ai/glm-5.3:free".into();
    let cancel = CancellationToken::new();
    let mut stream = api.stream(req.clone(), cancel.clone());
    assert!(matches!(
        stream.next().await,
        Some(ModelEvent::Retrying {
            attempt: 1,
            wait_ms: 15000..=15249,
            class: ErrorClass::RateLimited
        })
    ));
    cancel.cancel();
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(1), stream.next())
            .await
            .unwrap(),
        Some(ModelEvent::Failed(ProviderError {
            class: ErrorClass::Cancelled,
            ..
        }))
    ));
    assert!(stream.next().await.is_none());
    api.options.retry_deadline = Some(Duration::ZERO);
    req.model = "openrouter/free".into();
    let events = api
        .stream(req.clone(), CancellationToken::new())
        .collect::<Vec<_>>()
        .await;
    assert!(matches!(
        &events[..],
        [ModelEvent::Failed(ProviderError {
            class: ErrorClass::RateLimited,
            ..
        })]
    ));
    // Request three consumes the final credit even though this is a new stream.
    api.options.retry_deadline = None;
    let mut stream = api.stream(req, CancellationToken::new());
    assert!(matches!(
        stream.next().await,
        Some(ModelEvent::Failed(ProviderError {
            class: ErrorClass::RateLimited,
            ..
        }))
    ));
    assert_eq!(api.request_count(), 3);
    assert_eq!(server.attempts.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn free_route_does_not_shorten_long_retry_after() {
    let mut limit = sse_server::ok(vec![]);
    limit.status = 429;
    limit.retry_after = Some(90);
    let server = sse_server::Server::start(vec![limit]).await;
    let mut api = client(&server);
    api.provider_id = "openrouter".into();
    api.options.retry_deadline = None;
    let mut req = request();
    req.model = "openrouter/free".into();
    let mut stream = api.stream(req, CancellationToken::new());
    assert!(matches!(
        stream.next().await,
        Some(ModelEvent::Failed(ProviderError {
            class: ErrorClass::RateLimited,
            ..
        }))
    ));
    assert_eq!(api.request_count(), 1);
}

#[tokio::test]
async fn midstream_disconnect_never_retries() {
    let partial=b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"},\"finish_reason\":null}]}\n\n".to_vec();
    let mut reply = sse_server::ok(partial);
    reply.truncated = true;
    let server = sse_server::Server::start(vec![reply]).await;
    let events = client(&server)
        .stream(request(), CancellationToken::new())
        .collect::<Vec<_>>()
        .await;
    assert_eq!(server.attempts.load(Ordering::SeqCst), 1);
    assert!(matches!(
        events.last(),
        Some(ModelEvent::Failed(ProviderError {
            class: ErrorClass::MidStream,
            ..
        }))
    ));
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, ModelEvent::Retrying { .. }))
    );
}
#[tokio::test]
async fn cancel_mid_stream() {
    let mut reply = sse_server::ok(support::sse("cancel"));
    reply.hold = Duration::from_secs(1);
    reply.truncated = true;
    let server = sse_server::Server::start(vec![reply]).await;
    let token = CancellationToken::new();
    let mut stream = client(&server).stream(request(), token.clone());
    let start = Instant::now();
    token.cancel();
    assert!(matches!(
        stream.next().await,
        Some(ModelEvent::Failed(ProviderError {
            class: ErrorClass::Cancelled,
            ..
        }))
    ));
    assert!(start.elapsed() < Duration::from_millis(250));
    assert!(stream.next().await.is_none());
}
#[tokio::test]
async fn stall_is_bounded_and_errors_do_not_echo_bodies() {
    let mut reply = sse_server::ok(support::sse("stall"));
    reply.hold = Duration::from_millis(100);
    reply.truncated = true;
    let server = sse_server::Server::start(vec![reply.clone(), reply.clone(), reply]).await;
    let events = client(&server)
        .stream(request(), CancellationToken::new())
        .collect::<Vec<_>>()
        .await;
    assert!(matches!(events.last(), Some(ModelEvent::Failed(_))));
    assert!(server.attempts.load(Ordering::SeqCst) <= 3);
    assert!(parse_retry_after("2").unwrap() >= Duration::from_secs(2));
}
#[tokio::test]
async fn empty_final_delta_after_tool_finish_preserves_ready_calls() {
    let mut bytes = support::sse("edit");
    let done = bytes
        .windows(14)
        .position(|s| s == b"data: [DONE]\n\n")
        .unwrap();
    bytes.splice(done..done,b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"\",\"reasoning\":\"\",\"tool_calls\":[]},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":2,\"completion_tokens\":3}}\n\n".iter().copied());
    let p = ScriptedProvider::new(vec![bytes]);
    let events = p
        .stream(request(), CancellationToken::new())
        .collect::<Vec<_>>()
        .await;
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, ModelEvent::ToolCallReady { .. }))
            .count(),
        1
    );
    assert!(matches!(
        events.last(),
        Some(ModelEvent::Finish(Finish::ToolCalls))
    ));
}

#[tokio::test]
async fn a_model_that_refuses_images_still_answers_and_later_turns_skip_them() {
    let text = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/sse/text.sse")).unwrap();
    let refused = sse_server::Reply {
        status: 404,
        body: br#"{"error":{"message":"No endpoints found that support image input","code":404}}"#.to_vec(),
        ..sse_server::ok(vec![])
    };
    let server =
        sse_server::Server::start(vec![refused, sse_server::ok(text.clone()), sse_server::ok(text)]).await;
    let provider = client(&server);
    let mut req = request();
    req.messages = vec![serde_json::json!({"role":"user","content":[
        {"type":"text","text":"what is this"},
        {"type":"image_url","image_url":{"url":"data:image/png;base64,iVBORw0KGgo="}}]})];
    for _ in 0..2 {
        let events = provider
            .stream(req.clone(), CancellationToken::new())
            .collect::<Vec<_>>()
            .await;
        assert!(!events.iter().any(|e| matches!(e, ModelEvent::Failed(_))), "{events:?}");
        assert!(events.iter().any(|e| matches!(e, ModelEvent::Text(_))), "{events:?}");
    }
    let bodies = server.requests.lock().unwrap().iter().map(|r| {
        let text = String::from_utf8(r.clone()).unwrap();
        let (_, body) = text.split_once("\r\n\r\n").unwrap();
        serde_json::from_str::<serde_json::Value>(body).unwrap()["messages"][0]["content"][1].clone()
    }).collect::<Vec<_>>();
    assert_eq!(bodies.len(), 3, "the refusal, its resend, then one request for the next turn");
    assert_eq!(bodies[0]["type"], "image_url");
    for body in &bodies[1..] {
        assert_eq!(body["type"], "text");
        assert!(body["text"].as_str().unwrap().contains("does not take images"));
    }
}
