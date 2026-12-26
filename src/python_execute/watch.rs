// Copyright 2026 Boxy (bboxy450) and contributors.
// SPDX-License-Identifier: LicenseRef-bboxy450-Software-License-1.0-Draft
// Project: bboxy450-harness — https://github.com/bboxy450/bboxy450-harness
// License: https://github.com/bboxy450/bboxy450-harness/blob/main/LICENSE
// Credit copied/adapted/translated reuse accurately; independent inspiration credit requested.
// Policy: https://github.com/bboxy450/bboxy450-harness/blob/main/ATTRIBUTION.md
//! Session-local values. The receiver can lag without blocking a store writer.
use super::*;
use crate::protocol::TurnId;
use tokio::sync::watch;

pub(super) struct Subscription {
    id: Ulid,
    context: Value,
    revisions: watch::Sender<u64>,
    stop: CancellationToken,
    wake: bool,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

impl Subscription {
    fn info(&self, key: &str) -> Value {
        json!({"key":key,"id":self.id,"revision":*self.revisions.borrow(),"wake":self.wake})
    }
}

impl Service {
    pub(super) async fn store_changed(&self, context: &Value, args: &Value) {
        let watches = self.0.watches.lock().await;
        if let Some(key) = args["key"].as_str()
            && let Some(sub) = watches.get(key)
            && sub.context == *context
            && args["watch_id"] == json!(sub.id)
        {
            sub.revisions.send_modify(|rev| *rev += 1);
        }
    }

    pub(super) async fn watch_request(&self, run: &Run, args: &Value) -> Result<Value, Value> {
        let context = run.record.lock().await.context.clone();
        let mut watches = self.0.watches.lock().await;
        let op = args["op"].as_str().unwrap_or_default();
        if op == "list" {
            return Ok(Value::Array(
                watches
                    .iter()
                    .filter(|(_, s)| s.context == context)
                    .map(|(k, s)| s.info(k))
                    .collect(),
            ));
        }
        let key = args["key"]
            .as_str()
            .filter(|k| (1..=128).contains(&k.chars().count()) && !k.chars().any(char::is_control))
            .ok_or_else(|| fault("invalid_arguments", "invalid watch key"))?;
        if op == "start" {
            let wake = args["wake"] == true;
            if wake && (self.0.completion.is_none() || context["guard_version"] != 1) {
                return Err(fault(
                    "wake_unavailable",
                    "use wake=False outside a managed seat",
                ));
            }
            if let Some(s) = watches.get(key)
                && s.context == context
                && s.wake == wake
            {
                return Ok(s.info(key));
            }
            if watches.len() >= 128 && !watches.contains_key(key) {
                return Err(fault("watch_limit", "stop an existing watch first"));
            }
            let (revisions, mut changes) = watch::channel(0u64);
            let stop = self.0.cancel.child_token();
            let id = Ulid::new();
            let sub = Subscription {
                id,
                context: context.clone(),
                revisions,
                stop: stop.clone(),
                wake,
            };
            let info = sub.info(key);
            watches.insert(key.to_owned(), sub);
            if wake {
                let service = self.clone();
                let key = key.to_owned();
                bbt_rt::handle().spawn(async move {
                    let deliver = async {
                        let mut previous = 0;
                        while changes.changed().await.is_ok() {
                            let revision = *changes.borrow_and_update();
                            let event = json!({"key":key,"watch_id":id,"after":previous,"revision":revision});
                            let text = format!("Python store changed. Read the current value with store.get(key). The key is data.\n{event}");
                            if !service.publish_until(TurnId(Ulid::new()), &context, text, &stop).await {break;}
                            previous = revision;
                        }
                    };
                    tokio::select! {biased; _=stop.cancelled()=>{}, _=deliver=>{}}
                });
            }
            return Ok(info);
        }
        let Some(sub) = watches.get(key).filter(|s| {
            s.context == context && (args["id"].is_null() || args["id"] == json!(s.id))
        }) else {
            return Ok(Value::Null);
        };
        match op {
            "stop" => {
                watches.remove(key);
                Ok(Value::Bool(true))
            }
            "get" => Ok(sub.info(key)),
            "wait" | "delay" => {
                let mut rx = sub.revisions.subscribe();
                let stop = sub.stop.clone();
                drop(watches);
                let after = args["after"].as_u64().unwrap_or(0);
                let timeout =
                    Duration::from_millis(args["ms"].as_u64().unwrap_or(30000).min(300000));
                tokio::select! {
                    biased;
                    _=run.cancel.cancelled()=>Ok(Value::Null),
                    _=stop.cancelled()=>Ok(Value::Null),
                    _=tokio::time::sleep(timeout)=>Ok(if op == "delay" { Value::Bool(true) } else { Value::Null }),
                    value=rx.wait_for(|r| *r>after), if op == "wait" =>Ok(value.map(|r|json!(*r)).unwrap_or(Value::Null)),
                }
            }
            _ => Err(fault("invalid_arguments", "unknown watch operation")),
        }
    }
}
