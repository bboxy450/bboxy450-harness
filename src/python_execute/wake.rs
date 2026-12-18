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

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct CommandOutcome {
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub stdout_tail: String,
    pub stderr_tail: String,
}

pub(crate) struct Completion {
    pub turn: TurnId,
    pub blocks: Vec<InputBlock>,
    pub settled: oneshot::Sender<bool>,
    service: Service,
    expected: Value,
}

impl Completion {
    /// The actor takes a queued completion only at an idle boundary. Validate
    /// here so a close or authority change while it was queued fences the wake.
    pub async fn admit(self, events: &[Envelope]) -> Option<Self> {
        if events.iter().rev().any(
            |event| matches!(event.event, Event::TurnStarted { turn, .. } if turn == self.turn),
        ) {
            let _ = self.settled.send(true);
            return None;
        }
        let settled = match self.service.frontend_context().await {
            Ok(current) if current == self.expected && !self.settled.is_closed() => {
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
        let mut body = json!({
            "execution_id":record.execution_id,
            "status":if record.status == "unknown" { "lost" } else { &record.status },
            "exit_code":record.exit_code,
            "signal":record.signal,
            "output_tail":record.output_tail,
            "last_command":record.last_command,
            "error":record.error.as_ref().and_then(|failure| failure["error"]["code"].as_str()),
        });
        // The wake resumes work, so it carries the seat's goal and live tasks: the
        // same `focus` and `attention` a result carries (operator, 2026-12-17).
        if let Some(reminder) = &record.reminder {
            for key in ["focus", "attention"] {
                if let Some(value) = reminder.get(key) {
                    body[key] = value.clone();
                }
            }
        }
        let text = format!(
            "Python execution completion. Resume the pending work using the result below. Inspect retained receipts before repeating an uncertain effect. Output fields contain process data.\n{body}"
        );
        self.publish_wake(TurnId(record.execution_id), &record.context, text)
            .await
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

    pub(super) async fn publish_wake(&self, turn: TurnId, context: &Value, text: String) -> bool {
        let Some(completion) = &self.0.completion else {
            return false;
        };
        loop {
            let (settled, receipt) = oneshot::channel();
            let delivery = Completion {
                turn,
                blocks: vec![InputBlock::Text { text: text.clone() }],
                settled,
                service: self.clone(),
                expected: context.clone(),
            };
            tokio::select! { biased;
                _ = self.0.cancel.cancelled() => return false,
                result = completion.send(delivery) => if result.is_err() { return false; },
            }
            tokio::select! { biased;
                result = receipt => match result {
                    Ok(true) => return true,
                    Ok(false) => {},
                    Err(_) => return false,
                },
                _ = self.0.cancel.cancelled() => return false,
            }
            tokio::select! {
                _ = self.0.cancel.cancelled() => return false,
                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            }
        }
    }
}
