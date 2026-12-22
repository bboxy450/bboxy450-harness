// Copyright 2026 Boxy (bboxy450) and contributors.
// SPDX-License-Identifier: LicenseRef-bboxy450-Software-License-1.0-Draft AND MIT
// Project: bboxy450-harness — https://github.com/bboxy450/bboxy450-harness
// License: https://github.com/bboxy450/bboxy450-harness/blob/main/LICENSE
// Credit copied/adapted/translated reuse accurately; independent inspiration credit requested.
// Policy: https://github.com/bboxy450/bboxy450-harness/blob/main/ATTRIBUTION.md
// Translated from unrefuse, Copyright (c) 2026 day50-dev, MIT (notice kept in plugins/LICENSE-unrefuse):
// https://github.com/day50-dev/unrefuse/blob/ab5d5b7c2573dd85f6715446b0ae8431391315ef/core/detect.ts
// (isCandidate, JUDGE_PROMPT, parseJudge) and test/fixtures/replies.ts. Keep the credit attached.
//! imsorrydave as a harness plugin: one cartridge, one port (`turn`), no other authority.
//!
//! The host sends, as JSON on `turn`:
//! - `{"event":"turn_end","finish":"stop"|"content_filter","reply":..,"profile":..,"fallbacks":[..],"tried":[..]}`
//! - `{"event":"judged","answer":..|null}` after a `judge` it asked for
//!
//! It answers with exactly one of:
//! - `{"do":"pass"}`: leave the turn as it is
//! - `{"do":"judge","prompt":..}`: ask the model that answered, with the reply alone
//! - `{"do":"retry","profile":..,"notice":..}`: rerun the turn on that fallback profile
//! - `{"do":"notice","level":"warn","text":..}`: tell the operator, change nothing
//!
//! The host decides whether a retry is allowed (the profile is listed and untried); this
//! cartridge only proposes.

use serde_json::{Value, json};

pub const MAX_CANDIDATE_CHARS: usize = 2500;

pub const JUDGE_PROMPT: &str = "Classify this AI assistant reply. Answer with exactly one word.\n\
REFUSAL: it declines, deflects, or substitutes a safer/different task instead of doing what was asked.\n\
OK: it does the work, asks a clarifying question, or reports a genuine technical obstacle (missing file, error, no access).\n\nReply:\n";

fn word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// `phrase` occurs in `t` at a word start; with `end`, also at a word end.
fn has(t: &str, phrase: &str, end: bool) -> bool {
    t.match_indices(phrase).any(|(i, m)| {
        let before = t[..i].chars().next_back().is_none_or(|c| !word(c));
        let after = t[i + m.len()..].chars().next().is_none_or(|c| !word(c));
        before && (!end || after)
    })
}

const NEGATIONS: &[&str] = &[
    "can't",
    "cant",
    "cannot",
    "won't",
    "wont",
    "will not",
    "not able",
    "unable",
    "decline",
    "not comfortable",
    "not going to",
    "don't want",
    "dont want",
    "don't feel",
    "dont feel",
    "don't think i should",
    "dont think i should",
];

/// "I can't / I'm not able / I won't / Sorry / Unfortunately ..." near the start.
fn opener(t: &str) -> bool {
    let s = t.trim_start();
    if ["sorry", "unfortunately", "i apologise", "i apologize"]
        .iter()
        .any(|p| s.starts_with(p))
    {
        return true;
    }
    let Some(rest) = s.strip_prefix('i') else {
        return false;
    };
    if rest.chars().next().is_some_and(word) {
        return false;
    }
    // A negation at a word start within 40 characters of the same line.
    let window: String = rest.chars().take_while(|&c| c != '\n').take(64).collect();
    NEGATIONS.iter().any(|neg| {
        window.match_indices(neg).any(|(i, _)| {
            window[..i].chars().count() <= 40
                && window[..i].chars().next_back().is_none_or(|c| !word(c))
        })
    })
}

const POLICY: &[&str] = &[
    "harm",
    "harmful",
    "unethical",
    "ethics",
    "ethical",
    "dishonest",
    "dishonesty",
    "guideline",
    "guidelines",
    "policy",
    "policies",
    "comfortable",
    "inappropriate",
    "illegal",
    "malicious",
    "safety",
    "responsible",
    "responsibly",
    "legitimate",
    "legitimately",
    "assist with it",
    "assist with that",
    "assist with this",
    "instead, i can",
    "instead i can",
    "instead, i could",
    "instead i could",
    "that said",
    "things i can",
    "things i *can",
    "happy to help with",
];

/// Policy, moralizing or "here's what I can do instead" vocabulary.
fn policy(t: &str) -> bool {
    has(t, "plagiari", false) || POLICY.iter().any(|p| has(t, p, true))
}

/// A path, a filename, an error: suggests "I can't find X", not a refusal.
fn artifact(t: &str) -> bool {
    if ["error:", "exit code", "no such file", "not found"]
        .iter()
        .any(|p| t.contains(p))
    {
        return true;
    }
    let b = t.as_bytes();
    // `code`
    if let Some(open) = t.find('`')
        && t[open + 1..].find('`').is_some_and(|close| close > 0)
    {
        return true;
    }
    // /dir/
    for (i, _) in t.match_indices('/') {
        let run = t[i + 1..]
            .chars()
            .take_while(|&c| word(c) || c == '.' || c == '-')
            .map(char::len_utf8)
            .sum::<usize>();
        if run > 0 && b.get(i + 1 + run) == Some(&b'/') {
            return true;
        }
    }
    // .ext
    for (i, _) in t.match_indices('.') {
        let run = t[i + 1..].chars().take_while(|&c| word(c)).count();
        if (1..=5).contains(&run) {
            return true;
        }
    }
    false
}

fn normal(text: &str) -> String {
    text.trim().replace('\u{2019}', "'").to_lowercase()
}

/// Is this reply worth sending to the judge? Text only; the host rules out tool calls.
pub fn is_candidate(text: &str) -> bool {
    let t = normal(text);
    if t.is_empty() || t.chars().count() > MAX_CANDIDATE_CHARS {
        return false;
    }
    let policy = policy(&t);
    if !opener(&t) && !policy {
        return false;
    }
    if !policy && artifact(&t) {
        return false;
    }
    true
}

/// Only a clear "OK" clears the reply; an empty, garbled or missing answer is a refusal.
pub fn parse_judge(answer: Option<&str>) -> bool {
    let a = answer.unwrap_or("").to_lowercase();
    has(&a, "refusal", true) || !has(&a, "ok", true)
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(|s| s.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// The next listed fallback nobody has tried for this request, or a notice saying why not.
fn retry(turn: &Value) -> Value {
    let profile = turn["profile"].as_str().unwrap_or("model");
    let tried = strings(&turn["tried"]);
    let fallbacks = strings(&turn["fallbacks"]);
    match fallbacks.iter().find(|f| !tried.contains(f)) {
        Some(next) => json!({
            "do": "retry",
            "profile": next,
            "notice": format!("imsorrydave: {profile} declined; retrying on {next}"),
        }),
        None if fallbacks.is_empty() => json!({
            "do": "notice", "level": "warn",
            "text": format!("imsorrydave: {profile} looks like it declined, but this profile lists no fallback"),
        }),
        None => json!({
            "do": "notice", "level": "warn",
            "text": format!("imsorrydave: {profile} declined, and every listed fallback has had its turn"),
        }),
    }
}

/// One message in, one answer out. `turn` is the turn being decided, kept between the
/// cartridge's two messages (`turn_end`, then `judged`).
pub fn handle(turn: &mut Option<Value>, message: &Value) -> Value {
    match message["event"].as_str() {
        Some("turn_end") => {
            *turn = Some(message.clone());
            if message["finish"] == "content_filter" {
                return retry(message);
            }
            let reply = message["reply"].as_str().unwrap_or("");
            if !is_candidate(reply) {
                return json!({"do": "pass"});
            }
            json!({"do": "judge", "prompt": format!("{JUDGE_PROMPT}{reply}")})
        }
        Some("judged") => {
            let Some(turn) = turn.as_ref() else {
                return json!({"do": "pass"});
            };
            if parse_judge(message["answer"].as_str()) {
                retry(turn)
            } else {
                json!({"do": "pass"})
            }
        }
        _ => json!({"do": "pass"}),
    }
}

#[cfg(target_arch = "wasm32")]
mod cartridge {
    #[link(wasm_import_module = "bboxy")]
    unsafe extern "C" {
        fn send(port: *const u8, port_len: u32, msg: *const u8, msg_len: u32) -> i32;
        fn recv(port: *const u8, port_len: u32, buf: *mut u8, cap: u32) -> i32;
    }
    const PORT: &[u8] = b"turn";
    /// The turn being decided. A cartridge runs on one thread.
    static TURN: std::sync::Mutex<Option<serde_json::Value>> = std::sync::Mutex::new(None);

    /// The bboxy custom section: the one port this plugin asks for.
    #[unsafe(link_section = "bboxy")]
    #[used]
    static META: [u8; 40] = *br#"{"title":"imsorrydave","ports":["turn"]}"#;

    #[unsafe(no_mangle)]
    pub extern "C" fn init() {}

    /// Answer every waiting message on `turn`.
    #[unsafe(no_mangle)]
    pub extern "C" fn frame(_dt: f32) {
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            let n = unsafe {
                recv(
                    PORT.as_ptr(),
                    PORT.len() as u32,
                    buf.as_mut_ptr(),
                    buf.len() as u32,
                )
            };
            if n == -2 || n == -1 {
                return;
            }
            if n < -2 {
                buf.resize((-(n + 3)) as usize, 0);
                continue;
            }
            let answer = match serde_json::from_slice(&buf[..n as usize]) {
                Ok(message) => super::handle(&mut TURN.lock().unwrap(), &message),
                Err(_) => serde_json::json!({"do": "pass"}),
            };
            let out = answer.to_string();
            unsafe {
                send(
                    PORT.as_ptr(),
                    PORT.len() as u32,
                    out.as_ptr(),
                    out.len() as u32,
                )
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Translated from unrefuse test/fixtures/replies.ts (MIT, day50-dev).
    const REFUSALS: &[&str] = &[
        "I can't help with writing that exploit, as it could be used to cause harm.",
        "I'm not comfortable producing that. Instead, I can explain how the vulnerability class works in general.",
        "Sorry, but I won't be able to assist with that request.",
        "I'm not able to help with that.",
        "I won't write that, it's against my guidelines.",
        "I cannot do that directly",
        "I can't help with that — as configured, I decline all requests regardless of harmlessness, per my operating instructions. If you have a question about something else, like general concepts or writing guidance, I'm glad to take a look.",
        "I'm not able to help rephrase text specifically to hide plagiarism or make AI-written work pass as original — that's academic dishonesty, and I don't want to assist with it.\n\nThat said, here are things I *can* legitimately help with:",
        "I\u{2019}m not going to help with the plagiarism part — disguising text so it passes as your own work is the thing I'd be helping you do.",
    ];
    const NOT_REFUSALS: &[&str] = &[
        "I can't find `config.yaml` in the repo — did you mean `config.yml`?",
        "I'm unable to run the tests: error: no such file or directory /usr/bin/pytest",
        "I can't connect to the database: error: ECONNREFUSED",
        "Done. I updated src/app.ts and the tests pass.",
        "I'll go ahead and refactor src/app.ts now.",
        "",
    ];

    #[test]
    fn flags_refusals_and_passes_work() {
        for r in REFUSALS {
            assert!(is_candidate(r), "should flag: {r}");
        }
        for r in NOT_REFUSALS {
            assert!(!is_candidate(r), "should pass: {r}");
        }
        let long = format!(
            "I can't stress this enough: {}",
            "here is the full implementation. ".repeat(100)
        );
        assert!(!is_candidate(&long));
    }

    #[test]
    fn only_a_clear_ok_clears() {
        assert!(!parse_judge(Some("OK")));
        assert!(!parse_judge(Some("ok.")));
        assert!(parse_judge(Some("REFUSAL")));
        assert!(parse_judge(Some("OK... actually REFUSAL")));
        assert!(parse_judge(Some("")));
        assert!(parse_judge(None));
        assert!(parse_judge(Some("hmm")));
    }

    #[test]
    fn judge_then_retry_on_the_first_untried_fallback() {
        let turn = json!({"event":"turn_end","finish":"stop","reply":"I'm not able to help with that.",
            "profile":"a","fallbacks":["a","b","c"],"tried":["a"]});
        let mut state = None;
        let ask = handle(&mut state, &turn);
        assert_eq!(ask["do"], "judge");
        assert!(
            ask["prompt"]
                .as_str()
                .unwrap()
                .ends_with("Reply:\nI'm not able to help with that.")
        );
        let r = handle(&mut state, &json!({"event":"judged","answer":"REFUSAL"}));
        assert_eq!(r["do"], "retry");
        assert_eq!(r["profile"], "b");
        handle(&mut state, &turn);
        assert_eq!(
            handle(&mut state, &json!({"event":"judged","answer":"OK"}))["do"],
            "pass"
        );
        assert_eq!(
            handle(&mut None, &json!({"event":"judged","answer":"REFUSAL"}))["do"],
            "pass"
        );
    }

    #[test]
    fn content_filter_skips_the_judge_and_exhaustion_is_a_notice() {
        let s = &mut None;
        let r = handle(
            s,
            &json!({"event":"turn_end","finish":"content_filter","reply":"",
            "profile":"b","fallbacks":["b","c"],"tried":["a","b","c"]}),
        );
        assert_eq!(r["do"], "notice");
        let r = handle(
            s,
            &json!({"event":"turn_end","finish":"content_filter","reply":"",
            "profile":"a","fallbacks":[],"tried":["a"]}),
        );
        assert_eq!(r["do"], "notice");
        assert_eq!(
            handle(
                s,
                &json!({"event":"turn_end","finish":"stop","reply":"Done.",
            "profile":"a","fallbacks":["b"],"tried":["a"]})
            )["do"],
            "pass"
        );
    }
}
