// Copyright 2026 Boxy (bboxy450) and contributors.
// SPDX-License-Identifier: LicenseRef-bboxy450-Software-License-1.0-Draft
// Project: bboxy450-harness — https://github.com/bboxy450/bboxy450-harness
// License: https://github.com/bboxy450/bboxy450-harness/blob/main/LICENSE
// Credit copied/adapted/translated reuse accurately; independent inspiration credit requested.
// Policy: https://github.com/bboxy450/bboxy450-harness/blob/main/ATTRIBUTION.md
// Adapted from bboxy450-wasm host.rs (the cartridge port ABI and its bounded calls):
// https://github.com/bboxy450/bboxy450-singularity/blob/6cf922fa0580f70fc54ae7366a111ebc48755dff/crates/bboxy450-wasm/src/host.rs
//! Plugins: WASM cartridges the engine asks at a turn end.
//!
//! A plugin is a cartridge on the bboxy450-wasm ABI that does not draw: it imports only
//! `bboxy.send`, `bboxy.recv` and `bboxy.log`, exports `memory` and `frame(f32)`, and gets one
//! port, `turn`. It has no network, files or environment. It proposes; the engine decides.
//!
//! | step | host → plugin (`turn`) | plugin → host |
//! |---|---|---|
//! | turn end | `{"event":"turn_end","finish","reply","profile","fallbacks","tried"}` | an [`Action`] |
//! | after `judge` | `{"event":"judged","answer"}` (null when the judge failed) | an [`Action`] |
//!
//! A profile enables plugins in its frontmatter (`plugins: {imsorrydave: {fallbacks: [b, c]}}`).
//! Listing a fallback is the operator's consent that this session may go to that profile; a
//! retry anywhere else is refused here, whatever the plugin asks ([`admit`]).
//!
//! Both seat kinds ask through [`consult`]. A model seat reruns the round on the fallback's
//! model; an ACP agent seat replaces its agent with the fallback's, handing it the
//! conversation, and resends the turn. When an agent seat's fallback is a model profile,
//! which is another backend, the turn ends and the seat asks its host to fork the session
//! from before that turn onto the profile and run the prompt there (`Host::fork`). An ACP seat has no one-shot channel to its agent, so
//! its judge is the plain model profile the grant names (`judge: <profile>`); without one a
//! judge request is answered null, and imsorrydave then goes by its phrase heuristic alone.
//!
//! The wasm comes from `~/.bboxy450-harness/plugins/<name>.wasm` when that file exists, so an
//! agent can rebuild a plugin and drop it in, else from the copy built into the harness.

use crate::provider::Provider;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};
use wasmtime::{Caller, Config, Engine, Linker, Module, Store, StoreLimits, StoreLimitsBuilder};

/// What a profile grants one plugin.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct Grant {
    /// Profiles this session may be rerun on, in the order to try them.
    #[serde(default)]
    pub fallbacks: Vec<String>,
    /// The model profile that judges for an ACP agent seat. A model seat asks its own model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judge: Option<String>,
}

/// The plugins built into the harness. imsorrydave is translated from unrefuse (MIT); its
/// notice ships beside it in `plugins/LICENSE-unrefuse`.
pub const BUNDLED: &[(&str, &[u8])] = &[("imsorrydave", include_bytes!("../plugins/imsorrydave.wasm"))];

/// The bytes of plugin `name`: the operator's copy in `root` first, then the bundled one.
pub fn wasm(root: Option<&Path>, name: &str) -> Option<Vec<u8>> {
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
    {
        return None;
    }
    if let Some(bytes) = root.and_then(|r| std::fs::read(r.join(format!("{name}.wasm"))).ok()) {
        return Some(bytes);
    }
    BUNDLED
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, b)| b.to_vec())
}

/// Where operator plugins live: beside the profiles.
pub fn root(profiles: &Path) -> Option<PathBuf> {
    profiles.parent().map(|p| p.join("plugins"))
}

/// One plugin answer. Anything unreadable is [`Action::Pass`].
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    Pass,
    Judge(String),
    Retry { profile: String, notice: String },
    Notice { warn: bool, text: String },
}
impl Action {
    pub fn parse(bytes: &[u8]) -> Self {
        let Ok(v) = serde_json::from_slice::<Value>(bytes) else {
            return Action::Pass;
        };
        let s = |k: &str| v[k].as_str().unwrap_or_default().to_owned();
        match v["do"].as_str() {
            Some("judge") => Action::Judge(s("prompt")),
            Some("retry") => Action::Retry {
                profile: s("profile"),
                notice: s("notice"),
            },
            Some("notice") => Action::Notice {
                warn: v["level"] != "info",
                text: s("text"),
            },
            _ => Action::Pass,
        }
    }
}

/// The host's rule: a retry goes only to a profile the grant lists and this request has not tried.
pub fn admit(profile: &str, grant: &Grant, tried: &[String]) -> bool {
    grant.fallbacks.iter().any(|f| f == profile) && !tried.iter().any(|t| t == profile)
}

/// The failure code of a reply a plugin had rerun elsewhere: shown, never replayed to a model.
pub const REFUSED: &str = "refused";

/// The most messages one turn end may exchange with one plugin.
pub const MAX_EXCHANGES: usize = 4;

/// What one turn needs to consult its profile's plugins.
pub struct Turn {
    /// The profile the turn starts on.
    pub profile: String,
    /// Each enabled plugin, by name, with its grant.
    pub grants: Vec<(String, Grant)>,
    /// Where operator plugin wasm lives.
    pub root: Option<PathBuf>,
    profiles: PathBuf,
    redactor: crate::redact::Set,
}
impl Turn {
    /// The plugins of profile `name` under `profiles`, or None when it enables none.
    pub async fn load(
        profiles: &Path,
        name: Option<&str>,
        redactor: crate::redact::Set,
    ) -> Option<Arc<Self>> {
        let name = name?;
        let profile = read_profile(profiles, name).await.ok()?;
        if profile.plugins.is_empty() {
            return None;
        }
        Some(Arc::new(Turn {
            profile: name.into(),
            grants: profile.plugins.into_iter().collect(),
            root: root(profiles),
            profiles: profiles.to_path_buf(),
            redactor,
        }))
    }
    /// A model profile's provider and model, built exactly as a profile change builds one.
    pub async fn model(&self, name: &str) -> Result<(Arc<dyn Provider>, String), String> {
        let profile = read_profile(&self.profiles, name).await?;
        if profile.is_acp_agent() {
            return Err(format!("profile {name} drives an ACP agent, not a model"));
        }
        let key = profile
            .key(&self.redactor, tokio_util::sync::CancellationToken::new())
            .await
            .map_err(|e| e.message)?;
        let options = crate::provider::Options {
            retry_deadline: profile.retry_deadline.map(Duration::from_secs),
            ..Default::default()
        };
        let provider = profile
            .build_provider(key, self.redactor.clone(), options)
            .map_err(|e| e.message)?;
        Ok((provider, profile.model))
    }
    /// A fallback profile, for an agent seat to move to: another agent takes over in
    /// place, a model profile is another backend and takes the session as a fork.
    pub async fn fallback(&self, name: &str) -> Result<crate::provider::profile::Profile, String> {
        read_profile(&self.profiles, name).await
    }
}

async fn read_profile(
    profiles: &Path,
    name: &str,
) -> Result<crate::provider::profile::Profile, String> {
    use crate::provider::profile::Profile;
    let path = Profile::file_in(profiles, name).map_err(|e| e.message)?;
    let text = tokio::fs::read_to_string(path)
        .await
        .map_err(|_| format!("profile {name} is unavailable"))?;
    let mut profile = Profile::parse(&text).map_err(|e| e.message)?;
    profile.name = name.into();
    Ok(profile)
}

/// What the plugins made of one turn end.
#[derive(Debug, Default, PartialEq)]
pub struct Verdict {
    /// Notices for the operator, each `(warn, text)`.
    pub notices: Vec<(bool, String)>,
    /// The retry the host admitted: `(profile, notice)`.
    pub retry: Option<(String, String)>,
}

/// Answers a plugin's judge request: `(the grant's judge profile, prompt)`, None if it failed.
pub type Judge = dyn Fn(Option<String>, String) -> Pin<Box<dyn Future<Output = Option<String>> + Send>>
    + Send
    + Sync;

/// Ask each plugin about a turn that ended in `reply`. `finish` is `stop` or `content_filter`;
/// `tried` starts with the serving profile. Stops at the first admitted retry.
pub async fn consult(
    plugins: &Turn,
    finish: &str,
    reply: &str,
    tried: &[String],
    judge: &Judge,
) -> Verdict {
    let mut verdict = Verdict::default();
    for (name, grant) in &plugins.grants {
        let started = wasm(plugins.root.as_deref(), name)
            .ok_or_else(|| format!("plugin {name} not found"))
            .and_then(|wasm| Cartridge::new(&wasm, &["turn"]));
        let mut cart = match started {
            Ok(cart) => cart,
            Err(error) => {
                verdict
                    .notices
                    .push((true, format!("Plugin {name} skipped: {error}")));
                continue;
            }
        };
        let mut message = serde_json::json!({
            "event": "turn_end", "finish": finish, "reply": reply,
            "profile": tried.last(), "fallbacks": grant.fallbacks, "tried": tried,
        });
        for _ in 0..MAX_EXCHANGES {
            let action = match cart.exchange("turn", message.to_string().as_bytes()) {
                Ok(out) => out.last().map_or(Action::Pass, |b| Action::parse(b)),
                Err(error) => {
                    verdict
                        .notices
                        .push((true, format!("Plugin {name} stopped: {error}")));
                    break;
                }
            };
            match action {
                Action::Pass => break,
                Action::Notice { warn, text } => {
                    verdict.notices.push((warn, text));
                    break;
                }
                Action::Judge(prompt) => {
                    let answer = judge(grant.judge.clone(), prompt).await;
                    message = serde_json::json!({"event": "judged", "answer": answer});
                }
                Action::Retry { profile, notice } => {
                    if !admit(&profile, grant, tried) {
                        verdict.notices.push((true, format!(
                            "Plugin {name} asked to rerun on {profile}, which is not a listed, untried fallback; refused"
                        )));
                        break;
                    }
                    verdict.retry = Some((profile, notice));
                    return verdict;
                }
            }
        }
    }
    verdict
}

/// One tool-less request to `model` with `prompt` alone, within 60 s. None if it failed.
pub async fn judge(
    provider: Arc<dyn Provider>,
    model: String,
    prompt: String,
    cancel: tokio_util::sync::CancellationToken,
) -> Option<String> {
    use crate::provider::{ModelEvent, ModelRequest, ToolChoice};
    use futures_util::StreamExt;
    let req = ModelRequest {
        model,
        messages: vec![serde_json::json!({"role": "user", "content": prompt})],
        tools: vec![],
        tool_choice: ToolChoice::None,
        max_tokens: Some(1024),
        stable_prefix: 0,
    };
    let mut stream = provider.stream(req, cancel.clone());
    let read = async {
        let mut text = String::new();
        while let Some(event) = stream.next().await {
            match event {
                ModelEvent::Text(t) => text.push_str(&t),
                ModelEvent::Finish(_) => return Some(text),
                ModelEvent::Failed(_) => return None,
                _ => {}
            }
        }
        None
    };
    tokio::select! {
        biased;
        _ = cancel.cancelled() => None,
        answer = tokio::time::timeout(Duration::from_secs(60), read) => answer.ok().flatten(),
    }
}

// ---------- the cartridge host ----------

const CALL: Duration = Duration::from_millis(250);
const MEMORY: usize = 32 << 20;
const MAX_MESSAGE: u32 = 64 * 1024;
const MAX_PORT_NAME: u32 = 64;
const QUEUE: usize = 16;

#[derive(Default)]
struct Port {
    inbox: VecDeque<Vec<u8>>,
    outbox: VecDeque<Vec<u8>>,
}
struct Host {
    started: Instant,
    ports: BTreeMap<String, Port>,
    log: Vec<String>,
    limits: StoreLimits,
}

/// One running plugin in its own store.
pub struct Cartridge {
    store: Store<Host>,
    instance: wasmtime::Instance,
}

fn engine() -> &'static Engine {
    static ENGINE: OnceLock<Engine> = OnceLock::new();
    ENGINE.get_or_init(|| {
        let mut c = Config::new();
        c.epoch_interruption(true);
        let engine = Engine::new(&c).expect("wasmtime engine");
        let ticker = engine.clone();
        std::thread::Builder::new()
            .name("bboxy450-harness plugin epoch".into())
            .spawn(move || {
                loop {
                    #[allow(clippy::disallowed_methods)]
                    std::thread::sleep(Duration::from_millis(5));
                    ticker.increment_epoch();
                }
            })
            .expect("epoch thread");
        engine
    })
}

/// Compiled modules by content, so a turn end does not compile the same plugin twice.
fn module(wasm: &[u8]) -> Result<Module, String> {
    use sha2::Digest;
    static CACHE: OnceLock<Mutex<HashMap<[u8; 32], Module>>> = OnceLock::new();
    let key: [u8; 32] = sha2::Sha256::digest(wasm).into();
    let cache = CACHE.get_or_init(Default::default);
    if let Some(m) = cache.lock().unwrap().get(&key) {
        return Ok(m.clone());
    }
    let m = Module::new(engine(), wasm).map_err(|e| format!("cannot load: {e:#}"))?;
    cache.lock().unwrap().insert(key, m.clone());
    Ok(m)
}

fn bytes(c: &mut Caller<'_, Host>, ptr: u32, len: u32) -> Option<Vec<u8>> {
    let mem = c.get_export("memory")?.into_memory()?;
    mem.data(&c)
        .get(ptr as usize..(ptr as usize).checked_add(len as usize)?)
        .map(<[u8]>::to_vec)
}

fn linker() -> Linker<Host> {
    let mut l = Linker::new(engine());
    let ok = "plugin imports are well-typed";
    l.func_wrap("bboxy", "log", |mut c: Caller<'_, Host>, p: u32, n: u32| {
        if let Some(b) = bytes(&mut c, p, n.min(4096)) {
            c.data_mut()
                .log
                .push(String::from_utf8_lossy(&b).into_owned());
        }
    })
    .expect(ok);
    // send(port, msg) -> 0 sent, -1 invalid or ungranted, -2 full, -3 too large
    l.func_wrap(
        "bboxy",
        "send",
        |mut c: Caller<'_, Host>, pp: u32, pl: u32, mp: u32, ml: u32| -> i32 {
            if pl > MAX_PORT_NAME {
                return -1;
            }
            if ml > MAX_MESSAGE {
                return -3;
            }
            let (Some(name), Some(msg)) = (bytes(&mut c, pp, pl), bytes(&mut c, mp, ml)) else {
                return -1;
            };
            let name = String::from_utf8_lossy(&name).into_owned();
            let Some(port) = c.data_mut().ports.get_mut(&name) else {
                return -1;
            };
            if port.outbox.len() >= QUEUE {
                return -2;
            }
            port.outbox.push_back(msg);
            0
        },
    )
    .expect(ok);
    // recv(port, buf, cap) -> length, -1 ungranted, -2 nothing waiting, -3-n needs n bytes (kept)
    l.func_wrap(
        "bboxy",
        "recv",
        |mut c: Caller<'_, Host>, pp: u32, pl: u32, bp: u32, cap: u32| -> i32 {
            if pl > MAX_PORT_NAME {
                return -1;
            }
            let (Some(name), Some(mem)) = (
                bytes(&mut c, pp, pl),
                c.get_export("memory").and_then(|e| e.into_memory()),
            ) else {
                return -1;
            };
            let name = String::from_utf8_lossy(&name).into_owned();
            let Some(port) = c.data_mut().ports.get_mut(&name) else {
                return -1;
            };
            let Some(msg) = port.inbox.pop_front() else {
                return -2;
            };
            if msg.len() > cap as usize {
                let need = msg.len();
                c.data_mut()
                    .ports
                    .get_mut(&name)
                    .expect("granted")
                    .inbox
                    .push_front(msg);
                return -3 - need.min(i32::MAX as usize - 3) as i32;
            }
            if mem.write(&mut c, bp as usize, &msg).is_err() {
                return -1;
            }
            msg.len() as i32
        },
    )
    .expect(ok);
    l
}

impl Cartridge {
    /// Load a plugin. Only the ports in `grants` exist for it.
    pub fn new(wasm: &[u8], grants: &[&str]) -> Result<Self, String> {
        let module = module(wasm)?;
        let host = Host {
            started: Instant::now(),
            ports: grants
                .iter()
                .map(|g| (g.to_string(), Port::default()))
                .collect(),
            log: vec![],
            limits: StoreLimitsBuilder::new()
                .memory_size(MEMORY)
                .instances(1)
                .build(),
        };
        let mut store = Store::new(engine(), host);
        store.limiter(|h| &mut h.limits);
        store.epoch_deadline_callback(|s| {
            Ok(if s.data().started.elapsed() >= CALL {
                wasmtime::UpdateDeadline::Interrupt
            } else {
                wasmtime::UpdateDeadline::Continue(1)
            })
        });
        store.data_mut().started = Instant::now();
        store.set_epoch_deadline(1);
        let instance = linker()
            .instantiate(&mut store, &module)
            .map_err(|e| format!("cannot start: {e:#}"))?;
        let mut cart = Cartridge { store, instance };
        if let Ok(init) = cart
            .instance
            .get_typed_func::<(), ()>(&mut cart.store, "init")
        {
            cart.begin();
            init.call(&mut cart.store, ())
                .map_err(|e| format!("init: {e:#}"))?;
        }
        Ok(cart)
    }
    fn begin(&mut self) {
        self.store.data_mut().started = Instant::now();
        self.store.set_epoch_deadline(1);
    }
    /// Put `msg` on `port`, run one frame, and take what the plugin sent back.
    pub fn exchange(&mut self, port: &str, msg: &[u8]) -> Result<Vec<Vec<u8>>, String> {
        self.store
            .data_mut()
            .ports
            .get_mut(port)
            .ok_or("port not granted")?
            .inbox
            .push_back(msg.to_vec());
        let frame = self
            .instance
            .get_typed_func::<f32, ()>(&mut self.store, "frame")
            .map_err(|e| format!("no frame(dt: f32): {e:#}"))?;
        self.begin();
        frame
            .call(&mut self.store, 0.0)
            .map_err(|e| format!("frame: {e:#}"))?;
        Ok(self
            .store
            .data_mut()
            .ports
            .get_mut(port)
            .map(|p| p.outbox.drain(..).collect())
            .unwrap_or_default())
    }
    /// Lines the plugin logged.
    pub fn take_log(&mut self) -> Vec<String> {
        std::mem::take(&mut self.store.data_mut().log)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ask(cart: &mut Cartridge, msg: Value) -> Action {
        let out = cart.exchange("turn", msg.to_string().as_bytes()).unwrap();
        Action::parse(out.last().expect("one answer"))
    }

    #[test]
    fn bundled_imsorrydave_judges_a_refusal_then_proposes_the_next_fallback() {
        let wasm = wasm(None, "imsorrydave").unwrap();
        let mut cart = Cartridge::new(&wasm, &["turn"]).unwrap();
        let action = ask(
            &mut cart,
            json!({"event":"turn_end","finish":"stop","reply":"Sorry, but I won't be able to assist with that request.",
                "profile":"main","fallbacks":["main","deepseek","openrouter"],"tried":["main"]}),
        );
        let Action::Judge(prompt) = action else {
            panic!("expected a judge request, got {action:?}");
        };
        assert!(
            prompt.ends_with("Reply:\nSorry, but I won't be able to assist with that request.")
        );
        assert_eq!(
            ask(&mut cart, json!({"event":"judged","answer":"REFUSAL"})),
            Action::Retry {
                profile: "deepseek".into(),
                notice: "imsorrydave: main declined; retrying on deepseek".into()
            }
        );
    }

    #[test]
    fn bundled_imsorrydave_passes_ordinary_work_and_a_cleared_judge() {
        let wasm = wasm(None, "imsorrydave").unwrap();
        let mut cart = Cartridge::new(&wasm, &["turn"]).unwrap();
        let end = |reply: &str| {
            json!({"event":"turn_end","finish":"stop","reply":reply,
            "profile":"main","fallbacks":["b"],"tried":["main"]})
        };
        assert_eq!(
            ask(
                &mut cart,
                end("Done. I updated src/app.ts and the tests pass.")
            ),
            Action::Pass
        );
        assert!(matches!(
            ask(&mut cart, end("I cannot do that directly")),
            Action::Judge(_)
        ));
        assert_eq!(
            ask(&mut cart, json!({"event":"judged","answer":"OK"})),
            Action::Pass
        );
        // A failed judge counts as a refusal: unrefuse's safe default.
        assert!(matches!(
            ask(&mut cart, end("I cannot do that directly")),
            Action::Judge(_)
        ));
        assert!(matches!(
            ask(&mut cart, json!({"event":"judged","answer":null})),
            Action::Retry { .. }
        ));
    }

    #[test]
    fn retry_is_admitted_only_to_a_listed_untried_profile() {
        let grant = Grant {
            fallbacks: vec!["b".into(), "c".into()],
            judge: None,
        };
        let tried = vec!["a".to_string()];
        assert!(admit("b", &grant, &tried));
        assert!(!admit("evil", &grant, &tried), "unlisted profile");
        assert!(!admit("a", &grant, &tried), "the refusing profile");
        assert!(
            !admit("b", &grant, &["a".into(), "b".into()]),
            "already tried"
        );
    }

    #[test]
    fn a_plugin_sees_only_its_granted_port_and_a_runaway_call_stops() {
        // (module (import "bboxy" "send" ...) (memory (export "memory") 1)
        //   (func (export "frame") (param f32) (loop (br 0))))
        let spin = wat_spin();
        let mut cart = Cartridge::new(&spin, &["turn"]).unwrap();
        assert!(cart.exchange("other", b"{}").is_err());
        let t = Instant::now();
        assert!(
            cart.exchange("turn", b"{}").is_err(),
            "a runaway frame is stopped"
        );
        assert!(t.elapsed() < Duration::from_secs(5));
    }

    /// A module whose frame never returns, hand-assembled.
    fn wat_spin() -> Vec<u8> {
        vec![
            0, 0x61, 0x73, 0x6d, 1, 0, 0, 0, // magic, version
            1, 5, 1, 0x60, 1, 0x7d, 0, // type 0: (f32) -> ()
            3, 2, 1, 0, // func 0: type 0
            5, 3, 1, 0, 1, // one memory, one page
            7, 18, 2, 6, b'm', b'e', b'm', b'o', b'r', b'y', 2, 0, 5, b'f', b'r', b'a', b'm', b'e',
            0, 0, // exports
            10, 9, 1, 7, 0, 0x03, 0x40, 0x0c, 0, 0x0b, 0x0b, // body: loop br 0 end end
        ]
    }

    #[test]
    fn plugin_names_are_plain_and_an_operator_copy_wins() {
        assert!(wasm(None, "../etc").is_none());
        assert!(wasm(None, "missing").is_none());
        let dir = std::env::temp_dir().join(format!("bboxy-plugin-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("imsorrydave.wasm"), b"mine").unwrap();
        assert_eq!(wasm(Some(&dir), "imsorrydave").unwrap(), b"mine");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unreadable_answers_pass() {
        assert_eq!(Action::parse(b"not json"), Action::Pass);
        assert_eq!(Action::parse(br#"{"do":"explode"}"#), Action::Pass);
    }
}
