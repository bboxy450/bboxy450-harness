// Copyright 2026 Boxy (bboxy450) and contributors.
// SPDX-License-Identifier: LicenseRef-bboxy450-Software-License-1.0-Draft
// Project: bboxy450-harness — https://github.com/bboxy450/bboxy450-harness
// License: https://github.com/bboxy450/bboxy450-harness/blob/main/LICENSE
// Credit copied/adapted/translated reuse accurately; independent inspiration credit requested.
// Policy: https://github.com/bboxy450/bboxy450-harness/blob/main/ATTRIBUTION.md
//! `cron`: a prompt fed into this harness on a five-field cron schedule
//! (local time), through the same idle-boundary wake that delivers Python
//! completions. Jobs live in `cron.json` beside the session's execution
//! records, so they survive a harness restart of the same session.
//! Field syntax follows Vixie cron (crontab(5)); no upstream code is copied.
use super::*;
use crate::protocol::TurnId;

const JOBS: usize = 32;
const PROMPT: usize = 16 * 1024;
/// Jobs whose prompt is waiting for an idle boundary.
pub(super) type Firing = Arc<std::sync::Mutex<std::collections::BTreeSet<Ulid>>>;

#[derive(Serialize, Deserialize, Clone)]
pub(super) struct Job {
    id: Ulid,
    schedule: String,
    prompt: String,
    #[serde(default)]
    fired: u64,
}

impl Job {
    fn wake_text(&self) -> String {
        format!(
            "Cron job {} ({}) fired, run {}.\n\n{}",
            self.id, self.schedule, self.fired, self.prompt
        )
    }
}

/// One parsed schedule: a bit per allowed value of each field.
#[derive(Debug, PartialEq)]
pub(super) struct Schedule {
    minute: u64,
    hour: u64,
    dom: u64,
    month: u64,
    dow: u64,
    dom_any: bool,
    dow_any: bool,
}

fn field(text: &str, low: u32, high: u32) -> Result<u64, String> {
    let mut bits = 0u64;
    for part in text.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((range, step)) => (
                range,
                step.parse::<u32>()
                    .ok()
                    .filter(|s| *s > 0)
                    .ok_or(format!("bad step in {part:?}"))?,
            ),
            None => (part, 1),
        };
        let (a, b) = if range == "*" {
            (low, high)
        } else if let Some((a, b)) = range.split_once('-') {
            (
                a.parse().map_err(|_| format!("bad value in {part:?}"))?,
                b.parse().map_err(|_| format!("bad value in {part:?}"))?,
            )
        } else {
            let a: u32 = range
                .parse()
                .map_err(|_| format!("bad value in {part:?}"))?;
            (a, if part.contains('/') { high } else { a })
        };
        if a < low || b > high || a > b {
            return Err(format!("{part:?} is outside {low}-{high}"));
        }
        for value in (a..=b).step_by(step as usize) {
            bits |= 1 << value;
        }
    }
    Ok(bits)
}

impl Schedule {
    pub(super) fn parse(text: &str) -> Result<Self, String> {
        let text = match text.trim() {
            "@hourly" => "0 * * * *",
            "@daily" | "@midnight" => "0 0 * * *",
            "@weekly" => "0 0 * * 0",
            "@monthly" => "0 0 1 * *",
            other => other,
        };
        let parts: Vec<&str> = text.split_whitespace().collect();
        let [minute, hour, dom, month, dow] = parts[..] else {
            return Err(
                "schedule needs five fields: minute hour day-of-month month day-of-week".into(),
            );
        };
        let mut dow_bits = field(dow, 0, 7)?;
        if dow_bits & (1 << 7) != 0 {
            dow_bits = (dow_bits | 1) & !(1 << 7);
        }
        Ok(Self {
            minute: field(minute, 0, 59)?,
            hour: field(hour, 0, 23)?,
            dom: field(dom, 1, 31)?,
            month: field(month, 1, 12)?,
            dow: dow_bits,
            dom_any: dom.starts_with('*'),
            dow_any: dow.starts_with('*'),
        })
    }

    /// Cron's day rule: when both day fields are restricted, either matches.
    pub(super) fn matches(&self, t: &libc::tm) -> bool {
        let bit = |bits: u64, v: i32| bits & (1 << v) != 0;
        let dom = bit(self.dom, t.tm_mday);
        let dow = bit(self.dow, t.tm_wday);
        let day = match (self.dom_any, self.dow_any) {
            (true, true) => true,
            (true, false) => dow,
            (false, true) => dom,
            (false, false) => dom || dow,
        };
        bit(self.minute, t.tm_min)
            && bit(self.hour, t.tm_hour)
            && bit(self.month, t.tm_mon + 1)
            && day
    }
}

fn local(seconds: i64) -> libc::tm {
    let mut out: libc::tm = unsafe { std::mem::zeroed() };
    let time = seconds as libc::time_t;
    unsafe { libc::localtime_r(&time, &mut out) };
    out
}

fn now_seconds() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or_default()
}

/// The next matching minute within a year, as local `YYYY-MM-DD HH:MM`.
fn next_fire(schedule: &Schedule, from: i64) -> Option<String> {
    let start = from - from.rem_euclid(60) + 60;
    (0..366 * 24 * 60).map(|n| start + n * 60).find_map(|t| {
        let tm = local(t);
        schedule.matches(&tm).then(|| {
            format!(
                "{:04}-{:02}-{:02} {:02}:{:02}",
                tm.tm_year + 1900,
                tm.tm_mon + 1,
                tm.tm_mday,
                tm.tm_hour,
                tm.tm_min
            )
        })
    })
}

/// Jobs matching this local minute and not still waiting to be delivered.
fn due_now(jobs: &mut [Job], busy: &std::collections::BTreeSet<Ulid>) -> Vec<Job> {
    let tm = local(now_seconds());
    jobs.iter_mut()
        .filter(|job| {
            !busy.contains(&job.id) && Schedule::parse(&job.schedule).is_ok_and(|s| s.matches(&tm))
        })
        .map(|job| {
            job.fired += 1;
            job.clone()
        })
        .collect()
}

impl Service {
    fn cron_path(&self) -> PathBuf {
        self.0.root.join("cron.json")
    }

    pub(super) async fn load_cron(root: &std::path::Path) -> Vec<Job> {
        tokio::fs::read(root.join("cron.json"))
            .await
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    async fn save_cron(&self, jobs: &[Job]) -> io::Result<()> {
        let temporary = self.0.root.join(format!(".{}.tmp", Ulid::new()));
        let bytes = serde_json::to_vec_pretty(jobs).map_err(io::Error::other)?;
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)
            .await?;
        file.write_all(&bytes).await?;
        file.sync_all().await?;
        tokio::fs::rename(temporary, self.cron_path()).await
    }

    pub(super) fn listing(jobs: &[Job]) -> Value {
        let now = now_seconds();
        json!({"jobs":jobs.iter().map(|job| json!({
            "id":job.id,
            "schedule":job.schedule,
            "prompt":job.prompt,
            "fired":job.fired,
            "next":Schedule::parse(&job.schedule).ok().and_then(|s| next_fire(&s, now)),
        })).collect::<Vec<_>>()})
    }

    /// `cron {schedule, prompt}` adds, `cron {delete}` removes, `cron {}` lists.
    pub(super) async fn cron(&self, args: &Value) -> Result<Value, Value> {
        let mut jobs = self.0.cron.lock().await;
        if let Some(target) = args.get("delete") {
            let target = id(&json!({"delete":target}), "delete")?;
            let before = jobs.len();
            jobs.retain(|job| job.id != target);
            if jobs.len() == before {
                return Err(fault("cron_not_found", "no cron job has that id"));
            }
            self.save_cron(&jobs)
                .await
                .map_err(|_| fault("cron_storage", "cron jobs could not be saved"))?;
            let mut out = Self::listing(&jobs);
            out["deleted"] = json!(target);
            return Ok(out);
        }
        let (schedule, prompt) = (args["schedule"].as_str(), args["prompt"].as_str());
        let (Some(schedule), Some(prompt)) = (schedule, prompt) else {
            if args.get("schedule").is_some() || args.get("prompt").is_some() {
                return Err(fault(
                    "invalid_arguments",
                    "adding a cron job takes both schedule and prompt",
                ));
            }
            return Ok(Self::listing(&jobs));
        };
        if self.0.completion.is_none() {
            return Err(fault(
                "cron_unmanaged",
                "cron prompts are delivered only into a managed harness seat",
            ));
        }
        let parsed = Schedule::parse(schedule).map_err(|e| fault("invalid_schedule", &e))?;
        if prompt.trim().is_empty() || prompt.len() > PROMPT {
            return Err(fault(
                "invalid_arguments",
                "prompt must be nonempty and at most 16 KiB",
            ));
        }
        if jobs.len() >= JOBS {
            return Err(fault("cron_full", "at most 32 cron jobs per session"));
        }
        let job = Job {
            id: Ulid::new(),
            schedule: schedule.trim().to_owned(),
            prompt: prompt.to_owned(),
            fired: 0,
        };
        jobs.push(job.clone());
        if self.save_cron(&jobs).await.is_err() {
            jobs.pop();
            return Err(fault("cron_storage", "cron job could not be saved"));
        }
        Ok(
            json!({"id":job.id,"schedule":job.schedule,"next":next_fire(&parsed, now_seconds()),
            "hint":"The prompt arrives as a new turn at each matching minute while this seat is idle. Remove it with cron {delete: id}."}),
        )
    }

    /// Wake once per matching local minute. A job whose previous prompt is
    /// still waiting for an idle boundary is skipped, never stacked.
    pub(super) async fn cron_loop(&self) {
        let firing = Firing::default();
        loop {
            let now = now_seconds();
            let wait = 60 - now.rem_euclid(60);
            tokio::select! { biased;
                _ = self.0.cancel.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_secs(wait as u64)) => {}
            }
            self.fire_due(&firing).await;
        }
    }

    pub(super) async fn fire_due(&self, firing: &Firing) {
        {
            let mut jobs = self.0.cron.lock().await;
            let due = {
                let busy = firing.lock().unwrap_or_else(|e| e.into_inner());
                due_now(&mut jobs, &busy)
            };
            if !due.is_empty() {
                let _ = self.save_cron(&jobs).await;
            }
            drop(jobs);
            for job in due {
                let Ok(context) = self.frontend_context().await else {
                    continue;
                };
                if context["guard_version"] != 1 {
                    continue;
                }
                firing
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(job.id);
                let service = self.clone();
                let firing = firing.clone();
                bbt_rt::handle().spawn(async move {
                    let text = job.wake_text();
                    service
                        .publish_wake(TurnId(Ulid::new()), &context, text)
                        .await;
                    firing
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&job.id);
                });
            }
        }
    }
}

#[cfg(test)]
mod schedule_tests {
    use super::*;

    fn tm(min: i32, hour: i32, mday: i32, mon1: i32, wday: i32) -> libc::tm {
        let mut t: libc::tm = unsafe { std::mem::zeroed() };
        (t.tm_min, t.tm_hour, t.tm_mday, t.tm_mon, t.tm_wday) = (min, hour, mday, mon1 - 1, wday);
        t
    }

    #[test]
    fn cron_wake_is_metadata_and_the_verbatim_prompt_only() {
        let job = Job {
            id: Ulid::new(),
            schedule: "15,45 * * * *".into(),
            prompt: "Read proposals.\nKeep notes.".into(),
            fired: 2,
        };
        assert_eq!(
            job.wake_text(),
            format!("Cron job {} (15,45 * * * *) fired, run 2.\n\nRead proposals.\nKeep notes.", job.id)
        );
    }

    #[test]
    fn cron_fields_match_like_crontab() {
        let every5 = Schedule::parse("*/5 * * * *").unwrap();
        assert!(every5.matches(&tm(10, 3, 1, 1, 0)));
        assert!(!every5.matches(&tm(11, 3, 1, 1, 0)));
        let weekdays = Schedule::parse("30 9 * * 1-5").unwrap();
        assert!(weekdays.matches(&tm(30, 9, 14, 12, 1)));
        assert!(!weekdays.matches(&tm(30, 9, 13, 12, 0)));
        // Sunday is 0 or 7.
        assert_eq!(
            Schedule::parse("0 0 * * 7").unwrap(),
            Schedule::parse("0 0 * * 0").unwrap()
        );
        // Both day fields restricted: either matches.
        let either = Schedule::parse("0 12 1 * 5").unwrap();
        assert!(either.matches(&tm(0, 12, 1, 6, 2)));
        assert!(either.matches(&tm(0, 12, 9, 6, 5)));
        assert!(!either.matches(&tm(0, 12, 9, 6, 4)));
        assert!(
            Schedule::parse("@hourly")
                .unwrap()
                .matches(&tm(0, 7, 3, 3, 3))
        );
        assert!(Schedule::parse("1,2/0 * * * *").is_err());
        assert!(Schedule::parse("60 * * * *").is_err());
        assert!(Schedule::parse("* * * *").is_err());
        assert!(next_fire(&every5, now_seconds()).is_some());
    }
}
