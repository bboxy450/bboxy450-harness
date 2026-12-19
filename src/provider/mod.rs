// Copyright 2026 Boxy (bboxy450) and contributors.
// SPDX-License-Identifier: LicenseRef-bboxy450-Software-License-1.0-Draft
// Project: bboxy450-harness — https://github.com/bboxy450/bboxy450-harness
// License: https://github.com/bboxy450/bboxy450-harness/blob/main/LICENSE
// Credit copied/adapted/translated reuse accurately; independent inspiration credit requested.
// Policy: https://github.com/bboxy450/bboxy450-harness/blob/main/ATTRIBUTION.md
use crate::{
    protocol::{ErrorClass, Usage},
    redact::{Secret, Set},
};
use futures_core::Stream;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    pin::Pin,
    sync::Arc,
    time::{Duration, SystemTime},
};
use tokio_util::sync::CancellationToken;
mod anthropic;
mod anthropic_parser;
mod http;
pub use anthropic::Anthropic;
pub mod parser;
pub mod profile;
#[derive(Clone, Debug)]
pub struct Caps {
    pub images: bool,
    pub reasoning: bool,
    pub tool_choice: bool,
    pub context_tokens: u64,
}
pub type WireMessage = Value;
pub fn tools_wire(tools: &[ToolDef]) -> Value {
    json!(
        tools
            .iter()
            .map(|t| json!({"type":"function","function":t.clone().portable()}))
            .collect::<Vec<_>>()
    )
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}
impl ToolDef {
    /// The same tool with a schema every provider accepts at the root.
    pub fn portable(self) -> Self {
        let (parameters, description) = flatten_top_level(self.parameters, self.description);
        Self {
            name: self.name,
            description,
            parameters,
        }
    }
}
/// Anthropic refuses `oneOf`, `anyOf` and `allOf` at the top of a tool schema with
/// HTTP 400 (observed 2026-12-17); Gemini and OpenAI's root context reject them too.
/// One such MCP tool fails every turn, so every wire sends a plain object root: the
/// branches' properties merge into it, `allOf` requirements stay required, and
/// `oneOf`/`anyOf` requirement groups move into the description.
fn flatten_top_level(mut schema: Value, mut description: String) -> (Value, String) {
    let Some(object) = schema.as_object_mut() else {
        return (schema, description);
    };
    let mut groups = Vec::new();
    for key in ["allOf", "oneOf", "anyOf"] {
        let Some(Value::Array(branches)) = object.remove(key) else {
            continue;
        };
        let mut alternatives = Vec::new();
        for branch in branches {
            if let Some(properties) = branch["properties"].as_object() {
                let merged = object.entry("properties").or_insert_with(|| json!({}));
                if let Some(merged) = merged.as_object_mut() {
                    for (name, property) in properties {
                        merged.entry(name).or_insert_with(|| property.clone());
                    }
                }
            }
            let required = branch["required"]
                .as_array()
                .map(|names| names.iter().filter_map(Value::as_str).collect::<Vec<_>>())
                .unwrap_or_default();
            if key == "allOf" {
                let top = object.entry("required").or_insert_with(|| json!([]));
                if let Some(top) = top.as_array_mut() {
                    for name in required {
                        if !top.iter().any(|v| v == name) {
                            top.push(json!(name));
                        }
                    }
                }
            } else if !required.is_empty() {
                alternatives.push(format!("({})", required.join(", ")));
            }
        }
        if !alternatives.is_empty() {
            let quantity = if key == "oneOf" {
                "exactly one"
            } else {
                "at least one"
            };
            groups.push(format!(
                "Input constraint: provide {quantity} of these parameter groups: {}.",
                alternatives.join(" | ")
            ));
        }
    }
    object.entry("type").or_insert_with(|| json!("object"));
    for group in groups {
        if !description.is_empty() {
            description.push_str("\n\n");
        }
        description.push_str(&group);
    }
    (schema, description)
}
#[derive(Clone, Debug)]
pub enum ToolChoice {
    Auto,
    None,
    Required,
    Named(String),
}
#[derive(Clone, Debug)]
pub struct ModelRequest {
    pub model: String,
    pub messages: Vec<WireMessage>,
    pub tools: Vec<ToolDef>,
    pub tool_choice: ToolChoice,
    pub max_tokens: Option<u32>,
    pub stable_prefix: usize,
}
#[derive(Clone, Debug, PartialEq)]
pub enum ModelEvent {
    Retrying {
        attempt: u32,
        wait_ms: u64,
        class: ErrorClass,
    },
    Text(String),
    Reasoning(String),
    ReasoningOpaque(Value),
    ToolCallDelta {
        index: u8,
        id: Option<String>,
        name: Option<String>,
        args: String,
    },
    ToolCallReady {
        index: u8,
        id: String,
        name: String,
        args_raw: String,
        args: Result<Value, String>,
    },
    Usage(Usage),
    Finish(Finish),
    Failed(ProviderError),
}
#[derive(Clone, Debug, PartialEq)]
pub enum Finish {
    Stop,
    ToolCalls,
    Length,
    ContentFilter,
}
#[derive(Clone, Debug, PartialEq)]
pub struct ProviderError {
    pub class: ErrorClass,
    pub message: String,
}
impl ProviderError {
    pub fn new(class: ErrorClass, message: impl Into<String>) -> Self {
        Self {
            class,
            message: message.into(),
        }
    }
}
impl std::fmt::Display for ProviderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}: {}", self.class, self.message)
    }
}
impl std::error::Error for ProviderError {}
pub trait Provider: Send + Sync {
    fn id(&self) -> &str {
        "custom"
    }
    fn caps(&self) -> Caps;
    fn stream(
        &self,
        req: ModelRequest,
        cancel: CancellationToken,
    ) -> Pin<Box<dyn Stream<Item = ModelEvent> + Send>>;
}
#[derive(Clone)]
pub struct OpenAiCompat {
    pub provider_id: String,
    http: http::Http,
    pub redactor: Set,
    pub options: Options,
    /// Set once the endpoint refused a request for its images; later requests
    /// send each image as a text note from the start.
    text_only: Arc<std::sync::atomic::AtomicBool>,
}
#[derive(Clone, Debug)]
pub struct Options {
    pub retry_deadline: Option<Duration>,
    pub max_requests: Option<u32>,
    pub backoff: Duration,
    pub read_stall: Duration,
}
impl Default for Options {
    fn default() -> Self {
        Self {
            retry_deadline: None,
            max_requests: None,
            backoff: Duration::from_secs(5),
            read_stall: Duration::from_secs(600),
        }
    }
}
impl OpenAiCompat {
    fn send(
        &self,
        mut req: ModelRequest,
        cancel: CancellationToken,
    ) -> Pin<Box<dyn Stream<Item = ModelEvent> + Send>> {
        for message in &mut req.messages {
            filter_opaque(message, self.id());
        }
        let choice = match req.tool_choice {
            ToolChoice::Auto => json!("auto"),
            ToolChoice::None => json!("none"),
            ToolChoice::Required => json!("required"),
            ToolChoice::Named(name) => json!({"type":"function","function":{"name":name}}),
        };
        let mut body = json!({"model":req.model,"messages":self.redactor.value(json!(req.messages)),"stream":true,"stream_options":{"include_usage":true},"reasoning":{"exclude":false}});
        if !req.tools.is_empty() {
            body["tools"] = tools_wire(&req.tools);
            body["tool_choice"] = choice;
        }
        if let Some(max) = req.max_tokens {
            body["max_tokens"] = json!(max);
        }
        if let Some(models) = free_fallback(self.id(), &req.model) {
            body["models"] = models;
        }
        let mut options = self.options.clone();
        if self.id() == "openrouter"
            && (req.model.ends_with(":free") || req.model == "openrouter/free")
            && options.retry_deadline.is_none()
        {
            options.retry_deadline = Some(Duration::from_secs(60));
            options.backoff = Duration::from_secs(15);
        }
        self.http.stream(body, options, cancel)
    }
    pub fn request_count(&self) -> u32 {
        self.http.request_count()
    }
    pub fn new(
        endpoint: &str,
        key: Secret,
        redactor: Set,
        options: Options,
    ) -> Result<Self, ProviderError> {
        profile::validate_endpoint(endpoint)?;
        Ok(Self {
            provider_id: if reqwest::Url::parse(endpoint)
                .ok()
                .and_then(|u| u.host_str().map(str::to_owned))
                .as_deref()
                == Some("openrouter.ai")
            {
                "openrouter".into()
            } else {
                "openai-compatible".into()
            },
            http: http::Http::new(
                format!("{}/chat/completions", endpoint.trim_end_matches('/')),
                key,
                http::Format::OpenAi,
            )?,
            redactor,
            options,
            text_only: Default::default(),
        })
    }
}
/// Replace each image part with a text note, for a model that takes no images.
/// Returns whether there was any.
fn images_as_text(messages: &mut [Value]) -> bool {
    let mut any = false;
    for part in messages
        .iter_mut()
        .filter_map(|m| m["content"].as_array_mut())
        .flatten()
        .filter(|p| p["type"] == "image_url")
    {
        *part = json!({"type":"text","text":"[An image was attached here. This model does not take images, so it was not sent.]"});
        any = true;
    }
    any
}
impl Provider for OpenAiCompat {
    fn id(&self) -> &str {
        &self.provider_id
    }
    fn caps(&self) -> Caps {
        Caps {
            images: true,
            reasoning: true,
            tool_choice: true,
            context_tokens: 128_000,
        }
    }
    /// A request carrying images that is refused before any output (the model takes
    /// no images, or every vision endpoint is down) is sent once more with each image
    /// as a text note, so an attachment never stalls a session that replays it.
    fn stream(
        &self,
        mut req: ModelRequest,
        cancel: CancellationToken,
    ) -> Pin<Box<dyn Stream<Item = ModelEvent> + Send>> {
        use futures_util::StreamExt;
        if self.text_only.load(std::sync::atomic::Ordering::Relaxed) {
            images_as_text(&mut req.messages);
        }
        let mut plain = req.clone();
        if !images_as_text(&mut plain.messages) {
            return self.send(req, cancel);
        }
        let this = self.clone();
        let mut first = self.send(req, cancel.clone());
        Box::pin(async_stream::stream! {
            let mut output = false;
            while let Some(event) = first.next().await {
                if let ModelEvent::Failed(error) = &event
                    && !output
                    && !matches!(error.class, ErrorClass::Cancelled | ErrorClass::Auth)
                {
                    if error.class == ErrorClass::BadRequest {
                        this.text_only.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    let mut second = this.send(plain, cancel);
                    while let Some(event) = second.next().await {
                        yield event;
                    }
                    return;
                }
                output |= !matches!(event, ModelEvent::Retrying { .. });
                yield event;
            }
        })
    }
}
/// A free OpenRouter model is often rate-limited upstream while other free
/// models are idle. OpenRouter tries `models` in order, so a free request falls
/// through to its free router instead of failing; usage names the model that
/// answered.
fn free_fallback(provider: &str, model: &str) -> Option<serde_json::Value> {
    (provider == "openrouter" && model.ends_with(":free"))
        .then(|| json!([model, "openrouter/free"]))
}
pub fn parse_retry_after(value: &str) -> Option<Duration> {
    value
        .parse::<u64>()
        .ok()
        .map(Duration::from_secs)
        .or_else(|| {
            httpdate::parse_http_date(value)
                .ok()?
                .duration_since(SystemTime::now())
                .ok()
        })
}
#[derive(Clone)]
pub struct ScriptedProvider {
    pub rounds: Arc<Vec<Vec<u8>>>,
    pub calls: Arc<std::sync::atomic::AtomicUsize>,
    pub delay: Duration,
}
impl ScriptedProvider {
    pub fn new(rounds: Vec<Vec<u8>>) -> Self {
        Self {
            rounds: Arc::new(rounds),
            calls: Arc::default(),
            delay: Duration::ZERO,
        }
    }
}
impl Provider for ScriptedProvider {
    fn id(&self) -> &str {
        "scripted"
    }
    fn caps(&self) -> Caps {
        Caps {
            images: true,
            reasoning: true,
            tool_choice: true,
            context_tokens: 128_000,
        }
    }
    fn stream(
        &self,
        _req: ModelRequest,
        cancel: CancellationToken,
    ) -> Pin<Box<dyn Stream<Item = ModelEvent> + Send>> {
        let this = self.clone();
        Box::pin(async_stream::stream! {
         let index=this.calls.fetch_add(1,std::sync::atomic::Ordering::SeqCst);let Some(bytes)=this.rounds.get(index) else{yield ModelEvent::Failed(ProviderError::new(ErrorClass::Malformed,"script exhausted"));return;};
         let mut parser=parser::SseParser::default();
         for chunk in bytes.split(|b|*b==0){let mut clean=chunk.to_vec();while let Some(i)=clean.windows(7).position(|w|w==b"#split\n"){clean.drain(i..i+7);}for byte in &clean{
          if !this.delay.is_zero(){tokio::select!{biased;_=cancel.cancelled()=>{yield ModelEvent::Failed(ProviderError::new(ErrorClass::Cancelled,"cancelled"));return;},_=tokio::time::sleep(this.delay)=>{}}}
          if cancel.is_cancelled(){yield ModelEvent::Failed(ProviderError::new(ErrorClass::Cancelled,"cancelled"));return;}
          for event in parser.feed(&[*byte]){let terminal=matches!(event,ModelEvent::Finish(_)|ModelEvent::Failed(_));yield event;if terminal{return;}}
         }}for e in parser.end(){yield e;}
        })
    }
}

#[derive(Clone)]
pub struct FailedProvider(pub ProviderError);
impl Provider for FailedProvider {
    fn id(&self) -> &str {
        "unconfigured"
    }
    fn caps(&self) -> Caps {
        Caps {
            images: false,
            reasoning: false,
            tool_choice: false,
            context_tokens: 0,
        }
    }
    fn stream(
        &self,
        _: ModelRequest,
        _: CancellationToken,
    ) -> Pin<Box<dyn Stream<Item = ModelEvent> + Send>> {
        let error = self.0.clone();
        Box::pin(futures_util::stream::once(async move {
            ModelEvent::Failed(error)
        }))
    }
}

/// A sealed payload is replayable only by its original provider.
pub(super) fn filter_opaque(message: &mut Value, provider: &str) {
    if let Some(opaque) = message.get("reasoning_details")
        && opaque.get("provider").is_some()
    {
        let own = opaque["provider"].as_str() == Some(provider);
        let data = opaque.get("data").cloned();
        if let Some(object) = message.as_object_mut() {
            object.remove("reasoning_details");
            if own && let Some(data) = data {
                object.insert("reasoning_details".into(), data);
            }
        }
    }
}
#[cfg(test)]
mod free_fallback_tests {
    use super::free_fallback;
    #[test]
    fn only_a_named_free_openrouter_model_falls_through_to_the_free_router() {
        assert_eq!(
            free_fallback("openrouter", "z-ai/glm-5.3:free"),
            Some(serde_json::json!(["z-ai/glm-5.3:free", "openrouter/free"]))
        );
        assert_eq!(free_fallback("openrouter", "openrouter/free"), None);
        assert_eq!(free_fallback("openrouter", "anthropic/claude-haiku"), None);
        assert_eq!(free_fallback("openai-compatible", "x:free"), None);
    }
}
