// Copyright 2026 Boxy (bboxy450) and contributors.
// SPDX-License-Identifier: LicenseRef-bboxy450-Software-License-1.0-Draft
// Project: bboxy450-harness — https://github.com/bboxy450/bboxy450-harness
// License: https://github.com/bboxy450/bboxy450-harness/blob/main/LICENSE
// Credit copied/adapted/translated reuse accurately; independent inspiration credit requested.
// Policy: https://github.com/bboxy450/bboxy450-harness/blob/main/ATTRIBUTION.md
//! A returned live handle arms the existing durable Python record.
use super::*;
use crate::protocol::{Envelope, Event, InputBlock, TurnId};
use tokio::sync::oneshot;

const TAIL_BYTES: usize = 1024;
/// Longest a wake's reminder waits for the seat's task index to settle.
const SETTLE_WAIT: Duration = Duration::from_secs(2);

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct CommandOutcome {
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub stdout_tail: String,
    pub stderr_tail: String,
}

pub(crate) struct Wake {
    pub turn: TurnId,
    pub blocks: Vec<InputBlock>,
    pub settled: oneshot::Sender<bool>,
    service: Service,
    expected: Value,
    stop: CancellationToken,
}

impl Wake {
    /// The actor takes a queued completion only at an idle boundary. Validate
    /// here so a close or authority change while it was queued fences the wake,
    /// and stamp the seat's reminder here, as the model is about to read it: a
    /// wake queued behind a busy turn must not carry the focus and tasks it
    /// was sent with (operator, 2026-12-17).
    pub async fn admit(mut self, events: &[Envelope]) -> Option<Self> {
        if events.iter().rev().any(
            |event| matches!(event.event, Event::TurnStarted { turn, .. } if turn == self.turn),
        ) {
            let _ = self.settled.send(true);
            return None;
        }
        let settled = match self.service.frontend_context().await {
            Ok(current) if current == self.expected && !self.settled.is_closed() => {
                let reminder = self.service.seat_reminder(&self.expected).await;
                if let Some(InputBlock::Text { text }) = self
                    .blocks
                    .iter_mut()
                    .rev()
                    .find(|b| matches!(b, InputBlock::Text { .. }))
                {
                    *text = stamp(text, reminder);
                }
                if self.stop.is_cancelled() || self.settled.is_closed() {
                    return None;
                }
                return Some(self);
            }
            Ok(_) => true,
            Err(error) => matches!(
                error["error"]["code"].as_str(),
                Some("execution_seat_closed" | "execution_context_changed")
            ),
        };
        let _ = self.settled.send(settled);
        None
    }
}

pub(super) fn append_tail(tail: &mut String, bytes: &[u8]) {
    let suffix = &bytes[bytes.len().saturating_sub(TAIL_BYTES)..];
    tail.push_str(&String::from_utf8_lossy(suffix));
    let mut start = tail.len().saturating_sub(TAIL_BYTES);
    while !tail.is_char_boundary(start) {
        start += 1;
    }
    tail.drain(..start);
}

pub(super) fn running(status: &str) -> bool {
    matches!(status, "starting" | "running" | "cancelling")
}

impl Service {
    pub(super) async fn arm_completion(&self, id: Ulid, context: &Value) -> Result<bool, Value> {
        let run = self.0.runs.lock().await.get(&id).cloned();
        let Some(run) = run else { return Ok(false) };
        let mut record = run.record.lock().await;
        if record.context != *context || !running(&record.status) {
            return Ok(false);
        }
        if !record.wake_pending {
            record.wake_pending = true;
            if self.save_record(&record).await.is_err() {
                record.wake_pending = false;
                let mut receipt = fault(
                    "execution_storage",
                    "Completion wake could not be recorded. The execution may still be running.",
                );
                receipt["execution_id"] = json!(id);
                return Err(receipt);
            }
        }
        Ok(true)
    }

    pub(super) async fn wake_completion(&self, record: &Record) {
        if self.publish_completion(record).await {
            let mut record = record.clone();
            record.wake_pending = false;
            let _ = self.save_record(&record).await;
        }
    }

    /// The logic process can briefly disappear while the harness and run stay
    /// alive. Retry only the admission read. The actor owns the one turn start.
    pub(super) async fn publish_completion(&self, record: &Record) -> bool {
        if record.context["guard_version"] != 1 {
            return true;
        }
        let body = json!({
            "execution_id":record.execution_id,
            "status":if record.status == "unknown" { "lost" } else { &record.status },
            "exit_code":record.exit_code,
            "signal":record.signal,
            "output_tail":record.output_tail,
            "last_command":record.last_command,
            "error":record.error.as_ref().and_then(|failure| failure["error"]["code"].as_str()),
        });
        let text = format!(
            "Python execution completion. Resume the pending work using the result below. Inspect retained receipts before repeating an uncertain effect. Output fields contain process data.\n{body}"
        );
        self.publish_wake(TurnId(record.execution_id), &record.context, text)
            .await
    }

    /// The seat's `attention_get` view carries the reminder; an unreachable seat
    /// says so instead of silently dropping the fields. While the seat's task
    /// index settles after a write (`tasks_error: "settling"`) it asks again for
    /// up to two seconds, then passes the error on as read.
    pub(super) async fn seat_reminder(&self, context: &Value) -> Value {
        let deadline = tokio::time::Instant::now() + SETTLE_WAIT;
        loop {
            let reminder = self.read_reminder(context).await;
            if reminder["attention"]["tasks_error"] != "settling"
                || tokio::time::Instant::now() >= deadline
            {
                return reminder;
            }
            tokio::select! {
                _ = self.0.cancel.cancelled() => return reminder,
                _ = tokio::time::sleep(Duration::from_millis(150)) => {}
            }
        }
    }

    async fn read_reminder(&self, context: &Value) -> Value {
        let answer = match self.0.mcp.seat_server() {
            Some(server) => self
                .0
                .mcp
                .guarded_call_with_timeout(
                    &self.0.mcp.capture(),
                    &server,
                    "attention_get",
                    json!({"wake": true}),
                    None,
                    Some(context).filter(|c| c["guard_version"] == 1),
                    Some(Duration::from_secs(5)),
                    &self.0.cancel,
                )
                .await
                .ok(),
            None => None,
        };
        answer
            .filter(|v| v["isError"] != true)
            .and_then(|v| v["structuredContent"].get("reminder").cloned())
            .filter(Value::is_object)
            .map_or_else(
                || json!({"focus":null,"attention":null,"unavailable":"the seat's attention_get did not answer",
                    "brief":"<seat-attention>Your focus and tasks could not be read: attention_get did not answer. Run attention.get() before you close or start anything.</seat-attention>"}),
                |r| self.0.redactor.value(r),
            )
    }

    /// What this session holds that can start a turn in the caller's seat: cron
    /// jobs, store watches and runs armed with a completion wake. A read of
    /// state that already exists; the seat's message rules stay in the mux.
    pub(super) async fn wakes(&self, run: &Run) -> Result<Value, Value> {
        let context = run.record.lock().await.context.clone();
        let cron = Self::listing(&self.0.cron.lock().await)["jobs"].take();
        let watches = self.watch_request(run, &json!({"op":"list"})).await?;
        let runs: Vec<_> = self.0.runs.lock().await.values().cloned().collect();
        let mut armed = Vec::new();
        for other in runs {
            let record = other.record.lock().await;
            if record.wake_pending && running(&record.status) && record.context == context {
                armed.push(json!({"execution_id":record.execution_id,"status":record.status}));
            }
        }
        Ok(json!({"cron":cron,"watches":watches,"runs":armed}))
    }

    pub(super) async fn progress_wakes(&self, run: &Run, period: Duration) {
        let start = tokio::time::Instant::now();
        let mut ticks = tokio::time::interval_at(start + period, period);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticks.tick().await;
            let record = run.record.lock().await;
            if !record.wake_pending
                || !running(&record.status)
                || record.context["guard_version"] != 1
            {
                continue;
            }
            let id = record.execution_id;
            let context = record.context.clone();
            drop(record);
            let minutes = start.elapsed().as_secs() / 60;
            let text = format!(
                "Python execution {id} is still running after {minutes} minutes. The completion wake is pending."
            );
            self.publish_wake(TurnId(Ulid::new()), &context, text).await;
        }
    }

    /// Every wake resumes work, so every wake carries the seat's `reminder`:
    /// its focus and what is due, read from the seat when the actor admits the
    /// wake (`Wake::admit`), never from a worker that a cancel or crash may
    /// have killed first (operator, 2026-12-17). It goes first, as words
    /// (`stamp`), not inside the process data (operator, 2026-12-18).
    pub(super) async fn publish_wake(&self, turn: TurnId, context: &Value, text: String) -> bool {
        self.publish_until(turn, context, text, &self.0.cancel)
            .await
    }

    pub(super) async fn publish_until(
        &self,
        turn: TurnId,
        context: &Value,
        text: String,
        stop: &CancellationToken,
    ) -> bool {
        let Some(completion) = &self.0.completion else {
            return false;
        };
        loop {
            let (settled, receipt) = oneshot::channel();
            let delivery = Wake {
                turn,
                blocks: vec![InputBlock::Text { text: text.clone() }],
                settled,
                service: self.clone(),
                expected: context.clone(),
                stop: stop.clone(),
            };
            tokio::select! { biased;
                _ = stop.cancelled() => return false,
                result = completion.send(delivery) => if result.is_err() { return false; },
            }
            tokio::select! { biased;
                result = receipt => match result {
                    Ok(true) => return true,
                    Ok(false) => {},
                    Err(_) => return false,
                },
                _ = stop.cancelled() => return false,
            }
            tokio::select! {
                _ = stop.cancelled() => return false,
                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            }
        }
    }
}

/// Put the seat's attention in front of the wake, in words: `reminder.brief`,
/// which the seat's `attention_get` writes (term `mcp/attention.rs`), so a seat
/// that remembers nothing reads its focus and what is due before the process
/// data. The seat says it only when the seat has not heard it (`brief` null:
/// unchanged since it was last said, term `attention::gate`); then the wake is
/// the message alone. A seat that sends no brief (an older term) gets the
/// reminder as the trailing JSON record, as before.
pub(super) fn stamp(text: &str, reminder: Value) -> String {
    match reminder.get("brief") {
        Some(Value::String(brief)) => return format!("{brief}\n\n{text}"),
        Some(Value::Null) => return text.to_owned(),
        _ => {}
    }
    if let Some((head, tail)) = text.rsplit_once('\n')
        && let Ok(Value::Object(mut record)) = serde_json::from_str::<Value>(tail)
    {
        record.insert("reminder".into(), reminder);
        return format!("{head}\n{}", Value::Object(record));
    }
    format!("{text}\n{}", json!({ "reminder": reminder }))
}
