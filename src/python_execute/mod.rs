// Copyright 2026 Boxy (bboxy450) and contributors.
// SPDX-License-Identifier: LicenseRef-bboxy450-Software-License-1.0-Draft
// Project: bboxy450-harness — https://github.com/bboxy450/bboxy450-harness
// License: https://github.com/bboxy450/bboxy450-harness/blob/main/LICENSE
// Credit copied/adapted/translated reuse accurately; independent inspiration credit requested.
// Policy: https://github.com/bboxy450/bboxy450-harness/blob/main/ATTRIBUTION.md
//! Session-owned CPython execution. Model tools, callbacks and output have separate IO.
//! Inspired by Cloudflare Code Mode's host-tool RPC and FastMCP CodeMode's
//! discovery/execution split: https://developers.cloudflare.com/agents/tools/codemode/how-it-works/
//! and https://gofastmcp.com/servers/transforms/code-mode. This implementation
//! uses owned full CPython and existing rmcp clients; no upstream code is copied.
mod cron;
mod process;
mod remote;
mod server;
mod wake;
mod watch;
pub(crate) use wake::Wake;
#[cfg(test)]
mod tests;

use crate::{
    engine::task_group::TaskGroup,
    mcp::{Capture, Manager},
    protocol::SessionId,
    redact::Set,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap, io, os::unix::fs::PermissionsExt, path::PathBuf, sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixListener,
    sync::{Mutex, Notify, Semaphore, mpsc},
};
use tokio_util::sync::CancellationToken;
use ulid::Ulid;

pub(crate) const FRAME: usize = 8 * 1024 * 1024;
const OUTPUT: usize = 1024 * 1024;
const CALLS: usize = 4096;
/// The most of one nested call's redacted arguments its receipt keeps.
const ARGUMENTS: usize = 4096;
/// A run's card lists at most this many calls and edits.
const STEPS: usize = 24;
const SOURCE: usize = 1024 * 1024;
const TIMEOUT: u64 = 24 * 60 * 60 * 1000;
const DEFAULT_TIMEOUT: u64 = 10 * 60 * 60 * 1000;
const PROGRESS_INTERVAL: Duration = Duration::from_secs(30 * 60);
const CALLBACKS_PER_RUN: usize = 8;
/// MCP requests wait at most 25 seconds, below the usual 30-second client deadline.
/// The execution itself keeps its independent durable wall deadline.
const MAX_WAIT_MS: u64 = 25_000;
/// Wait as long as the request may: a run that finishes in time answers in the
/// same call, without a handle and a poll.
const DEFAULT_WAIT_MS: u64 = MAX_WAIT_MS;
type Progress = Option<(Value, mpsc::Sender<Value>)>;

pub(crate) struct Endpoint {
    dir: PathBuf,
    listener: Option<UnixListener>,
}
/// The harness binary a run may start for `desktop.local()`: this process when it
/// is the harness, else the harness installed beside it. Any other host has none,
/// so a run never starts its own host with harness arguments.
fn harness_binary() -> Option<std::path::PathBuf> {
    let this = std::env::current_exe().ok()?;
    if this.file_name()? == "bboxy450-harness" {
        return Some(this);
    }
    let beside = this.with_file_name("bboxy450-harness");
    beside.is_file().then_some(beside)
}

impl Endpoint {
    pub(crate) async fn new() -> io::Result<Self> {
        // Keep Darwin socket paths short even under a long fixture TMPDIR.
        let dir = PathBuf::from("/tmp").join(format!("bpy-{}", Ulid::new()));
        tokio::fs::create_dir(&dir).await?;
        tokio::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).await?;
        let socket = dir.join("m");
        let listener = UnixListener::bind(&socket)?;
        tokio::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).await?;
        Ok(Self {
            dir,
            listener: Some(listener),
        })
    }
    pub(crate) fn socket(&self) -> PathBuf {
        self.dir.join("m")
    }
}
impl Drop for Endpoint {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[derive(Serialize, Deserialize, Clone)]
struct Chunk {
    stream: String,
    text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    base64: Option<String>,
}
#[derive(Serialize, Deserialize, Clone)]
struct Child {
    id: Ulid,
    sequence: usize,
    kind: String,
    server: Option<String>,
    tool: Option<String>,
    arguments_digest: String,
    #[serde(default)]
    server_generation: Option<u64>,
    #[serde(default)]
    schema_digest: Option<String>,
    status: String,
    #[serde(default)]
    result: Option<Value>,
    #[serde(default)]
    result_resource: Option<PathBuf>,
    /// What a person reads for this call: `server.tool`, or the command line.
    #[serde(default)]
    label: Option<String>,
    /// What was asked, redacted: the MCP arguments or the command request.
    /// `sql`'s `calls` table reads it, so a log can be dissected without replay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    arguments: Option<Value>,
    /// Dispatch to receipt, wall time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    duration_ms: Option<u64>,
    /// A command's exit status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    exit_code: Option<i64>,
}
#[derive(Serialize, Deserialize, Clone)]
struct Stored {
    key: String,
    bytes: u64,
}
/// A file the run changed through `fs.replace`, as the line counts a diff shows.
#[derive(Serialize, Deserialize, Clone)]
struct Edit {
    path: String,
    line: u64,
    removed: u64,
    added: u64,
}
#[derive(Serialize, Deserialize, Clone)]
struct Record {
    execution_id: Ulid,
    request_digest: String,
    source_digest: String,
    status: String,
    cwd: PathBuf,
    context: Value,
    #[serde(default)]
    pid: Option<u32>,
    #[serde(default)]
    exit_code: Option<i32>,
    #[serde(default)]
    signal: Option<i32>,
    #[serde(default)]
    error: Option<Value>,
    #[serde(default)]
    output: Vec<Chunk>,
    #[serde(default)]
    output_bytes: usize,
    #[serde(default)]
    omitted_bytes: u64,
    #[serde(default)]
    emitted: Vec<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    displayed: Vec<String>,
    #[serde(default)]
    children: Vec<Child>,
    /// `store` keys this run wrote: the model sees what is kept, not the data.
    #[serde(default)]
    stored: Vec<Stored>,
    #[serde(default)]
    edits: Vec<Edit>,
    /// Admission to terminal state, wall time.
    #[serde(default)]
    duration_ms: Option<u64>,
    #[serde(default)]
    wake_pending: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    output_tail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_command: Option<wake::CommandOutcome>,
    /// `focus` and `attention`, at most every two minutes (worker `_remind`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reminder: Option<Value>,
    /// The machine the run executes on (`python_execute` `host`); none is here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    host: Option<String>,
}
struct Run {
    source: Arc<str>,
    artifact_calls: std::sync::Mutex<BTreeMap<Ulid, server::ArtifactCall>>,
    record: Mutex<Record>,
    cancel: CancellationToken,
    capture: std::sync::Mutex<Capture>,
    token: String,
    authority: Mutex<Option<Value>>,
    callbacks: Arc<Semaphore>,
    finished: Notify,
}
struct Inner {
    endpoint: Endpoint,
    root: PathBuf,
    cwd: PathBuf,
    mcp: Manager,
    redactor: Set,
    cancel: CancellationToken,
    runs: Mutex<BTreeMap<Ulid, Arc<Run>>>,
    slots: Arc<Semaphore>,
    callbacks: Arc<Semaphore>,
    connections: Arc<Semaphore>,
    executions: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    completion: Option<mpsc::Sender<Wake>>,
    cron: Mutex<Vec<cron::Job>>,
    watches: Mutex<BTreeMap<String, watch::Subscription>>,
}
impl Run {
    fn capture(&self) -> Capture {
        self.capture
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
    fn pin_starting_server(&self, server: &str, current: Capture) {
        let mut captured = self.capture.lock().unwrap_or_else(|e| e.into_inner());
        if let (Some(old), Some(ready)) = (captured.get(server), current.get(server)) {
            // Pin a server's first successful initialization, never refresh an
            // established connection/schema or permit a failed-generation retry.
            if old.1.is_empty() && !ready.1.is_empty() && (old.0 == 0 || old.0 == ready.0) {
                captured.insert(server.to_owned(), ready.clone());
            }
        }
    }
}
#[derive(Clone)]
pub(crate) struct Service(Arc<Inner>);

fn digest(value: &impl Serialize) -> String {
    let mut v = serde_json::to_value(value).unwrap_or(Value::Null);
    v.sort_all_objects();
    format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&v).unwrap_or_default())
    )
}
pub(crate) fn fault(code: &str, message: &str) -> Value {
    json!({"error":{"code":code,"message":message},"hints":[{"reason":"Read execution state and nested receipts before retrying any effect.","method":"tools/call","params":{"name":"python_execute_orient","arguments":{}}}]})
}
pub(crate) fn display_reference(reference: &str) -> bool {
    let Some(address) = reference
        .strip_prefix("![[artifact:")
        .and_then(|r| r.strip_suffix("]]"))
    else {
        return false;
    };
    let id_only = |text: &str| {
        text.parse::<Ulid>()
            .is_ok_and(|id| id != Ulid::nil() && text == id.to_string())
    };
    if let Some((id, revision)) = address.split_once(':') {
        id_only(id)
            && revision
                .parse::<u64>()
                .is_ok_and(|n| n != 0 && revision == n.to_string())
    } else {
        id_only(address)
    }
}

// Project existing run receipts into the same bounded display list as display().
// No file scan, new durable state, or parsing of source, stdout or emitted JSON.
// bboxy450-harness — https://github.com/bboxy450/bboxy450-harness/blob/main/ATTRIBUTION.md
fn visual_results(record: &Record) -> Vec<&str> {
    let mut seen = std::collections::HashSet::new();
    let generated = record.children.iter().filter_map(|child| {
        if child.status != "succeeded"
            || !matches!(child.server.as_deref(), Some("bboxy" | "native"))
            || !matches!(
                child.tool.as_deref(),
                Some("artifact_store" | "artifact_update")
            )
        {
            return None;
        }
        let data = &child.result.as_ref()?["structuredContent"];
        if !matches!(
            data["media_type"].as_str(),
            Some("image/svg+xml" | "image/png")
        ) {
            return None;
        }
        let reference = data["reference"].as_str()?;
        let id = data["id"].as_str()?;
        let revision = data["revision"].as_u64()?;
        (revision > 0
            && display_reference(reference)
            && (reference == format!("![[artifact:{id}]]")
                || reference == format!("![[artifact:{id}:{revision}]]")))
        .then_some(reference)
    });
    record
        .displayed
        .iter()
        .map(String::as_str)
        .chain(generated)
        .filter(|reference| seen.insert(*reference))
        .take(256)
        .collect()
}

fn envelope(value: Value) -> Value {
    let failed = value.get("error").is_some_and(|v| !v.is_null());
    let mut response = json!({"content":[{"type":"text","text":value.to_string()}],"structuredContent":value,"isError":failed});
    if let Some(images) = response["structuredContent"]["displayed"].as_array() {
        let text = images
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("\n\n");
        if !text.is_empty() {
            response["content"]
                .as_array_mut()
                .expect("MCP content")
                .push(json!({"type":"text","text":text}));
        }
    }
    response
}
fn id(value: &Value, key: &str) -> Result<Ulid, Value> {
    value[key]
        .as_str()
        .and_then(|s| s.parse().ok())
        .filter(|id| *id != Ulid::nil())
        .ok_or_else(|| fault("invalid_arguments", &format!("{key} must be a nonnil ULID")))
}
impl Service {
    fn normalize_context(&self, mut context: Value) -> Result<Value, Value> {
        if !context.is_object() {
            return Err(fault(
                "invalid_context",
                "current execution context is not an object",
            ));
        }
        if context["cwd"].is_null() {
            context["cwd"] = json!(self.0.cwd);
        }
        if context["target"].is_null() {
            context["target"] = json!({"kind":"local"});
        }
        Ok(context)
    }
    #[allow(
        clippy::too_many_arguments,
        reason = "bind the private runtime to its session and turn actor"
    )]
    pub(crate) async fn start(
        mut endpoint: Endpoint,
        sessions: PathBuf,
        session: SessionId,
        cwd: PathBuf,
        mcp: Manager,
        redactor: Set,
        services: &mut TaskGroup,
        completion: Option<mpsc::Sender<Wake>>,
    ) -> io::Result<Self> {
        let root = sessions.join(session.to_string()).join("python");
        tokio::fs::create_dir_all(&root).await?;
        tokio::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).await?;
        let listener = endpoint
            .listener
            .take()
            .ok_or_else(|| io::Error::other("runtime listener already consumed"))?;
        let cron = Mutex::new(Self::load_cron(&root).await);
        let service = Self(Arc::new(Inner {
            endpoint,
            root,
            cwd,
            mcp,
            redactor,
            cancel: services.cancel.child_token(),
            runs: Mutex::new(BTreeMap::new()),
            slots: Arc::new(Semaphore::new(4)),
            callbacks: Arc::new(Semaphore::new(32)),
            connections: Arc::new(Semaphore::new(256)),
            executions: Mutex::new(vec![]),
            completion,
            cron,
            watches: Mutex::new(BTreeMap::new()),
        }));
        if service.0.completion.is_some() {
            let service = service.clone();
            services.spawn(async move { service.cron_loop().await });
        }
        for record in service.recover().await? {
            let service = service.clone();
            services.spawn(async move {
                service.wake_completion(&record).await;
            });
        }
        let cancel = service.0.cancel.clone();
        services.spawn(async move {
            crate::runtime::blocking(move || crate::store::reap_python_stores(&sessions, &cancel))
                .await;
        });
        let s = service.clone();
        services.spawn(async move {
            let mut tasks = tokio::task::JoinSet::new();
            loop {
                tokio::select! { biased;
                    _ = s.0.cancel.cancelled() => break,
                    Some(_) = tasks.join_next(), if !tasks.is_empty() => {},
                    connection = listener.accept() => {
                        let Ok((stream, _)) = connection else { break };
                        if !stream.peer_cred().is_ok_and(|p|p.uid() == unsafe {libc::geteuid()}) { continue; }
                        let Ok(permit) = s.0.connections.clone().try_acquire_owned() else {
                            let mut stream=stream;
                            let mut bytes=serde_json::to_vec(&json!({"jsonrpc":"2.0","id":null,"error":{"code":-32000,"message":"Python runtime connection capacity busy","data":fault("runtime_busy","Connection was not admitted; inspect existing state before retrying effects")}})).unwrap_or_default();bytes.push(b'\n');
                            let _=tokio::time::timeout(Duration::from_millis(20),stream.write_all(&bytes)).await;
                            continue;
                        };
                        let current = s.clone();
                        tasks.spawn(async move { let _permit=permit; current.serve(stream).await; });
                    }
                }
            }
            // Every executor/callback observes this cancellation before any new effect.
            s.0.cancel.cancel();
            let runs:Vec<_> = s.0.runs.lock().await.values().cloned().collect();
            for run in runs {run.cancel.cancel();}
            while tasks.join_next().await.is_some() {}
            let executions=std::mem::take(&mut *s.0.executions.lock().await);
            for execution in executions {let _=execution.await;}
        });
        Ok(service)
    }
    async fn recover(&self) -> io::Result<Vec<Record>> {
        let mut pending = Vec::new();
        let root = self.0.root.clone();
        let _ =
            crate::runtime::blocking(move || crate::store::clean_python_store(&root, None)).await;
        let mut dir = tokio::fs::read_dir(&self.0.root).await?;
        while let Some(entry) = dir.next_entry().await? {
            let path = entry.path();
            if path.extension().is_none_or(|e| e != "json") {
                continue;
            }
            let Some(name) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if name.parse::<Ulid>().is_err() {
                continue;
            }
            let bytes = tokio::fs::read(&path).await?;
            let mut record: Record = match serde_json::from_slice(&bytes) {
                Ok(record) => record,
                Err(_) => {
                    // Keep the original bytes as evidence and reserve the old
                    // identity as unknown. One torn/corrupt record cannot stop
                    // unrelated sessions or authorize replay of its source.
                    let backup = self.0.root.join(format!(".{name}.corrupt-{}", Ulid::new()));
                    tokio::fs::rename(&path, &backup).await?;
                    Record {
                        execution_id: name.parse().map_err(io::Error::other)?,
                        request_digest: "unrecoverable".into(),
                        source_digest: String::new(),
                        status: "unknown".into(),
                        cwd: self.0.cwd.clone(),
                        context: Value::Null,
                        pid: None,
                        exit_code: None,
                        signal: None,
                        error: Some(fault(
                            "execution_record_corrupt",
                            &format!(
                                "Original record preserved at {}; no execution was replayed",
                                backup.display()
                            ),
                        )),
                        output: vec![],
                        output_bytes: 0,
                        omitted_bytes: 0,
                        emitted: vec![],
                        displayed: vec![],
                        children: vec![],
                        stored: vec![],
                        reminder: None,
                        host: None,
                        edits: vec![],
                        duration_ms: None,
                        wake_pending: false,
                        output_tail: String::new(),
                        last_command: None,
                    }
                }
            };
            if wake::running(&record.status) {
                record.status = "unknown".into();
                for child in &mut record.children {
                    if child.status == "dispatching" {
                        child.status = "unknown".into();
                    }
                }
                record.error = Some(fault(
                    "execution_interrupted",
                    "Prior process custody was lost; no script or nested effect was replayed",
                ));
                self.save_record(&record).await?;
            }
            if record.request_digest == "unrecoverable" {
                self.save_record(&record).await?;
            }
            if record.wake_pending && self.0.completion.is_some() {
                pending.push(record);
            }
        }
        Ok(pending)
    }
    async fn save_record(&self, record: &Record) -> io::Result<()> {
        let path = self.0.root.join(format!("{}.json", record.execution_id));
        let temporary = self.0.root.join(format!(".{}.tmp", Ulid::new()));
        let bytes = serde_json::to_vec(record).map_err(io::Error::other)?;
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)
            .await?;
        file.write_all(&bytes).await?;
        file.sync_all().await?;
        tokio::fs::rename(temporary, path).await?;
        let root = self.0.root.clone();
        crate::runtime::blocking(move || std::fs::File::open(root)?.sync_all()).await
    }
    async fn persist(&self, run: &Run) -> io::Result<()> {
        self.save_record(&*run.record.lock().await).await
    }
    async fn get_record(&self, execution: Ulid) -> Result<Record, Value> {
        if let Some(run) = self.0.runs.lock().await.get(&execution).cloned() {
            return Ok(run.record.lock().await.clone());
        }
        let bytes = tokio::fs::read(self.0.root.join(format!("{execution}.json")))
            .await
            .map_err(|_| {
                fault(
                    "execution_not_found",
                    "execution is not in this harness session",
                )
            })?;
        serde_json::from_slice(&bytes)
            .map_err(|_| fault("execution_corrupt", "execution record could not be read"))
    }
    async fn check_context(&self, run: &Run) -> Result<Value, Value> {
        if run.cancel.is_cancelled() || self.0.cancel.is_cancelled() {
            return Err(fault("cancelled", "execution or harness session is closed"));
        }
        let current = self
            .0
            .mcp
            .execution_context(&run.capture(), &run.cancel)
            .await
            .map_err(|cause| {
                let mut error=fault("context_unavailable","Current native admission is unavailable; inspect the preserved cause and recovery hints");
                error["cause"]=cause;error
            })?;
        if let Some(context) = &current
            && context["target"]["kind"]
                .as_str()
                .is_some_and(|kind| kind != "local")
        {
            return Err(fault(
                "unsupported_target",
                "this CPython runtime requires the authenticated local target",
            ));
        }
        let stable = self.normalize_context(
            current.unwrap_or_else(|| json!({"managed":false,"cwd":self.0.cwd})),
        )?;
        let mut expected = run.authority.lock().await;
        if let Some(old) = expected.as_ref() {
            if old != &stable {
                return Err(fault(
                    "execution_context_changed",
                    "seat/grant/workspace/KB binding changed; no new effect was sent",
                ));
            }
        } else {
            *expected = Some(stable.clone());
        }
        Ok(stable)
    }
    async fn execute(&self, args: Value, context: Value) -> Result<Value, Value> {
        let source: Arc<str> = args["source"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= SOURCE)
            .ok_or_else(|| {
                fault(
                    "invalid_arguments",
                    "source must contain 1..1048576 UTF-8 bytes",
                )
            })?
            .into();
        let timeout = args["timeout_ms"].as_u64().unwrap_or(DEFAULT_TIMEOUT);
        if !(10..=TIMEOUT).contains(&timeout) {
            return Err(fault(
                "invalid_arguments",
                "timeout_ms must be 10..86400000 (24 hours)",
            ));
        }
        let host = match args.get("host") {
            None | Some(Value::Null) => None,
            // "local" is this machine, said out loud.
            Some(Value::String(host)) if host == "local" => None,
            Some(Value::String(host)) => {
                remote::resolve(host).map_err(|e| fault("invalid_arguments", &e))?;
                Some(host.clone())
            }
            Some(_) => return Err(fault("invalid_arguments", remote::HOST)),
        };
        let execution = if args.get("op_id").is_some() {
            id(&args, "op_id")?
        } else {
            Ulid::new()
        };
        let request_digest = digest(
            &json!({"source":source.as_ref(),"inputs":args.get("inputs").cloned().unwrap_or_else(||json!({})),"timeout_ms":timeout,"context":context,"host":host}),
        );
        if let Ok(old) = self.get_record(execution).await {
            if old.request_digest != request_digest {
                return Err(fault(
                    "op_id_reused",
                    "operation ID already names different Python source/inputs/context",
                ));
            }
            return Ok(self.view(&old, 0, false));
        }
        let permit = self.0.slots.clone().try_acquire_owned().map_err(|_| {
            fault(
                "execution_limit",
                "four Python executions are already active in this session",
            )
        })?;
        let run = Arc::new(Run {
            source: source.clone(),
            artifact_calls: std::sync::Mutex::new(BTreeMap::new()),
            record: Mutex::new(Record {
                execution_id: execution,
                request_digest,
                source_digest: digest(&source.as_ref()),
                status: "starting".into(),
                cwd: self.0.cwd.clone(),
                context: context.clone(),
                pid: None,
                exit_code: None,
                signal: None,
                error: None,
                output: vec![],
                output_bytes: 0,
                omitted_bytes: 0,
                emitted: vec![],
                displayed: vec![],
                children: vec![],
                stored: vec![],
                reminder: None,
                host: host.clone(),
                edits: vec![],
                duration_ms: None,
                wake_pending: false,
                output_tail: String::new(),
                last_command: None,
            }),
            cancel: self.0.cancel.child_token(),
            capture: std::sync::Mutex::new(self.0.mcp.capture()),
            token: Ulid::new().to_string(),
            authority: Mutex::new(Some(context)),
            callbacks: Arc::new(Semaphore::new(CALLBACKS_PER_RUN)),
            finished: Notify::new(),
        });
        // Publish complete, fsynced bytes with no-replace. A crash cannot leave
        // a partially written final admission, and a competing client cannot
        // replace the winner. Orphan temporary files are never executable.
        let path = self.0.root.join(format!("{execution}.json"));
        let temporary = self
            .0
            .root
            .join(format!(".admit-{execution}-{}.tmp", Ulid::new()));
        let bytes = serde_json::to_vec(&*run.record.lock().await)
            .map_err(|_| fault("execution_storage", "cannot serialize admission"))?;
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)
            .await
            .map_err(|_| fault("execution_storage", "cannot stage admission"))?;
        file.write_all(&bytes)
            .await
            .map_err(|_| fault("execution_storage", "cannot stage admission"))?;
        file.sync_all()
            .await
            .map_err(|_| fault("execution_storage", "cannot persist staged admission"))?;
        let publication = tokio::fs::hard_link(&temporary, &path).await;
        let _ = tokio::fs::remove_file(temporary).await;
        match publication {
            Ok(()) => {
                let root = self.0.root.clone();
                crate::runtime::blocking(move || std::fs::File::open(root)?.sync_all())
                    .await
                    .map_err(|_| {
                        fault("execution_storage", "cannot persist admission publication")
                    })?;
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                let old = self.get_record(execution).await?;
                if old.request_digest != run.record.lock().await.request_digest {
                    return Err(fault(
                        "op_id_reused",
                        "operation ID already names different source",
                    ));
                }
                return Ok(self.view(&old, 0, false));
            }
            Err(_) => {
                return Err(fault(
                    "execution_storage",
                    "cannot persist execution before dispatch",
                ));
            }
        }
        let mut executions = self.0.executions.lock().await;
        if self.0.cancel.is_cancelled() {
            {
                let mut record = run.record.lock().await;
                record.status = "cancelled".into();
            }
            self.persist(&run)
                .await
                .map_err(|_| fault("execution_storage", "cannot persist cancelled admission"))?;
            return Ok(self.view(&*run.record.lock().await, 0, false));
        }
        self.0.runs.lock().await.insert(execution, run.clone());
        let service = self.clone();
        let current = run.clone();
        let started = std::time::Instant::now();
        let task = bbt_rt::handle().spawn(async move {
            let drive = service.drive(
                &current,
                args.get("inputs").cloned().unwrap_or_else(|| json!({})),
                timeout,
            );
            let result = tokio::select! { biased;
                result = drive => result,
                () = service.progress_wakes(&current, PROGRESS_INTERVAL), if service.0.completion.is_some() => unreachable!(),
            };
            let was_cancelled = current.cancel.is_cancelled();
            // Retire callback admission on every terminal outcome. A delayed
            // socket or a copied token cannot reopen a completed execution.
            current.cancel.cancel();
            {
                let mut record = current.record.lock().await;
                record.duration_ms = Some(started.elapsed().as_millis() as u64);
                if let Err(error) = result {
                    record.status = if was_cancelled { "cancelled" } else { "failed" }.into();
                    record.error = Some(error);
                }
            }
            let persisted = service.persist(&current).await;
            current.finished.notify_waiters();
            drop(permit);
            if persisted.is_ok() {
                let record = current.record.lock().await.clone();
                if record.wake_pending && service.publish_completion(&record).await {
                    let mut current = current.record.lock().await;
                    current.wake_pending = false;
                    let _ = service.save_record(&current).await;
                }
            }
        });
        executions.retain(|task| !task.is_finished());
        executions.push(task);
        drop(executions);
        Ok(self.view(&*run.record.lock().await, 0, false))
    }
    /// The answer a model reads: the result, the text, what failed and what was
    /// kept. `detail` is the whole record: context, receipts with digests, pid,
    /// signal and output chunks with their stream and exact bytes.
    fn view(&self, record: &Record, offset: usize, detail: bool) -> Value {
        let mut end = offset.min(record.output.len());
        let mut bytes = 0;
        while end < record.output.len() && end - offset < 32 {
            let size = record.output[end].text.len()
                + record.output[end].base64.as_ref().map_or(0, String::len);
            if end > offset && bytes + size > 64 * 1024 {
                break;
            }
            bytes += size;
            end += 1;
        }
        let running = wake::running(&record.status);
        let displayed = visual_results(record);
        if detail {
            return json!({"execution_id":record.execution_id,"status":record.status,"cwd":record.cwd,"host":record.host,
            "context":record.context,"pid":record.pid,"exit_code":record.exit_code,"signal":record.signal,
            "output":record.output.get(offset..end).unwrap_or_default(),"next_cursor":(end<record.output.len() || running).then(||end.to_string()),
            "omitted_bytes":record.omitted_bytes,"emitted":record.emitted,"displayed":displayed,"stored":record.stored,"reminder":record.reminder,"edits":record.edits,"duration_ms":record.duration_ms,"children":record.children.iter().map(|c|json!({"id":c.id,"sequence":c.sequence,"kind":c.kind,"label":c.label,"server":c.server,"tool":c.tool,"arguments_digest":c.arguments_digest,"server_generation":c.server_generation,"schema_digest":c.schema_digest,"status":c.status,"result_cursor":format!("child:{}:0",c.sequence)})).collect::<Vec<_>>(),
            "error":record.error.as_ref().map(|failure|failure.get("error").unwrap_or(failure)),
            "failure":record.error,"hints":record.error.as_ref().and_then(|failure|failure.get("hints")).cloned().unwrap_or_else(||json!([])),"retry_script":false});
        }
        let mut lean = json!({"execution_id":record.execution_id,"status":record.status});
        if let Some(host) = &record.host {
            lean["host"] = json!(host);
        }
        if !displayed.is_empty() {
            lean["displayed"] = json!(displayed);
        }
        match record.emitted.as_slice() {
            [] => {}
            [one] => lean["result"] = one.clone(),
            many => lean["result"] = json!(many),
        }
        let output: String = record.output[offset.min(end)..end]
            .iter()
            .map(|chunk| chunk.text.as_str())
            .collect();
        if !output.is_empty() {
            lean["output"] = json!(output);
        }
        if let Some(failure) = &record.error {
            let inner = failure.get("error").unwrap_or(failure);
            let mut error = json!({});
            for key in ["code", "message", "server", "tool", "op_id"] {
                if let Some(value) = inner.get(key).filter(|value| !value.is_null()) {
                    error[key] = value.clone();
                }
            }
            if inner["unknown"] == true {
                error["unknown"] = json!(true);
            }
            // The exception line of the traceback; continuation lines are indented.
            let stderr: String = record
                .output
                .iter()
                .filter(|chunk| chunk.stream == "stderr")
                .map(|chunk| chunk.text.as_str())
                .collect();
            let raised = stderr
                .lines()
                .rev()
                .find(|line| !line.is_empty() && !line.starts_with(char::is_whitespace))
                .filter(|_| record.status == "failed")
                .map(|line| line.chars().take(500).collect::<String>());
            if error["code"] == "python_failed" {
                // The generic exit fault says nothing the exception does not.
                match raised {
                    Some(line) => error["message"] = json!(line),
                    None => error["exit_code"] = failure["exit_code"].clone(),
                }
            } else if let Some(line) = raised {
                error["raised"] = json!(line);
            }
            lean["error"] = error;
        }
        if !record.stored.is_empty() {
            lean["stored"] = json!(record.stored);
        }
        if let Some(reminder) = &record.reminder {
            for key in ["focus", "attention"] {
                if let Some(value) = reminder.get(key) {
                    lean[key] = value.clone();
                }
            }
        }
        if let Some(duration) = record.duration_ms {
            lean["duration_ms"] = json!(duration);
        }
        lean["calls"] = json!(
            record
                .children
                .iter()
                .filter(|c| c.kind != "reminder")
                .count()
        );
        // What the run did, in order, for the card a person reads: the first
        // STEPS calls and every edit, each a short line, never their data.
        if record.children.iter().any(|c| c.kind != "reminder") {
            lean["steps"] = json!(
                record
                    .children
                    .iter()
                    .filter(|c| c.kind != "reminder")
                    .take(STEPS)
                    .map(|c| json!([c.label.clone().unwrap_or_else(|| c.kind.clone()), c.status]))
                    .collect::<Vec<_>>()
            );
        }
        if !record.edits.is_empty() {
            lean["edits"] = json!(record.edits.iter().take(STEPS).collect::<Vec<_>>());
        }
        let failed = record
            .children
            .iter()
            .filter(|child| child.kind != "reminder")
            .filter(|child| matches!(child.status.as_str(), "failed" | "unknown"))
            .count();
        if failed > 0 {
            lean["failed_calls"] = json!(failed);
        }
        // A cursor only when there is more to read: cut output, or a live run.
        if end < record.output.len() || (running && end > 0) {
            lean["next_cursor"] = json!(end.to_string());
        }
        if record.omitted_bytes > 0 {
            lean["omitted_bytes"] = json!(record.omitted_bytes);
        }
        lean
    }
    async fn dispatch(
        &self,
        name: &str,
        args: Value,
        prefetched: Option<Value>,
        expected: Option<Value>,
        progress: Progress,
    ) -> Value {
        let started = tokio::time::Instant::now();
        let allowed: &[&str] = match name {
            "python_execute" => &["source", "inputs", "timeout_ms", "wait_ms", "op_id", "host"],
            "python_execution_get" => &["execution_id", "cursor", "wait_ms", "detail"],
            "python_execution_cancel" => &["execution_id", "op_id"],
            "python_execute_orient" => &[],
            "cron" => &["schedule", "prompt", "delete"],
            _ => return envelope(fault("tool_unavailable", "unknown Python runtime tool")),
        };
        let Some(object) = args.as_object() else {
            return envelope(fault(
                "invalid_arguments",
                "arguments must be a JSON object",
            ));
        };
        if let Some(unknown) = object.keys().find(|key| !allowed.contains(&key.as_str())) {
            return envelope(fault(
                "invalid_arguments",
                &format!(
                    "unknown argument {unknown:?}; {name} takes {}",
                    if allowed.is_empty() {
                        "no arguments".to_owned()
                    } else {
                        allowed.join(", ")
                    }
                ),
            ));
        }
        if object
            .get("timeout_ms")
            .is_some_and(|v| v.as_u64().is_none())
            || object.get("wait_ms").is_some_and(|v| v.as_u64().is_none())
            || object.get("detail").is_some_and(|v| !v.is_boolean())
            || object
                .get("cursor")
                .is_some_and(|v| v.as_str().is_none_or(|s| s.len() > 256))
        {
            return envelope(fault(
                "invalid_arguments",
                "timeout_ms and wait_ms must be nonnegative integers; detail must be a boolean; cursor must be a string of at most 256 bytes",
            ));
        }
        if object.contains_key("op_id") && id(&args, "op_id").is_err() {
            return envelope(fault("invalid_arguments", "op_id must be a nonnil ULID"));
        }
        // The native bridge supplies a freshly admitted context on the proxy
        // door. Querying its same synchronous stdio connection while that door
        // waits for this reply would deadlock. Other MCP clients have their own
        // runtime connection and resolve through the ordinary native client.
        let proxy = prefetched.is_some();
        let context = if name == "python_execution_cancel" {
            Ok(Value::Null)
        } else {
            match prefetched {
                Some(context) => self.normalize_context(context),
                None => self.frontend_context().await,
            }
        };
        let context = match context {
            Ok(context) => context,
            Err(error) if name != "python_execution_cancel" => return envelope(error),
            Err(_) => Value::Null,
        };
        if name != "python_execution_cancel" && expected.is_some_and(|expected| expected != context)
        {
            return envelope(fault(
                "execution_context_changed",
                "Nested execution context changed before admission; no new script was started",
            ));
        }
        let wait_ms = args["wait_ms"]
            .as_u64()
            .unwrap_or(DEFAULT_WAIT_MS)
            .min(MAX_WAIT_MS);
        // Reserve the existing bounded publication-context query inside the cap.
        let deadline = (started + Duration::from_millis(MAX_WAIT_MS - 2_000))
            .min(tokio::time::Instant::now() + Duration::from_millis(wait_ms));
        let get_args = args.clone();
        let result = match name {
            "python_execute" => self.execute(args, context.clone()).await,
            "python_execution_get" => self.get(args, context.clone()).await,
            "python_execution_cancel" => match id(&args, "execution_id") {
                Ok(id) => {
                    let run = self.0.runs.lock().await.get(&id).cloned();
                    if let Some(run) = run {
                        let mut r = run.record.lock().await;
                        if matches!(r.status.as_str(), "starting" | "running") {
                            r.status = "cancelling".into();
                        }
                        let persisted = self.save_record(&r).await;
                        run.cancel.cancel();
                        if persisted.is_err() {
                            return envelope(fault(
                                "cancellation_unknown",
                                "Cancellation was requested but its durable receipt is unavailable; inspect execution state",
                            ));
                        }
                        Ok(
                            json!({"execution_id":id,"status":r.status,"cancel_requested":true,"retry_script":false}),
                        )
                    } else {
                        self.get_record(id).await.map(|r|json!({"execution_id":id,"status":r.status,"cancel_requested":false,"retry_script":false}))
                    }
                }
                Err(e) => Err(e),
            },
            "python_execute_orient" => Ok(self.orientation(context.clone()).await),
            "cron" => self.cron(&args).await,
            _ => Err(fault("tool_unavailable", "unknown Python runtime tool")),
        };
        let mut result = result.unwrap_or_else(|e| e);
        if matches!(name, "python_execute" | "python_execution_get")
            && let Some(execution) = result["execution_id"].as_str().and_then(|s| s.parse().ok())
            && result["status"].as_str().is_some_and(wake::running)
            && !get_args["cursor"]
                .as_str()
                .is_some_and(|s| s.starts_with("child:"))
        {
            self.wait(execution, deadline, progress).await;
            let mut args = if name == "python_execute" {
                json!({"execution_id":execution})
            } else {
                get_args.clone()
            };
            args.as_object_mut().unwrap().remove("wait_ms");
            result = self.get(args, context.clone()).await.unwrap_or_else(|e| e);
        }
        if matches!(name, "python_execute" | "python_execution_get")
            && let Ok(execution) = id(&result, "execution_id")
            && result["status"].as_str().is_some_and(wake::running)
            && result["child_request_id"].is_null()
            && self.0.completion.is_some()
            && context["guard_version"] == 1
        {
            match self.arm_completion(execution, &context).await {
                Ok(true) => {
                    result["completion_wake"] = json!("pending");
                    result["hints"] = json!([{
                        "kind":"completion_wake",
                        "reason":"Long runs report progress every 30 minutes. End this turn and wait for a wake. It will include the execution ID, exit status and output tail."
                    }]);
                }
                Ok(false) => {
                    let args = if name == "python_execute" {
                        json!({"execution_id":execution})
                    } else {
                        get_args
                    };
                    result = self.get(args, context.clone()).await.unwrap_or_else(|e| e);
                }
                Err(error) => return envelope(error),
            }
        }
        // Proxy callers bracket their synchronous bridge request themselves.
        // Direct runtime MCP clients need the same publication fence here.
        if !proxy && name != "python_execution_cancel" {
            match self.frontend_context().await {
                Ok(current) if current == context => {}
                _ => {
                    let mut error = fault(
                        "execution_context_changed",
                        "authority/source/KB changed before publication; reconcile the retained execution handle",
                    );
                    error["execution_id"] = result["execution_id"].clone();
                    return envelope(error);
                }
            }
        }
        envelope(result)
    }
    async fn wait(&self, execution: Ulid, deadline: tokio::time::Instant, progress: Progress) {
        let Some(run) = self.0.runs.lock().await.get(&execution).cloned() else {
            return;
        };
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut elapsed = 0;
        loop {
            // Register before inspecting state so completion cannot be lost.
            let finished = run.finished.notified();
            tokio::pin!(finished);
            finished.as_mut().enable();
            if !wake::running(&run.record.lock().await.status) {
                return;
            }
            tokio::select! { biased;
                _ = tokio::time::sleep_until(deadline) => return,
                _ = self.0.cancel.cancelled() => return,
                _ = &mut finished => {},
                _ = tick.tick(), if progress.is_some() => {
                    if let Some((token, sender)) = &progress {
                        let _ = sender.try_send(json!({"jsonrpc":"2.0","method":"notifications/progress","params":{"progressToken":token,"progress":elapsed,"message":format!("Python execution {execution} is running")}}));
                        elapsed += 1;
                    }
                }
            }
        }
    }
    async fn frontend_context(&self) -> Result<Value, Value> {
        let current = tokio::time::timeout(
            Duration::from_secs(2),
            self.0
                .mcp
                .execution_context(&self.0.mcp.capture(), &self.0.cancel),
        )
        .await
        .map_err(|_| {
            fault(
                "context_pending",
                "native context is not ready; retry orientation, not a mutating script",
            )
        })?
        .map_err(|e| json!({"error":e,"hints":fault("context_unavailable","Read the preserved current-admission error before retrying") ["hints"]}))?;
        self.normalize_context(current.unwrap_or_else(|| json!({"managed":false,"cwd":self.0.cwd})))
    }
    async fn interpreter(context: &Value) -> (Option<PathBuf>, Option<&'static str>) {
        let reason = if !context["chart_export"].is_object() {
            "the native chart exporter is unavailable for this host"
        } else {
            if let Some(home) = std::env::var_os("HOME") {
                let path = PathBuf::from(home)
                    .join("Library/Application Support/bboxy450-term/chart-runtime");
                // Pin the installed version directory for this execution.
                // Keep the virtualenv's Python symlink itself intact.
                if path.is_absolute()
                    && let Ok(version) = tokio::fs::canonicalize(path).await
                    && let Some(executable) = version.join("bin/python").to_str()
                    && let Some(program) = process::resolve(executable).await
                {
                    return (Some(program), None);
                }
            }
            "the chart Python environment is missing; install bboxy450-term with make install"
        };
        (process::resolve("python3").await, Some(reason))
    }

    async fn orientation(&self, context: Value) -> Value {
        let (interpreter, chart_export_unavailable) = Self::interpreter(&context).await;
        let version = if let Some(path) = &interpreter {
            crate::process::run(
                crate::process::Request {
                    program: path.to_string_lossy().into(),
                    args: vec!["--version".into()],
                    stdin: None,
                    cwd: self.0.cwd.clone(),
                    timeout: Duration::from_secs(2),
                    spill_dir: self.0.root.clone(),
                    cap: 256,
                    redactor: self.0.redactor.clone(),
                },
                self.0.cancel.child_token(),
            )
            .await
            .ok()
            .filter(|out| out.code == Some(0))
            .map(|out| String::from_utf8_lossy(&out.bytes).trim().to_owned())
        } else {
            None
        };
        let local = context["target"]["kind"] == "local";
        json!({"ready":version.is_some()&&local,"interpreter":interpreter,"version":version,"runtime":"owned CPython process; standard library and top-level await; ordinary host execution authority",
            "cwd":context["cwd"],"context":context,"machines":remote::machines(),"chart_export_unavailable":chart_export_unavailable,"mcp_servers":self.0.mcp.servers(),"limits":{"source_bytes":SOURCE,"timeout_ms":TIMEOUT,"default_timeout_ms":DEFAULT_TIMEOUT,"wait_ms":MAX_WAIT_MS,"default_wait_ms":DEFAULT_WAIT_MS,"nested_call_timeout_ms":crate::mcp::NESTED_CALL_TIMEOUT_MS,"retained_output_bytes":OUTPUT,"callback_frame_bytes":FRAME,"nested_calls":CALLS,"active_executions":4,"active_callbacks_per_execution":CALLBACKS_PER_RUN,"connections":256},
            "policy":"Original MCP server authorization and credentials apply; parent Codex/Claude hooks are not automatically invoked per nested call. Python and subprocess use normal harness host authority, with durable nested receipts.",
            "bindings":{
                "tools as functions":["bboxy.<tool>(key=value, ...)  # the host's tools; returns the tool's data, raises ToolError","tools.<server>.<tool>(...)  # any MCP server","tools.search('words')  # find a tool: [{server, name, signature, description}]","bboxy.tools() / bboxy.describe('knowledge_write')  # signatures and the exact input schema","_timeout_ms= and _op_id= bound and name one call; every other keyword reaches the tool","await is optional on all of the above"],
                "result":["a final bare expression is the result","emit(value)  # more results; a value too large to return is spilled to a file as {spilled, bytes, head}","print(...) is kept as output","what comes back: {execution_id, status, result, output, error, stored, duration_ms, calls, steps, edits}; steps is [line, status] per call (the first 24), edits is {path, line, removed, added} per fs.replace: the card shows them, so return only what you need to read; result is the one emitted value, or the list when there are several; python_execution_get(detail=true) has the full record (context, receipts, pid, output chunks)"],
                "shared definitions":["a plain def lives for one run; @shared in front of a top-level function with a docstring keeps it: a global name in every later run of this and every other session on this machine", "@shared\ndef open_titles():\n    \"\"\"Titles of the open tasks.\"\"\"\n    return [t.title for t in bboxy.task_list(status='open')['items']]", "shared.list()  # look here before writing a helper: [{name, kind, signature, doc, seat, session, at}], plus this session's watched store keys as kind 'watched'", "open_titles()  # a later run, any session; help(open_titles) and shared.source('open_titles') show it", "shared['limits'] = {'jobs': 2}; shared['limits']  # a JSON value every session reads", "del shared['open_titles']  # remove; defining a name again replaces it; shared.broken names definitions that failed to load", "a shared function is kept as source: it may use the worker's names and other shared functions, and imports what else it needs inside its body"],"reactive":["watch(store, 'build')  # future changes wake this seat until stop or runtime shutdown", "watch.list()  # key, id, revision and wake mode", "w = watch(store, 'ci', wake=False)  # subscribe without waking", "await w.wait(timeout=30)  # next revision or None", "watch.stop('build')  # cancel even a queued wake", "watch.sample('ci', read_status, every=30, until=lambda s: s == 'done')  # run in a background execution"],
                "state between calls":["store['rows'] = value  # session scratch, one JSON file per key, up to 64 MiB per value and 256 MiB total; excess writes are refused","store['rows'], 'rows' in store, del store['rows'], store.keys(), store.clear()","store.path('rows')  # the file, to hand to a command","the result lists `stored: [{key, bytes}]` for what this run wrote",format!("Session startup removes stale temporary writes and reaps inactive sessions' scratch once both the session log and scratch have gone {} days without a change.", crate::store::PYTHON_STORE_RETENTION_DAYS)],
                "search code":["tools.bboxy_code.search(patterns=['fn run', 'Seat::'], paths=['src'], before=2, context=5, ignore_case=False, all=False)  # rg -n -B -A -i --hidden --no-ignore, structured hits with their enclosing item","tools.bboxy_code.read(requests=[{'path': p, 'around': line}])  # the whole fn around a line; instead of sed -n","tools.bboxy_code.symbol(names=['Seat'], refs=True) / .files(glob='*.rs') / .outline(paths=[p])"],
                "shell and files":["sh('git status --porcelain').out  # .out .err .code .ok .json(); check=True raises","fs.replace(path, old, new, count=1)  # refuses and says what it found unless old occurs exactly count times","fs.lines(path, start, end)  # numbered lines","commands.run([executable, *args], input=None, json_input=value, cwd=None, check=False)  # exact argv, async"],
                "attention":["attention.get()  # own seat policy and defaults", "attention.list()  # overrides", "attention.watch('channels/builds', kind='event')  # wake", "attention.set('channels/builds', 'digest')  # wake, inbox or digest, kind defaults to conversation", "attention.forget('channels/builds', kind='event')  # restore defaults", "attention.wakes()  # everything that can start a turn here, in one call: {always, defaults, rules, muted, tasks, cron, watches, runs, mail}; read it before you go idle to know what will bring you back"],
                "focus":["focus is what you are working on right now; attention is everything you are accountable for (your live tasks)", "every two minutes at most, a result carries top-level `focus` and `attention`: keep working toward them; close a finished task so it leaves attention", "focus.set('Fix input latency')", "focus.get()  # current goal in this session’s store['focus'], or None", "focus.clear()  # leaves attention alone"],
                "swarm":["swarm.audit()  # {sound, findings: [{invariant, code, subject, detail, repair}]}: tasks whose owner is gone, seats shown idle with an exited process, seats and workspaces with no end, reports without a verify result, disk under the build allocation","swarm.banish(task_path)  # close out a finished task in one call: accept, close, close its worker seat, release its workspaces; {banished, steps: [{step, ok, detail}]} names the blocker","swarm.spawn(task_path, profile='codex', role='executor')  # start one worker in one call: prepare its workspace, wait until ready, launch a bboxy450-harness seat in it, delegate the task; {spawned, seat_id, workspace_id, steps} names the step that refused. Fan out with a loop over task paths; each worker ends with swarm.banish(task_path). Safe to repeat after a lost reply: a task that already has an owner returns {already: True, seat_id} and starts nothing. Oracle class only","swarm.wait(task_path, timeout=600)  # wait until the task is reported, accepted or done: {task, status, settled, waited}; a timeout is settled False. Start it and end the turn: the completion wake brings the result"],
                "plugins":["plugins.<name>.<method>(key=value, ...)  # every enabled plugin is one object; its methods are what the plugin registered. dir(plugins) names them, dir(plugins.<name>) its methods, help(plugins.<name>.<method>) one signature","plugins.<name>.sql('select ...', *params)  # only where the plugin has it: the query text goes to the plugin unchanged, rows come back as objects","plugins add nothing to the MCP catalogue; from outside Python one tool carries every call: plugin_call {plugin, method, arguments}"],
                "sql":["sql('select name, count(*) n from items where kind = ? group by 1 order by n desc limit 10', 'tool_call')  # rows as objects; read-only SQLite with FTS5 and JSON functions","sql.tables()  # [{name, kind, columns, about}]: events, sessions, turns, items and events_fts over every session log on this machine (your own event log; read in place, never copied), runs and calls for what every python_execute run did (each nested MCP call and shell command with its redacted arguments, status, exit code and duration), plus bus, messages and docs under a mux, and its raw databases","sql.find('make-land', mine=True)  # full-text search of messages, reasoning and tool calls, newest first: [{session, seq, at, kind, name, hit}]; text is a phrase, so punctuation is safe; sql.session is your own session id","sql.attach('mine', path)  # any other SQLite file, read-only: sql('select * from mine.t')","the index is derived and disposable: sql.path; delete it to rebuild"],
                "ios":["ios.up()  # one headless iPhone simulator on the latest installed iOS, named bboxy-main; no Simulator.app window. Needs Xcode, `brew install baguette`, and `brew install maestro` for flows","built = ios.build(project_or_workspace, scheme); ios.install(built.app); ios.launch(built.bundle, *launch_arguments)","ios.screen()  # the screen as rows {role, label, id, value, enabled, x, y, w, h}","ios.tap(label_or_id_or_row_or_point); ios.type(text); ios.swipe(start, end); ios.press('home'); ios.shot(path)","ios.flow(maestro_yaml, env=None)  # {passed, tests: [{name, passed, seconds, failure}], lines}; a failing flow is a value","ios.pane()  # the same device live in a browser pane, with touch and keyboard, for the operator","ios.down(delete=False); ios.devices()"],
                "desktop":["computer use is a loop of look, act, check: d.shot(path) and open the PNG to see the screen; do one action; d.wait(3) and take a new shot (or d.pixel) to confirm it landed. Points are pixels of the last shot, so shoot again after anything moves or resizes, and never click a point you have not seen","d = desktop.local(app='Safari')  # one app on this Mac, beside the operator: its front window is the screen, captured even when covered, and d.type and d.key reach it in the background while the operator keeps pointer and focus. Clicks, scroll and drag are not delivered in this mode yet, and chords with cmd may be dropped: drive it with plain keys (tab, return, arrows, pageup, end, backspace) or use the whole display. A covered Chromium or Electron window does not repaint, so an unchanged shot and a false d.wait do not prove the input failed: never retype on that evidence, bring the app forward and look with desktop.local(). A wrong name raises with the apps that have a window","d = desktop.local()  # the whole main display in points: shot, tap, type, key all work, but it is the operator's own pointer and keyboard. sh('open -a Name') to bring the target to the front, check d.pixel at the point before you tap, keep taps away from the screen edges, the Dock and the menu bar, do the few actions asked and stop. Open one d per run and reuse it: every desktop.local call starts a helper and shows the operator a notification. Only for what the operator asked this seat to do; never type a password or passkey, answer a macOS permission prompt or open Keychain","desktop_local_permission names the System Settings switch the operator must allow (Accessibility, Screen Recording): ask them, then call again. desktop_lost means the operator pressed Esc or the link dropped: stop and report, do not reconnect and replay","d = desktop.up('ssh-host')  # the graphical desktop of another machine or a VM: a private 1280x800 X display there (needs Xvfb and x11vnc on it), reached over ssh; nothing to install here. d.start('xterm') runs a program on it; desktop.down('ssh-host') stops only what up started","d = desktop.connect('ssh-host', 5901)  # a VNC screen that already exists on that machine's loopback, such as a VM console; desktop.connect(port=5901) for one on this machine","d.tap((x, y), count=2); d.type('text'); d.key('ctrl+s'); d.key('return'); d.scroll(3, at=(x, y)); d.drag(start, end); d.move((x, y))  # prefer keys to pointer when both work: they need no coordinates","d.shot(path); d.pixel(x, y)  # a PNG to look at, or one colour to check without looking. Each pixel call fetches a frame (about 40 ms): for many points pass fresh=False after the first, never scan the screen with it","d.wait(5)  # true once the screen changes; use it instead of sleep","d.clipboard('text'); d.clipboard(); d.size; d.close()  # with desktop.local(app='Notes') as d: closes for you"],
                "loop":["loop.run(worktree, surface=['candidate.py'], locked=['score.py'], oracle=['python3', 'score.py'], propose=propose, budget={'iterations': 20, 'plateau': 5})  # a bounded keep-or-discard loop in a linked Git worktree: one change per iteration, scored by the locked oracle (last stdout line is JSON {metric}), kept as a commit or reset; returns {status, stop_reason, best, iterations, kept, discarded, seconds}","propose(state) edits files and returns a one-line description; state has iteration, best, program, banned, ledger_tail, surface. An argv list works too: the prompt arrives on stdin and the last stdout line is the description. {'task': path, 'seat': id} makes a worker seat the proposer: each report of that task is one proposal and each verdict returns to it as a task_reject reason","budget needs iterations or seconds, counted from the ledger so a new run cannot reset it; also oracle_seconds, propose_seconds, plateau, min_delta, usage (stop when an AI account is that percent used). program=path_or_KB_locator is pinned per iteration and its '## Banned' list reaches the proposer; direction='max'; fast_fail=[argv]; task=path for the commit trailer","loop.step(worktree, ...)  # one iteration, or the settlement of an interrupted one, for a cron wake; loop.ledger(worktree)  # every attempt: iteration, verdict, reason, metric, description, commit"],
                "servitor":["anything interactive or remote (a game, a phone screen, a simulation, a CAD tool, a worker on another machine) is a servitor: one WASM file with one named job","path = servitor.new('clock', kit='game')  # kits: game, screen, sim, cad, worker; writes ./clock, never overwrites","built = servitor.build(path)  # compile and store: {id, revision, play, follow, wasm, bytes}; print(built.play) on its own line to run it inline","servitor.build(path, update=built)  # same artifact, next revision; a failed build raises and stores nothing","servitor.orient()  # the guide"],
                "shapes":["from pydantic import BaseModel  # optional: give what a long-running script or servitor reads, stores or returns a shape; nothing requires it","class Job(BaseModel):\n    path: str\n    tries: int = 0\njob = Job.model_validate(store['job'])  # a bad or missing field fails here, by name, not ten steps later","store['job'] = job.model_dump()  # back to plain JSON"],
                "formal loop":["den.check(path)  # {sound, records, diagnostics: [{path, code, line, message, repair}]} from bboxy450-den; an unsound spec is a value, a missing checker raises","den.lean(path, out=None)  # {sound, out, files, lines}","den.replay(spec, *traces)  # {conforms, lines}","den.render(path, out)  # {sound, files, lines}"],
                "hosts":["box = host('name')  # another machine as a value, inside this run: a machine from Settings → Machines by name (it starts in that machine's directory), or any ssh destination (name, user@name, ssh config alias). Nothing to install there; one ssh connection per machine is kept open", "box.sh('make test'); box.commands.run([...]); box.fs.read(path); box.fs.write(path, text); box.fs.replace(path, old, new)  # the same sh, commands and fs, on that machine. Every result carries .host, and every step line starts with the machine's name", "box.fs.write_bytes(path, fs.read_bytes(local_path))  # copy a file either way, any size; fs.read_bytes and fs.write_bytes work on every machine", "def probe(n):\n    import os\n    return {'cpus': os.cpu_count(), 'n': n}\nbox.python(probe, 3)  # run a block there: a self-contained top-level def (its imports inside), JSON arguments in, its JSON return value back. box.python('print(1)') runs source and returns the command result. Needs python3 on that machine", "rows = host.map(['a', 'b', 'c'], lambda box: box.sh('uptime').out)  # the same block on many machines, eight at a time: [{host, ok, result, error}], one row per machine, a failure on one never stops the others", "host.list()  # the machines in Settings: [{name, kind, directory, python, problem}]", "errors say where: HostError and ToolError name the machine. host_unavailable: ssh could not reach it and nothing ran there. host_preflight: its directory or python3 is missing, or its Python is older than 3.9. A command that ran and failed is an ordinary result with .code and .err", "python_execute(host='name') moves the whole run there instead: sh, fs and store are that machine's; bboxy.*, tools.* and sql still answer from this one; watch, desktop.local and chart export are unavailable. Inside such a run, local.sh and local.fs reach back to this machine. host='local' runs here. Prefer host('name') in a local run; move the whole run only for a loop that must not cross the network on every step"],
                "raw MCP":["await mcp.servers()","await mcp.tools(server, cursor=None)","await mcp.call(server, tool, arguments, op_id=None, timeout_ms=25000)  # the full envelope; .data is what the tool returned; use with asyncio.gather for overlapping calls"],
                "python":["inputs","execution","workspace"]},
            "examples":["open_tasks = bboxy.task_list(status='open')\n[t.title for t in open_tasks['items']]","for seat in bboxy.seat_list()['items']:\n    if seat.record.lifecycle != 'open':\n        continue\n    emit({'seat': seat.record.name, 'tasks': len(seat.record.tasks)})","hits = sh(\"git grep -n 'fn main' -- '*.rs'\").out.splitlines()\nlen(hits)","found = tools.search('close seat')\n[(t.server, t.signature) for t in found]","store['tasks'] = bboxy.task_list()['items']  # one call fetches\nlen(store['tasks'])","[t.title for t in store['tasks'] if 'python' in t.title]  # a later call filters"],
            "workflow":"Discover your native server's current tools. Read knowledge_orient before KB edits; workspace_orient describes provisioning/selecting a source workspace when your current capability permits it. Existing managed writers retain their admitted source cwd and canonical KB. Use knowledge_commit for a substantial checkpoint, sharing or acceptance, rather than each draft edit.",
            "recovery":"Supply a caller-generated ULID op_id before effectful execution when handle recovery matters. Read python_execution_get and original nested operation IDs. Do not replay source with a new ID after lost output or unknown effects.",
            "setup_error":if !local {fault("unsupported_target","This runtime requires the authenticated local execution target")}else if version.is_some(){Value::Null}else{fault("python_unavailable","Configure a working Python 3 in the existing harness PATH; no package installation is performed")}})
    }
    async fn get(&self, args: Value, context: Value) -> Result<Value, Value> {
        use tokio::io::{AsyncReadExt, AsyncSeekExt};
        let execution = id(&args, "execution_id")?;
        let record = self.get_record(execution).await?;
        if !record.context.is_null() && record.context != context {
            let mut error = fault(
                "execution_context_changed",
                "current authority/source/KB no longer matches this execution; results were not republished",
            );
            error["execution_id"] = json!(execution);
            error["child_request_ids"] = json!(
                record
                    .children
                    .iter()
                    .map(|child| child.id)
                    .collect::<Vec<_>>()
            );
            return Err(error);
        }
        let cursor = args["cursor"].as_str().unwrap_or("0");
        if cursor.starts_with("child:") {
            let parts: Vec<_> = cursor.split(':').collect();
            if parts.len() != 3 {
                return Err(fault("invalid_cursor", "invalid child result cursor"));
            }
            let sequence = parts[1]
                .parse::<usize>()
                .map_err(|_| fault("invalid_cursor", "invalid child receipt number"))?;
            let offset = parts[2]
                .parse::<usize>()
                .map_err(|_| fault("invalid_cursor", "invalid child result offset"))?;
            let child = record
                .children
                .get(sequence)
                .ok_or_else(|| fault("invalid_cursor", "child receipt does not exist"))?;
            let (bytes, total) = if let Some(path) = &child.result_resource {
                let mut f = tokio::fs::File::open(path).await.map_err(|_| {
                    fault("execution_storage", "nested result resource unavailable")
                })?;
                let total = f
                    .metadata()
                    .await
                    .map_err(|_| fault("execution_storage", "cannot inspect nested result"))?
                    .len() as usize;
                if offset > total {
                    return Err(fault(
                        "invalid_cursor",
                        "child result offset exceeds stored bytes",
                    ));
                }
                f.seek(std::io::SeekFrom::Start(offset as u64))
                    .await
                    .map_err(|_| fault("invalid_cursor", "cannot seek nested result"))?;
                let mut bytes = vec![0; (total - offset).min(32 * 1024)];
                f.read_exact(&mut bytes)
                    .await
                    .map_err(|_| fault("execution_storage", "cannot read nested result page"))?;
                (bytes, total)
            } else {
                let bytes = serde_json::to_vec(&child.result)
                    .map_err(|_| fault("execution_storage", "cannot encode child result"))?;
                if offset > bytes.len() {
                    return Err(fault(
                        "invalid_cursor",
                        "child result offset exceeds stored bytes",
                    ));
                }
                let total = bytes.len();
                (
                    bytes[offset..(offset + 32 * 1024).min(total)].to_vec(),
                    total,
                )
            };
            let next = offset + bytes.len();
            return Ok(
                json!({"execution_id":execution,"child_request_id":child.id,"status":child.status,"encoding":"base64-json","data_base64":STANDARD.encode(bytes),"total_bytes":total,"next_cursor":(next<total).then(||format!("child:{sequence}:{next}"))}),
            );
        }
        let offset = cursor
            .parse::<usize>()
            .map_err(|_| fault("invalid_cursor", "invalid output cursor"))?;
        if offset > record.output.len() {
            return Err(fault(
                "invalid_cursor",
                "output cursor is outside this execution",
            ));
        }
        Ok(self.view(&record, offset, args["detail"] == true))
    }
    async fn drive(&self, run: &Arc<Run>, inputs: Value, timeout: u64) -> Result<(), Value> {
        // Unrelated slow or invalid MCP servers must not delay local Python.
        // Already-ready generations were pinned at admission; a still-starting
        // server is pinned on first discovery/call without retrying old bindings.
        let context = self.check_context(run).await?;
        let cwd = context["cwd"]
            .as_str()
            .map(PathBuf::from)
            .unwrap_or_else(|| self.0.cwd.clone());
        {
            let mut record = run.record.lock().await;
            record.cwd = cwd.clone();
            record.context = context.clone();
        }
        self.persist(run).await.map_err(|_| {
            fault(
                "execution_storage",
                "cannot persist context before starting Python",
            )
        })?;
        let (execution, host) = {
            let record = run.record.lock().await;
            (record.execution_id, record.host.clone())
        };
        let (command, launch) = match &host {
            // The same worker on another machine; its callbacks come back over ssh.
            Some(host) => {
                let target = remote::resolve(host).map_err(|e| fault("invalid_arguments", &e))?;
                remote::connect(&target).await.map_err(|e| {
                    let mut error = fault(
                        "host_unavailable",
                        &self.0.redactor.scrub(&remote::unreachable(host, &e)),
                    );
                    error["host"] = json!(host);
                    error
                })?;
                let local = self.0.endpoint.socket();
                let launch = json!({"socket":remote::socket(execution),"execution_id":execution,"callback_token":run.token,"source":run.source.as_ref(),"inputs":inputs,"context":context,"chart_export_unavailable":"charts export only on the local machine","state":"~/.bboxy450/python/state","shared":"~/.bboxy450/python/shared","harness":null,"remote":host});
                let launch = serde_json::to_vec(&launch)
                    .map_err(|_| fault("invalid_arguments", "Python inputs are not JSON"))?;
                (
                    remote::worker(&target, execution, &local.to_string_lossy()),
                    remote::payload(include_str!("worker.py"), &launch),
                )
            }
            None => {
                let (program, chart_export_unavailable) = Self::interpreter(&context).await;
                let program = program.ok_or_else(|| {
                    fault(
                        "python_unavailable",
                        "Python 3 is not available in the harness PATH",
                    )
                })?;
                let launch = json!({"socket":self.0.endpoint.socket(),"execution_id":execution,"callback_token":run.token,"source":run.source.as_ref(),"inputs":inputs,"context":context,"chart_export_unavailable":chart_export_unavailable,"state":self.0.root.join("state"),"shared":self.0.root.ancestors().nth(3).unwrap_or(&self.0.root).join("python-shared"),"harness":harness_binary()});
                let mut command = tokio::process::Command::new(program);
                command.args(["-I", "-u", "-c", include_str!("worker.py")]);
                (
                    command,
                    serde_json::to_vec(&launch)
                        .map_err(|_| fault("invalid_arguments", "Python inputs are not JSON"))?,
                )
            }
        };
        let output = self
            .capture(run, command, cwd, Some(launch), timeout, true)
            .await?;
        // Keep the actual process outcome in this private record even while logic
        // reconnects. get and completion each fence publication against native context.
        let mut record = run.record.lock().await;
        for child in &mut record.children {
            if child.status == "dispatching" {
                child.status = "unknown".into();
            }
        }
        record.exit_code = output.code;
        record.signal = output.signal;
        record.status = if output.cancelled {
            "cancelled"
        } else if output.timed_out {
            "timed_out"
        } else if output.code != Some(0) {
            "failed"
        } else if record
            .children
            .iter()
            .any(|c| c.status != "succeeded" && c.kind != "reminder")
        {
            "completed_with_errors"
        } else {
            "completed"
        }
        .into();
        if output.timed_out {
            record.error = Some(fault(
                "execution_timeout",
                "Python exceeded its wall deadline; earlier effects may have completed",
            ));
        } else if !output.cancelled && output.code != Some(0) && record.error.is_none() {
            // A check that failed before the worker started says so itself.
            let preflight = host
                .as_ref()
                .filter(|_| {
                    output
                        .code
                        .is_some_and(|code| remote::PREFLIGHT.contains(&code))
                })
                .and_then(|host| {
                    record.output.iter().find_map(|chunk| {
                        chunk.text.lines().find_map(|line| {
                            line.strip_prefix(remote::PREFLIGHT_MARK)
                                .map(|said| format!("{host}: {said}. Nothing ran there"))
                        })
                    })
                });
            let mut error = match &preflight {
                Some(said) => fault("host_preflight", said),
                None => fault(
                    "python_failed",
                    "Python exited unsuccessfully; inspect retained stderr and original nested receipts before retrying any effect",
                ),
            };
            error["exit_code"] = json!(output.code);
            error["signal"] = json!(output.signal);
            if let Some(host) = &host {
                error["host"] = json!(host);
            }
            record.error = Some(error);
        }
        Ok(())
    }
    async fn append(&self, run: &Run, stream: &str, bytes: Vec<u8>) {
        if bytes.is_empty() {
            return;
        }
        let mut record = run.record.lock().await;
        wake::append_tail(&mut record.output_tail, &bytes);
        let room = OUTPUT.saturating_sub(record.output_bytes);
        let checkpoint = record.output_bytes / (64 * 1024);
        let take = bytes.len().min(room);
        record.omitted_bytes += (bytes.len() - take) as u64;
        if take > 0 {
            record.output.push(Chunk {
                stream: stream.into(),
                text: String::from_utf8_lossy(&bytes[..take]).into(),
                base64: std::str::from_utf8(&bytes[..take])
                    .is_err()
                    .then(|| STANDARD.encode(&bytes[..take])),
            });
            record.output_bytes += take;
        }
        if record.output_bytes / (64 * 1024) != checkpoint {
            let _ = self.save_record(&record).await;
        }
    }
}
